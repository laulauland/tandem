//! The HTTP client that sits under the three jj store traits.
//!
//! `TandemBackend`, `TandemOpStore` and `TandemOpHeadsStore` all share one of
//! these through an `Arc`. Every method is blocking, because the jj traits
//! that call them are driven by `pollster::block_on` on a plain thread.
//!
//! There is no background thread or channel here. A
//! `reqwest::blocking::Client` is `Send + Sync + Clone` and pools its own
//! connections, so a call is just a call.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use reqwest::header::HeaderMap;

use crate::cache::{DiskCache, RepositoryCache, NAMESPACE_OPERATION, NAMESPACE_VIEW};
use crate::retry::{Failure, Retry, FIRST_WAIT};
use crate::verify;
use jj_tandem_jj::ids;
use jj_tandem_protocol::{
    forge::{
        CheckRun, CompactRequest, CompactResponse, CreateRepoRequest, DescribeRequest,
        DiffResponse, GitHubAppStatusResponse, GitHubMirrorResponse, ImportGitHubRequest,
        ImportGitHubResponse, ImportLocalGitRequest, ImportLocalGitResponse, LandConflictBody,
        LandRequest, LandResponse, ListBookmarksResponse, ListChecksResponse, ListReposResponse,
        ListWorkspacesResponse, LogResponse, MirrorSyncRequest, MirrorSyncResponse,
        NewCommitRequest, RebaseRequest, RepoSummary, ReportCheckRequest, SearchResponse,
        SetBookmarkRequest, SetGitHubMirrorRequest, SnapshotRequest, SnapshotResponse,
        SquashRequest, StorageStatsResponse, TreeListResponse, WhoAmIResponse, WorkspaceSummary,
    },
    hex::{from_hex, to_hex},
    history_stream::HistoryRequest,
    http::etag_for_version,
    names::RepositoryName,
    object_stream::{self, ObjectKey, ObjectKind},
    wire,
};

// ─── Compatibility constants ──────────────────────────────────────────────────
//
// What the handshake is checked against is the wire vocabulary itself, so that
// the client cannot come to expect a spelling the server never sends.

use wire::{
    BACKEND_NAME as EXPECTED_BACKEND_NAME, OP_STORE_NAME as EXPECTED_OP_STORE_NAME, PROTOCOL_MAJOR,
    PROTOCOL_MINOR,
};

const ROOT_OPERATION_ID_LENGTH: usize = 64;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Long enough that a publish queued behind a busy server still lands, short
/// enough that a wedged server surfaces as an error instead of a hang.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const BENCH_INJECT_RTT_MS_ENV: &str = "TANDEM_BENCH_INJECT_RTT_MS";

// ─── Endpoint target ──────────────────────────────────────────────────────────

/// Where a client talks to. `--server` still takes a bare `host:port`, which
/// means `http://host:port`; an explicit `http://` or `https://` URL works too.
#[derive(Debug, Clone)]
pub struct ConnectorTarget {
    base_url: String,
    display: String,
}

impl ConnectorTarget {
    pub fn parse(endpoint: &str) -> Result<Self> {
        let endpoint = endpoint.trim();
        let (scheme, rest) = endpoint.split_once("://").unwrap_or(("http", endpoint));
        if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
            bail!(
                "unsupported tandem transport scheme {scheme:?} in {endpoint:?}; tandem speaks \
                 HTTP, so use host:port or an http(s):// URL"
            );
        }
        let rest = rest.trim_end_matches('/');
        let authority = rest.split('/').next().unwrap_or_default();
        if authority.is_empty() {
            bail!("invalid endpoint: missing host:port in {endpoint:?}");
        }
        // Both raw API paths and URL segments are appended to this base.
        // A query or fragment would silently consume those paths.
        let base_url = format!("{scheme}://{rest}");
        if rest.contains(['?', '#', '\\'])
            || rest.chars().any(|c| c.is_control() || c.is_whitespace())
            || authority.ends_with(':')
            || reqwest::Url::parse(&base_url).is_err()
        {
            bail!("invalid tandem endpoint {endpoint:?}");
        }
        Ok(Self {
            base_url,
            display: rest.to_string(),
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn display_addr(&self) -> &str {
        &self.display
    }
}

// ─── Public types ─────────────────────────────────────────────────────────────

pub use wire::RepoCapability;

#[derive(Debug, Clone, Default)]
pub struct RepoInfoResponse {
    pub protocol_major: u16,
    pub protocol_minor: u16,
    pub backend_name: String,
    pub op_store_name: String,
    pub commit_id_length: usize,
    pub change_id_length: usize,
    pub root_commit_id: Vec<u8>,
    pub root_change_id: Vec<u8>,
    pub empty_tree_id: Vec<u8>,
    pub root_operation_id: Vec<u8>,
    pub capabilities: BTreeSet<RepoCapability>,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct UpdateHeadsResult {
    pub ok: bool,
    pub heads: Vec<Vec<u8>>,
    pub version: u64,
}

#[derive(Debug, Clone)]
pub struct HeadsState {
    pub heads: Vec<Vec<u8>>,
    pub version: u64,
    pub workspace_heads: BTreeMap<String, Vec<u8>>,
    /// See [`wire::HeadsBody::unseen_workspaces`].
    pub unseen_workspaces: Vec<String>,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct HeadsSnapshot {
    pub heads: Vec<Vec<u8>>,
    pub version: u64,
}

/// What the server answered a writer-role claim with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriterClaim {
    /// The role is this holder's for `expires_in`, after which somebody else
    /// may take it. A holder that means to keep it asks again before then.
    Held {
        holder: String,
        expires_in: Duration,
    },
    /// Somebody else holds it. `detail` is the server's sentence about who,
    /// and for how much longer.
    Refused { detail: String },
}

#[derive(Debug, Clone, PartialEq)]
pub enum PrefixResult {
    NoMatch,
    SingleMatch,
    Ambiguous,
}

// ─── TandemClient ─────────────────────────────────────────────────────────────

pub struct TandemClient {
    pub(crate) preparation: std::sync::Mutex<crate::prepared::Preparation>,
    http: reqwest::blocking::Client,
    target: ConnectorTarget,
    /// Dev/test identity sent as `X-Tandem-As` when set. Production
    /// authentication lives in the transport layer (`--auth tailscale`).
    as_identity: Option<String>,
    repo_info: RepoInfoResponse,
    injected_rtt: Duration,
    /// See `retry`. Tests make it short.
    pub(crate) first_wait: Duration,
    /// Where an id that has already been fetched on this machine comes from
    /// the second time. `None` when the cache is switched off or the machine
    /// has nowhere to put one.
    ///
    /// Repository factories share this client across the three jj stores.
    /// The directory also shares immutable data across processes and workspaces.
    cache: Option<RepositoryCache>,
    /// How many requests have left this client. Tests assert on it: "served
    /// from cache" has to mean no request happened, not that one was fast.
    requests_sent: AtomicU64,
}

impl std::fmt::Debug for TandemClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TandemClient")
            .field("server_addr", &self.target.display_addr())
            .finish()
    }
}

impl TandemClient {
    /// A separate HTTP session over the already validated target and identity.
    /// Background lease renewal must not repeat the handshake, because a
    /// transient second handshake cannot be allowed to silently disable it.
    pub fn independent_session(&self) -> Self {
        Self {
            http: self.http.clone(),
            target: self.target.clone(),
            as_identity: self.as_identity.clone(),
            repo_info: self.repo_info.clone(),
            injected_rtt: self.injected_rtt,
            first_wait: self.first_wait,
            cache: self.cache.clone(),
            requests_sent: AtomicU64::new(0),
            preparation: Default::default(),
        }
    }
}

/// A client with the timeouts tandem wants and no ambient proxy: the server
/// is usually on a LAN address or localhost, where a system-wide proxy would
/// only get in the way.
pub fn build_http_client(request_timeout: Option<Duration>) -> Result<reqwest::blocking::Client> {
    let mut builder = reqwest::blocking::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .tcp_nodelay(true)
        .no_proxy();
    builder = match request_timeout {
        Some(timeout) => builder.timeout(timeout),
        None => builder.timeout(None),
    };
    builder.build().context("build HTTP client")
}

pub fn bench_injected_rtt_delay() -> Duration {
    let Some(raw_value) = std::env::var(BENCH_INJECT_RTT_MS_ENV).ok() else {
        return Duration::ZERO;
    };

    match raw_value.trim().parse::<u64>() {
        Ok(0) => Duration::ZERO,
        Ok(ms) => Duration::from_millis(ms),
        Err(_) => {
            tracing::warn!(
                env = BENCH_INJECT_RTT_MS_ENV,
                value = %raw_value,
                "ignoring invalid bench RTT injection value"
            );
            Duration::ZERO
        }
    }
}

impl TandemClient {
    #[cfg(test)]
    pub(crate) fn test_instance() -> Arc<Self> {
        Arc::new(Self {
            http: build_http_client(Some(REQUEST_TIMEOUT)).unwrap(),
            target: ConnectorTarget::parse("example.test").unwrap(),
            as_identity: None,
            repo_info: RepoInfoResponse::default(),
            injected_rtt: Duration::ZERO,
            first_wait: FIRST_WAIT,
            cache: None,
            requests_sent: AtomicU64::new(0),
            preparation: Default::default(),
        })
    }

    /// Connect with the identity from `TANDEM_AS`, if set.
    pub fn connect(addr: &str) -> Result<Arc<Self>> {
        let as_identity = crate::env::as_identity();
        Self::connect_as(addr, as_identity.as_deref())
    }

    /// Connect with an explicit dev/test identity. `None` sends no
    /// `X-Tandem-As` header, regardless of the environment.
    pub fn connect_as(addr: &str, as_identity: Option<&str>) -> Result<Arc<Self>> {
        Self::connect_with_requirements_as(addr, &[], as_identity)
    }

    /// Connect with the identity from `TANDEM_AS`, if set, and check that the
    /// server advertises every required capability.
    pub fn connect_with_requirements(
        addr: &str,
        required_capabilities: &[RepoCapability],
    ) -> Result<Arc<Self>> {
        let as_identity = crate::env::as_identity();
        Self::connect_with_requirements_as(addr, required_capabilities, as_identity.as_deref())
    }

    pub fn connect_with_requirements_as(
        addr: &str,
        required_capabilities: &[RepoCapability],
        as_identity: Option<&str>,
    ) -> Result<Arc<Self>> {
        Self::connect_with_cache(
            addr,
            required_capabilities,
            DiskCache::from_environment(),
            as_identity,
        )
    }

    /// The same connection with a cache the caller chose, rather than the one
    /// the environment names. Tests use it to keep a cache directory per test
    /// without writing to a process-wide environment.
    pub fn connect_with_cache(
        addr: &str,
        required_capabilities: &[RepoCapability],
        cache: Option<Arc<DiskCache>>,
        as_identity: Option<&str>,
    ) -> Result<Arc<Self>> {
        let target = ConnectorTarget::parse(addr)?;
        let http = build_http_client(Some(REQUEST_TIMEOUT))?;
        let cache = cache.map(|cache| cache.repository(target.base_url()));

        let client = TandemClient {
            http,
            target,
            as_identity: as_identity.map(str::to_string),
            // Filled in by the handshake immediately below.
            repo_info: RepoInfoResponse::default(),
            injected_rtt: bench_injected_rtt_delay(),
            first_wait: FIRST_WAIT,
            cache,
            requests_sent: AtomicU64::new(0),
            preparation: Default::default(),
        };

        let repo_info = client
            .fetch_repo_info()
            .map_err(|e| anyhow!("failed to read repo compatibility info from {addr}: {e:#}"))?;
        validate_repo_info(&repo_info, required_capabilities)
            .map_err(|e| anyhow!("server {addr} is incompatible: {e:#}"))?;

        Ok(Arc::new(TandemClient {
            repo_info,
            ..client
        }))
    }

    pub fn server_addr(&self) -> &str {
        self.target.display_addr()
    }

    pub fn repo_info(&self) -> &RepoInfoResponse {
        &self.repo_info
    }

    /// Probe one capability without failing the connection over it.
    pub fn supports_capability(&self, capability: RepoCapability) -> bool {
        self.repo_info.capabilities.contains(&capability)
    }

    // ─── Request plumbing ─────────────────────────────────────────────

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.target.base_url())
    }

    fn forge_url(&self, segments: &[&str], query: &[(&str, String)]) -> Result<reqwest::Url> {
        let mut url = reqwest::Url::parse(&self.target.base_url())
            .with_context(|| format!("invalid tandem base URL {:?}", self.target.base_url()))?;
        {
            let mut path = url
                .path_segments_mut()
                .map_err(|_| anyhow!("tandem base URL cannot take path segments"))?;
            for segment in segments {
                if matches!(*segment, "" | "." | "..") {
                    bail!("invalid forge URL path segment {segment:?}");
                }
                path.push(segment);
            }
        }
        if !query.is_empty() {
            let mut pairs = url.query_pairs_mut();
            for (key, value) in query {
                pairs.append_pair(key, value);
            }
        }
        Ok(url)
    }

    /// The one place a request leaves. Benches inject a round-trip delay here
    /// so that a latency profile can be measured without a real network, and
    /// the counter is here for the same reason it is the only honest place for
    /// it: nothing reaches the server without passing through.
    fn send(
        &self,
        request: reqwest::blocking::RequestBuilder,
    ) -> Result<reqwest::blocking::Response> {
        let profile_started = std::time::Instant::now();
        self.requests_sent.fetch_add(1, Ordering::Relaxed);
        if !self.injected_rtt.is_zero() {
            std::thread::sleep(self.injected_rtt);
        }
        let request = match &self.as_identity {
            Some(identity) => request.header("X-Tandem-As", identity),
            None => request,
        };
        let response = request
            .send()
            .with_context(|| format!("request to tandem server {} failed", self.server_addr()))?;
        tracing::debug!(
            profile_http_headers_us = profile_started.elapsed().as_micros() as u64,
            request_path = response.url().path(),
            response_bytes_hint = response.content_length(),
            status = response.status().as_u16(),
            "client HTTP response headers"
        );
        Ok(response)
    }

    /// Turn a non-success response into the error the server described.
    pub(crate) fn check(
        response: reqwest::blocking::Response,
        what: &str,
    ) -> Result<reqwest::blocking::Response> {
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let body = response.text().unwrap_or_default();
        let detail = serde_json::from_str::<wire::ErrorBody>(&body)
            .map(|parsed| parsed.error)
            .unwrap_or(body);
        bail!("{what} failed: HTTP {} — {detail}", status.as_u16())
    }

    /// Read a content-addressed resource, with its headers: the whole body, or
    /// the server's error. It can be repeated, so a server that is full or
    /// away for some seconds is asked again.
    fn get_immutable(&self, path: &str, what: &str) -> Result<(HeaderMap, Vec<u8>)> {
        let mut retry = Retry::new(self.first_wait);
        loop {
            match self.try_get(path, what) {
                Ok(answer) => return Ok(answer),
                Err(failure) => retry.wait(failure)?,
            }
        }
    }

    fn try_get(&self, path: &str, what: &str) -> Result<(HeaderMap, Vec<u8>), Failure> {
        let response = self
            .send(self.http.get(self.url(path)))
            .map_err(Failure::of_transport)?;
        let mut response = Failure::check(response, what)?;
        let headers = std::mem::take(response.headers_mut());
        let data = response
            .bytes()
            .map_err(|error| Failure::of_transport(error.into()))?;
        Ok((headers, data.to_vec()))
    }

    /// The same read, but the disk answers first.
    ///
    /// Only a body the server actually returned is cached. A 404 and a failed
    /// read are both left uncached on purpose: the server takes care to keep
    /// "this object does not exist" and "this disk would not answer" apart,
    /// and a client that wrote either to disk would turn a fault into a fact.
    fn cached_get(
        &self,
        namespace: &str,
        id: &[u8],
        fetch: impl FnOnce() -> Result<Vec<u8>>,
    ) -> Result<Vec<u8>> {
        if let Some(data) = self
            .preparation
            .lock()
            .map_err(|_| anyhow!("preparation lock poisoned"))?
            .active
            .as_ref()
            .and_then(|graph| graph.read(namespace, id))
        {
            return Ok(data);
        }

        if let Some(cache) = &self.cache {
            if let Some(data) = cache.get(namespace, id) {
                return Ok(data);
            }
        }

        let data = fetch()?;
        self.store_in_cache(namespace, id, &data);
        Ok(data)
    }

    /// Put bytes in the cache if this client has one. Both the read that had
    /// to go to the server and the write that already knows the id fill the
    /// cache through here.
    pub(crate) fn store_in_cache(&self, namespace: &str, id: &[u8], data: &[u8]) {
        if let Some(cache) = &self.cache {
            // `put` logs the reason. The next reader asks the server.
            let _ = cache.put(namespace, id, data);
        }
    }

    pub(crate) fn cache(&self) -> Option<&RepositoryCache> {
        self.cache.as_ref()
    }

    pub(crate) fn request_objects(
        &self,
        keys: &[ObjectKey],
    ) -> Result<reqwest::blocking::Response> {
        self.request_stream("/api/objects:stream", object_stream::encode_request(keys))
    }

    pub(crate) fn request_history(
        &self,
        request: &HistoryRequest,
    ) -> Result<reqwest::blocking::Response> {
        self.request_stream("/api/ops:stream", request.encode())
    }

    fn request_stream(&self, path: &str, body: Vec<u8>) -> Result<reqwest::blocking::Response> {
        self.send(
            self.http
                .post(self.url(path))
                .header(reqwest::header::CONTENT_TYPE, wire::CONTENT_TYPE_FETCH)
                .body(body),
        )
    }

    /// How many requests this client has sent, cache hits excluded by
    /// construction.
    pub fn requests_sent(&self) -> u64 {
        self.requests_sent.load(Ordering::Relaxed)
    }

    /// Write opaque bytes and hand back the checked response, which still
    /// carries the id header and — for objects — the normalized body.
    fn post_octets(
        &self,
        path: &str,
        data: &[u8],
        what: &str,
    ) -> Result<reqwest::blocking::Response> {
        Self::check(
            self.send(
                self.http
                    .post(self.url(path))
                    .header(reqwest::header::CONTENT_TYPE, wire::CONTENT_TYPE_OCTETS)
                    .body(data.to_vec()),
            )?,
            what,
        )
    }

    fn fetch_repo_info(&self) -> Result<RepoInfoResponse> {
        let response = Self::check(
            self.send(self.http.get(self.url("/api/info")))?,
            "repo info",
        )?;
        let body: wire::RepoInfoBody = response.json().context("decode repo info")?;

        let mut capabilities = BTreeSet::new();
        for name in &body.capabilities {
            if let Some(cap) = RepoCapability::from_name(name) {
                capabilities.insert(cap);
            }
        }

        Ok(RepoInfoResponse {
            protocol_major: body.protocol_major,
            protocol_minor: body.protocol_minor,
            backend_name: body.backend_name,
            op_store_name: body.op_store_name,
            commit_id_length: body.commit_id_length as usize,
            change_id_length: body.change_id_length as usize,
            root_commit_id: from_hex(&body.root_commit_id).context("root commit id")?,
            root_change_id: from_hex(&body.root_change_id).context("root change id")?,
            empty_tree_id: from_hex(&body.empty_tree_id).context("empty tree id")?,
            root_operation_id: from_hex(&body.root_operation_id).context("root operation id")?,
            capabilities,
        })
    }

    // ─── Store methods ────────────────────────────────────────────────

    #[allow(dead_code)]
    pub fn get_repo_info(&self) -> Result<RepoInfoResponse> {
        Ok(self.repo_info.clone())
    }

    /// Take the writer role for a workspace, or keep it.
    ///
    /// The same holder asking again renews; anybody else asking while the
    /// current claim stands is refused, and the refusal says who holds it.
    /// A refusal is an answer rather than an error: a daemon that lost the
    /// race has to keep running and keep asking, not fall over.
    pub fn claim_writer_role(
        &self,
        workspace_id: &str,
        holder: &str,
        ttl: Option<Duration>,
    ) -> Result<WriterClaim> {
        let request = wire::ClaimWriterBody {
            holder: holder.to_string(),
            ttl_seconds: ttl.map(|ttl| ttl.as_secs()),
        };
        let response = self.send(
            self.http
                .post(self.url(&format!("/api/workspaces/{workspace_id}/writer")))
                .json(&request),
        )?;

        if response.status() == reqwest::StatusCode::CONFLICT {
            let body = response.text().unwrap_or_default();
            let detail = serde_json::from_str::<wire::ErrorBody>(&body)
                .map(|parsed| parsed.error)
                .unwrap_or(body);
            return Ok(WriterClaim::Refused { detail });
        }

        let response = Self::check(response, "claim writer role")?;
        let body: wire::WriterRoleBody = response.json().context("decode writer role")?;
        Ok(WriterClaim::Held {
            holder: body.holder,
            expires_in: Duration::from_secs(body.expires_in_seconds),
        })
    }

    pub fn get_object(&self, kind: u16, id: &[u8]) -> Result<Vec<u8>> {
        let kind_name =
            wire::kind_name(kind).ok_or_else(|| anyhow!("unknown object kind: {kind}"))?;
        // The kind is part of the cache key, not decoration: a file and a
        // symlink holding the same bytes are the same git blob and so share an
        // id. The URL separates them for the same reason.
        if let Some(data) = self.get_cached_object(kind, id) {
            return Ok(data);
        }
        let path = format!("/api/objects/{kind_name}/{}", to_hex(id));
        let (headers, data) = self.get_immutable(&path, "get object")?;
        let tree_id = match headers.contains_key(wire::HEADER_NORMALIZED_TREE) {
            true => verify::TreeId::Normalized,
            false => verify::TreeId::Exact,
        };
        match verify_object(kind, id, &data, tree_id) {
            Ok(()) => self.store_in_cache(kind_name, id, &data),
            // Nobody checked it, so it must not reach other workspaces.
            Err(_) if self.takes_unverified_tree(kind, id, &data) => {}
            Err(error) => return Err(error),
        }
        Ok(data)
    }

    /// Delete with v0.5.0. A server of that time cannot say that a tree with
    /// old file modes is right, so its client has to believe it.
    fn takes_unverified_tree(&self, kind: u16, id: &[u8], data: &[u8]) -> bool {
        kind == wire::KIND_TREE
            && !self.supports_capability(RepoCapability::ObjectStream)
            && verify_object(kind, id, data, verify::TreeId::Normalized).is_ok()
    }

    pub fn get_cached_object(&self, kind: u16, id: &[u8]) -> Option<Vec<u8>> {
        let namespace = wire::kind_name(kind)?;
        if let Some(data) = self.preparation.lock().ok().and_then(|preparation| {
            preparation
                .active
                .as_ref()
                .and_then(|graph| graph.read(namespace, id))
        }) {
            return Some(data);
        }
        let cache = self.cache.as_ref()?;
        let data = cache.get(namespace, id)?;
        // Older clients stored commits without this check, and jj panics on a
        // bad one. Everything else was checked against its id.
        if kind == wire::KIND_COMMIT {
            if let Err(error) = verify::commit(id, &data) {
                tracing::warn!(error = %format!("{error:#}"), "discarding a cached commit");
                cache.discard(namespace, id);
                return None;
            }
        }
        Some(data)
    }

    /// Write an object and hand back its id and the bytes the server settled
    /// on.
    ///
    /// What goes into the cache is the response body, not what the caller
    /// handed in: the server normalizes some kinds on the way through, and a
    /// cache that answered with the pre-normalized form would be answering a
    /// different question than the reader asked.
    pub fn put_object(&self, kind: u16, data: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
        if let Some(result) = self
            .preparation
            .lock()
            .map_err(|_| anyhow!("preparation lock poisoned"))?
            .write(kind, data)?
        {
            return Ok(result);
        }

        let kind_name =
            wire::kind_name(kind).ok_or_else(|| anyhow!("unknown object kind: {kind}"))?;
        let response =
            self.post_octets(&format!("/api/objects/{kind_name}"), data, "put object")?;
        let id = header_id(&response, wire::HEADER_OBJECT_ID)?;
        let normalized = response.bytes()?.to_vec();
        verify_object(kind, &id, &normalized, verify::TreeId::Exact)?;
        self.store_in_cache(kind_name, &id, &normalized);
        Ok((id, normalized))
    }

    /// Large files use the single-object endpoint to keep its full body limit.
    pub(crate) fn put_file(&self, expected_id: &[u8], data: &[u8]) -> Result<()> {
        if let Some((id, normalized)) = self
            .preparation
            .lock()
            .map_err(|_| anyhow!("preparation lock poisoned"))?
            .write(wire::KIND_FILE, data)?
        {
            validate_file_response(expected_id, data, &id, &normalized)?;
            return Ok(());
        }

        let response = self.post_octets("/api/objects/file", data, "put file")?;
        let id = header_id(&response, wire::HEADER_OBJECT_ID)?;
        let normalized = response.bytes()?;
        validate_file_response(expected_id, data, &id, &normalized)?;
        self.store_in_cache("file", &id, data);
        Ok(())
    }

    /// Upload buffered files, validating the entire response before making
    /// any of it available through the immutable read cache.
    pub(crate) fn put_files_batch(&self, files: &BTreeMap<Vec<u8>, Vec<u8>>) -> Result<()> {
        {
            let mut preparation = self
                .preparation
                .lock()
                .map_err(|_| anyhow!("preparation lock poisoned"))?;
            if preparation.active.is_some() {
                for (expected, data) in files {
                    let (id, normalized) = preparation
                        .write(wire::KIND_FILE, data)?
                        .context("snapshot preparation ended")?;
                    validate_file_response(expected, data, &id, &normalized)?;
                }
                return Ok(());
            }
        }
        let items = files
            .values()
            .map(|data| wire::BatchItem {
                kind: wire::KIND_FILE,
                data: data.clone(),
            })
            .collect::<Vec<_>>();
        let response = Self::check(
            self.send(
                self.http
                    .post(self.url("/api/objects:batch"))
                    .header(reqwest::header::CONTENT_TYPE, wire::CONTENT_TYPE_BATCH)
                    .body(wire::encode_batch_request(&items)),
            )?,
            "put objects batch",
        )?;
        let outcomes = wire::decode_batch_response(&response.bytes()?)
            .map_err(|e| anyhow!("decode batch response: {e}"))?;
        validate_file_batch(files, &outcomes)?;
        for (id, data) in files {
            self.store_in_cache("file", id, data);
        }
        Ok(())
    }

    // Operations and views are content-addressed too — the server hashes each
    // one and answers with `Cache-Control: immutable`, exactly as it does for
    // objects — so they are cached on the same terms. Leaving them out would
    // have left most of the chatter uncached: every command walks operation
    // ancestry before it reads a single file.
    //
    // The write path stores the bytes that were sent rather than a response
    // body, because there is none: the server keeps what it was given and
    // answers with the id alone.

    pub fn get_operation(&self, id: &[u8]) -> Result<Vec<u8>> {
        self.cached_get(NAMESPACE_OPERATION, id, || {
            let path = format!("/api/ops/{}", to_hex(id));
            let (_, data) = self.get_immutable(&path, "get operation")?;
            verify::same_id("operation", id, &ids::operation_with_id(&data)?.0)?;
            Ok(data)
        })
    }

    pub fn put_operation(&self, data: &[u8], expected_id: &[u8]) -> Result<()> {
        if let Some(graph) = self
            .preparation
            .lock()
            .map_err(|_| anyhow!("preparation lock poisoned"))?
            .active
            .as_mut()
        {
            graph.metadata(NAMESPACE_OPERATION, expected_id, data)?;
            return Ok(());
        }

        let response = self.post_octets("/api/ops", data, "put operation")?;
        let id = header_id(&response, wire::HEADER_OPERATION_ID)?;
        anyhow::ensure!(
            id == expected_id,
            "operation upload returned an unexpected ID"
        );
        self.store_in_cache(NAMESPACE_OPERATION, &id, data);
        Ok(())
    }

    pub fn put_operation_with_view(
        &self,
        view: &[u8],
        operation: &[u8],
        expected_id: &[u8],
        expected_view_id: &[u8],
    ) -> Result<()> {
        if let Some(graph) = self
            .preparation
            .lock()
            .map_err(|_| anyhow!("preparation lock poisoned"))?
            .active
            .as_mut()
        {
            graph.metadata(NAMESPACE_VIEW, expected_view_id, view)?;
            graph.metadata(NAMESPACE_OPERATION, expected_id, operation)?;
            return Ok(());
        }
        let body = wire::encode_operation_upload(view, operation);
        let response = self.post_octets("/api/ops:upload", &body, "put operation with view")?;
        let view_id = header_id(&response, wire::HEADER_VIEW_ID)?;
        let id = header_id(&response, wire::HEADER_OPERATION_ID)?;
        anyhow::ensure!(
            id == expected_id,
            "operation upload returned an unexpected ID"
        );
        anyhow::ensure!(
            view_id == expected_view_id,
            "view upload returned an unexpected ID"
        );
        self.store_in_cache(NAMESPACE_VIEW, &view_id, view);
        self.store_in_cache(NAMESPACE_OPERATION, &id, operation);
        Ok(())
    }

    pub fn get_view(&self, id: &[u8]) -> Result<Vec<u8>> {
        self.cached_get(NAMESPACE_VIEW, id, || {
            let path = format!("/api/views/{}", to_hex(id));
            let (_, data) = self.get_immutable(&path, "get view")?;
            verify::same_id("view", id, &ids::view_with_id(&data)?.0)?;
            Ok(data)
        })
    }

    pub fn put_view(&self, data: &[u8], expected_id: &[u8]) -> Result<()> {
        if let Some(graph) = self
            .preparation
            .lock()
            .map_err(|_| anyhow!("preparation lock poisoned"))?
            .active
            .as_mut()
        {
            graph.metadata(NAMESPACE_VIEW, expected_id, data)?;
            return Ok(());
        }

        let response = self.post_octets("/api/views", data, "put view")?;
        let id = header_id(&response, wire::HEADER_VIEW_ID)?;
        anyhow::ensure!(id == expected_id, "view upload returned an unexpected ID");
        self.store_in_cache(NAMESPACE_VIEW, &id, data);
        Ok(())
    }

    pub fn get_heads_state(&self) -> Result<HeadsState> {
        let response = Self::check(
            self.send(self.http.get(self.url("/api/heads")))?,
            "get heads",
        )?;
        let body: wire::HeadsBody = response.json().context("decode heads")?;
        heads_state_from_body(body)
    }

    pub fn update_op_heads(
        &self,
        old_ids: &[Vec<u8>],
        new_id: &[u8],
        expected_version: u64,
        workspace_id: &str,
    ) -> Result<UpdateHeadsResult> {
        let body = wire::UpdateHeadsBody {
            old_ids: old_ids.iter().map(|id| to_hex(id)).collect(),
            new_id: to_hex(new_id),
            workspace_id: workspace_id.to_string(),
        };

        let prepared = self
            .preparation
            .lock()
            .map_err(|_| anyhow!("preparation lock poisoned"))?
            .active
            .as_ref()
            .map(|graph| graph.request(body.clone()))
            .transpose()?;
        let request = if let Some(prepared) = prepared {
            let bytes = wire::encode_prepared_publish(&prepared);
            anyhow::ensure!(
                bytes.len() <= wire::MAX_REQUEST_BODY_BYTES,
                "snapshot exceeds prepared publish request limit"
            );
            self.http
                .post(self.url("/api/publish"))
                .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
                .body(bytes)
        } else {
            self.http.post(self.url("/api/heads")).json(&body)
        };
        let response = self.send(request.header(
            reqwest::header::IF_MATCH,
            etag_for_version(expected_version),
        ))?;

        // A version mismatch is a 412 carrying the state the client lost the
        // race to, which is exactly what its retry loop needs to see. It is a
        // conflict, not a failure, so it is not an error here.
        let conflicted = response.status() == reqwest::StatusCode::PRECONDITION_FAILED;
        let response = if conflicted {
            response
        } else {
            Self::check(response, "update op heads")?
        };

        let heads: wire::HeadsBody = response.json().context("decode heads update result")?;
        let state = heads_state_from_body(heads)?;
        if !conflicted {
            if let Some(graph) = self
                .preparation
                .lock()
                .map_err(|_| anyhow!("preparation lock poisoned"))?
                .active
                .as_ref()
            {
                for object in &graph.objects {
                    self.store_in_cache(
                        wire::kind_name(object.kind).context("invalid prepared kind")?,
                        &object.id,
                        &object.data,
                    );
                }
                for ((namespace, id), data) in &graph.metadata {
                    self.store_in_cache(namespace, id, data);
                }
            }
        }
        Ok(UpdateHeadsResult {
            ok: !conflicted,
            heads: state.heads,
            version: state.version,
        })
    }

    /// Not part of the HTTP API surface: no server ever implemented it and no
    /// caller needs it. It stays as a `None` so the capability gate above it
    /// keeps its shape.
    #[allow(dead_code)]
    pub fn get_heads_snapshot(&self) -> Result<Option<HeadsSnapshot>> {
        Ok(None)
    }

    /// Copy tracking has no endpoint. It never had a working RPC either — the
    /// server answered `unimplemented` and never advertised the capability —
    /// so `None` here is the same answer the transport this replaced gave.
    pub fn get_related_copies(&self, _copy_id: &[u8]) -> Result<Option<Vec<Vec<u8>>>> {
        Ok(None)
    }

    pub fn resolve_op_prefix(&self, hex_prefix: &str) -> Result<(PrefixResult, Option<Vec<u8>>)> {
        if !hex_prefix.chars().all(|c| c.is_ascii_hexdigit()) {
            bail!("operation id prefix {hex_prefix:?} is not hex");
        }
        let response = Self::check(
            self.send(
                self.http
                    .get(self.url(&format!("/api/ops?prefix={hex_prefix}"))),
            )?,
            "resolve operation prefix",
        )?;
        let body: wire::PrefixBody = response.json().context("decode prefix resolution")?;

        let result = match body.resolution.as_str() {
            "singleMatch" => PrefixResult::SingleMatch,
            "ambiguous" => PrefixResult::Ambiguous,
            _ => PrefixResult::NoMatch,
        };
        let matched = match (&result, body.id) {
            (PrefixResult::SingleMatch, Some(hex)) if !hex.is_empty() => {
                Some(from_hex(&hex).context("prefix match id")?)
            }
            _ => None,
        };
        Ok((result, matched))
    }

    // ─── Forge v2 queries and intents ─────────────────────────────────

    pub fn forge_tree(
        &self,
        rev: &str,
        path: Option<&str>,
        sparse: &[String],
    ) -> Result<TreeListResponse> {
        let mut query = vec![("rev", rev.to_string())];
        if let Some(path) = path {
            query.push(("path", path.to_string()));
        }
        for sparse_path in sparse {
            query.push(("sparse", sparse_path.clone()));
        }
        let url = self.forge_url(&["api", "tree"], &query)?;
        let response = Self::check(self.send(self.http.get(url))?, "tree")?;
        response.json().context("decode tree response")
    }

    pub fn forge_read_file(
        &self,
        rev: &str,
        path: &str,
    ) -> Result<(String, String, bool, Vec<u8>)> {
        let mut segments = vec!["api", "files"];
        segments.extend(path.split('/'));
        let query = [("rev", rev.to_string())];
        let url = self.forge_url(&segments, &query)?;
        let response = Self::check(self.send(self.http.get(url))?, "read file")?;
        let commit_id = header_text(&response, wire::HEADER_COMMIT_ID)?;
        let file_id = header_text(&response, wire::HEADER_FILE_ID)?;
        let executable = match response.headers().get(wire::HEADER_EXECUTABLE) {
            Some(value) => {
                let text = value
                    .to_str()
                    .map_err(|e| anyhow!("{} header is not text: {e}", wire::HEADER_EXECUTABLE))?;
                match text.trim().to_ascii_lowercase().as_str() {
                    "true" | "1" => true,
                    "false" | "0" => false,
                    other => bail!(
                        "invalid {} header value: {other:?}",
                        wire::HEADER_EXECUTABLE
                    ),
                }
            }
            None => false,
        };
        let bytes = response.bytes()?.to_vec();
        Ok((commit_id, file_id, executable, bytes))
    }

    pub fn forge_log(&self, revset: Option<&str>, limit: usize) -> Result<LogResponse> {
        let mut query = Vec::new();
        if let Some(revset) = revset {
            query.push(("revset", revset.to_string()));
        }
        query.push(("limit", limit.to_string()));
        let url = self.forge_url(&["api", "log"], &query)?;
        let response = Self::check(self.send(self.http.get(url))?, "log")?;
        response.json().context("decode log response")
    }

    pub fn forge_diff(
        &self,
        from_rev: Option<&str>,
        to_rev: &str,
        path: Option<&str>,
    ) -> Result<DiffResponse> {
        let mut query = Vec::new();
        if let Some(from_rev) = from_rev {
            query.push(("from", from_rev.to_string()));
        }
        query.push(("to", to_rev.to_string()));
        if let Some(path) = path {
            query.push(("path", path.to_string()));
        }
        let url = self.forge_url(&["api", "diff"], &query)?;
        let response = Self::check(self.send(self.http.get(url))?, "diff")?;
        response.json().context("decode diff response")
    }

    pub fn forge_search(
        &self,
        rev: &str,
        query_text: &str,
        path: Option<&str>,
        regex: bool,
        limit: usize,
    ) -> Result<SearchResponse> {
        let mut query = vec![("rev", rev.to_string()), ("q", query_text.to_string())];
        if let Some(path) = path {
            query.push(("path", path.to_string()));
        }
        query.push(("regex", regex.to_string()));
        query.push(("limit", limit.to_string()));
        let url = self.forge_url(&["api", "search"], &query)?;
        let response = Self::check(self.send(self.http.get(url))?, "search")?;
        response.json().context("decode search response")
    }

    pub fn forge_workspaces(&self) -> Result<ListWorkspacesResponse> {
        let url = self.forge_url(&["api", "workspaces"], &[])?;
        let response = Self::check(self.send(self.http.get(url))?, "list workspaces")?;
        response.json().context("decode workspaces response")
    }

    pub fn forge_workspace(&self, name: &str) -> Result<WorkspaceSummary> {
        let url = self.forge_url(&["api", "workspaces", name], &[])?;
        let response = Self::check(self.send(self.http.get(url))?, "get workspace")?;
        response.json().context("decode workspace response")
    }

    pub fn forge_bookmarks(&self) -> Result<ListBookmarksResponse> {
        let url = self.forge_url(&["api", "bookmarks"], &[])?;
        let response = Self::check(self.send(self.http.get(url))?, "list bookmarks")?;
        response.json().context("decode bookmarks response")
    }

    fn post_workspace_json<T: serde::Serialize>(
        &self,
        workspace: &str,
        action: &str,
        request: &T,
        what: &str,
    ) -> Result<SnapshotResponse> {
        let url = self.forge_url(&["api", "workspaces", workspace, action], &[])?;
        let response = Self::check(self.send(self.http.post(url).json(request))?, what)?;
        response.json().context("decode snapshot response")
    }

    pub fn forge_snapshot(
        &self,
        workspace: &str,
        req: &SnapshotRequest,
    ) -> Result<SnapshotResponse> {
        self.post_workspace_json(workspace, "snapshot", req, "snapshot workspace")
    }

    pub fn forge_new_commit(
        &self,
        workspace: &str,
        req: &NewCommitRequest,
    ) -> Result<SnapshotResponse> {
        self.post_workspace_json(workspace, "new", req, "create workspace commit")
    }

    pub fn forge_describe(
        &self,
        workspace: &str,
        req: &DescribeRequest,
    ) -> Result<SnapshotResponse> {
        self.post_workspace_json(workspace, "describe", req, "describe workspace")
    }

    pub fn forge_squash(&self, workspace: &str, req: &SquashRequest) -> Result<SnapshotResponse> {
        self.post_workspace_json(workspace, "squash", req, "squash workspace")
    }

    pub fn forge_rebase(&self, workspace: &str, req: &RebaseRequest) -> Result<SnapshotResponse> {
        self.post_workspace_json(workspace, "rebase", req, "rebase workspace")
    }

    pub fn forge_set_bookmark(&self, name: &str, rev: &str) -> Result<()> {
        let mut segments = vec!["api", "bookmarks"];
        segments.extend(name.split('/'));
        let url = self.forge_url(&segments, &[])?;
        let body = SetBookmarkRequest {
            rev: rev.to_string(),
        };
        let _ = Self::check(self.send(self.http.post(url).json(&body))?, "set bookmark")?;
        Ok(())
    }

    pub fn forge_delete_bookmark(&self, name: &str) -> Result<()> {
        let mut segments = vec!["api", "bookmarks"];
        segments.extend(name.split('/'));
        let url = self.forge_url(&segments, &[])?;
        let _ = Self::check(self.send(self.http.delete(url))?, "delete bookmark")?;
        Ok(())
    }

    pub fn forge_list_checks(
        &self,
        change_id: Option<&str>,
        commit_id: Option<&str>,
        rev: Option<&str>,
    ) -> Result<ListChecksResponse> {
        let mut query = Vec::new();
        if let Some(change_id) = change_id {
            query.push(("change_id", change_id.to_string()));
        }
        if let Some(commit_id) = commit_id {
            query.push(("commit_id", commit_id.to_string()));
        }
        if let Some(rev) = rev {
            query.push(("rev", rev.to_string()));
        }
        let url = self.forge_url(&["api", "checks"], &query)?;
        let response = Self::check(self.send(self.http.get(url))?, "list checks")?;
        response.json().context("decode checks response")
    }

    pub fn forge_report_check(&self, req: &ReportCheckRequest) -> Result<CheckRun> {
        let url = self.forge_url(&["api", "checks"], &[])?;
        let response = Self::check(self.send(self.http.post(url).json(req))?, "report check")?;
        response.json().context("decode check response")
    }

    pub fn forge_land(&self, req: &LandRequest) -> Result<LandResponse> {
        let url = self.forge_url(&["api", "land"], &[])?;
        let response = self.send(self.http.post(url).json(req))?;
        if response.status() == reqwest::StatusCode::CONFLICT {
            let body = response.text().unwrap_or_default();
            if let Ok(conflict) = serde_json::from_str::<LandConflictBody>(&body) {
                let paths = if conflict.conflicted_paths.is_empty() {
                    "(none listed)".to_string()
                } else {
                    conflict.conflicted_paths.join(", ")
                };
                bail!(
                    "land failed: HTTP 409 — {} (conflicted paths: {paths})",
                    conflict.error
                );
            }
            let detail = serde_json::from_str::<wire::ErrorBody>(&body)
                .map(|parsed| parsed.error)
                .unwrap_or(body);
            bail!("land failed: HTTP 409 — {detail}");
        }
        let response = Self::check(response, "land")?;
        response.json().context("decode land response")
    }

    pub fn forge_storage_stats(&self) -> Result<StorageStatsResponse> {
        let response = Self::check(
            self.send(self.http.get(self.url("/api/storage")))?,
            "storage stats",
        )?;
        response.json().context("decode storage stats response")
    }

    pub fn forge_compact(&self, gc: bool) -> Result<CompactResponse> {
        let request = CompactRequest { gc };
        let response = Self::check(
            self.send(self.http.post(self.url("/api/compact")).json(&request))?,
            "compact repository",
        )?;
        response.json().context("decode compact response")
    }

    pub fn forge_export_git_bundle(
        &self,
        rev: Option<&str>,
        branch: Option<&str>,
    ) -> Result<Vec<u8>> {
        let mut query = Vec::new();
        if let Some(rev) = rev {
            query.push(("rev", rev.to_string()));
        }
        if let Some(branch) = branch {
            query.push(("branch", branch.to_string()));
        }
        let url = self.forge_url(&["api", "export", "git-bundle"], &query)?;
        let http = build_http_client(Some(BUNDLE_TIMEOUT))?;
        let mut request = http.get(url);
        if let Some(identity) = self.as_identity.as_deref() {
            request = request.header("X-Tandem-As", identity);
        }
        let response = Self::check(
            request
                .send()
                .with_context(|| format!("export git bundle from {}", self.server_addr()))?,
            "export git bundle",
        )?;
        let bytes = response.bytes().context("read git bundle response body")?;
        Ok(bytes.to_vec())
    }

    pub fn forge_get_github_mirror(&self) -> Result<GitHubMirrorResponse> {
        let url = self.forge_url(&["api", "mirror", "github"], &[])?;
        let response = Self::check(self.send(self.http.get(url))?, "get github mirror")?;
        response.json().context("decode github mirror response")
    }

    pub fn forge_set_github_mirror(
        &self,
        req: &SetGitHubMirrorRequest,
    ) -> Result<GitHubMirrorResponse> {
        let url = self.forge_url(&["api", "mirror", "github"], &[])?;
        let response = Self::check(
            self.send(self.http.put(url).json(req))?,
            "set github mirror",
        )?;
        response.json().context("decode github mirror response")
    }

    pub fn forge_delete_github_mirror(&self) -> Result<()> {
        let url = self.forge_url(&["api", "mirror", "github"], &[])?;
        let _ = Self::check(self.send(self.http.delete(url))?, "delete github mirror")?;
        Ok(())
    }

    pub fn forge_sync_github_mirror(&self, force: bool) -> Result<MirrorSyncResponse> {
        let url = self.forge_url(&["api", "mirror", "github", "sync"], &[])?;
        let http = build_http_client(Some(BUNDLE_TIMEOUT))?;
        let body = MirrorSyncRequest { force };
        let mut request = http.post(url).json(&body);
        if let Some(identity) = self.as_identity.as_deref() {
            request = request.header("X-Tandem-As", identity);
        }
        let response = Self::check(
            request
                .send()
                .with_context(|| format!("sync github mirror on {}", self.server_addr()))?,
            "sync github mirror",
        )?;
        response
            .json()
            .context("decode github mirror sync response")
    }
}

const BUNDLE_TIMEOUT: Duration = Duration::from_secs(300);

// ─── Forge control plane ──────────────────────────────────────────────────────

/// Resolve the identity header for a forge control request. An explicit value
/// is trimmed and used as given; `None` falls back to `TANDEM_AS`.
fn forge_identity(as_identity: Option<&str>) -> Option<String> {
    match as_identity {
        Some(identity) => {
            let trimmed = identity.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        None => crate::env::as_identity(),
    }
}

fn forge_request(
    http: &reqwest::blocking::Client,
    method: reqwest::Method,
    url: String,
    as_identity: Option<&str>,
) -> reqwest::blocking::RequestBuilder {
    let request = http.request(method, url);
    match forge_identity(as_identity) {
        Some(identity) => request.header("X-Tandem-As", identity),
        None => request,
    }
}

fn forge_check(
    request: reqwest::blocking::RequestBuilder,
    server_addr: &str,
    what: &str,
) -> Result<reqwest::blocking::Response> {
    let response = request
        .send()
        .with_context(|| format!("{what} request to {server_addr} failed"))?;
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let body = response.text().unwrap_or_default();
    bail!("{what} failed: HTTP {} — {body}", status.as_u16())
}

pub fn forge_whoami(server_addr: &str, as_identity: Option<&str>) -> Result<WhoAmIResponse> {
    let target = ConnectorTarget::parse(server_addr)?;
    let http = build_http_client(Some(REQUEST_TIMEOUT))?;
    let request = forge_request(
        &http,
        reqwest::Method::GET,
        format!("{}/api/whoami", target.base_url()),
        as_identity,
    );
    let response = forge_check(request, server_addr, "whoami")?;
    response.json().context("decode whoami response")
}

pub fn forge_list_repos(server_addr: &str, as_identity: Option<&str>) -> Result<ListReposResponse> {
    let target = ConnectorTarget::parse(server_addr)?;
    let http = build_http_client(Some(REQUEST_TIMEOUT))?;
    let request = forge_request(
        &http,
        reqwest::Method::GET,
        format!("{}/api/repos", target.base_url()),
        as_identity,
    );
    let response = forge_check(request, server_addr, "list repos")?;
    response.json().context("decode list repos response")
}

pub fn forge_create_repo(
    server_addr: &str,
    name: &str,
    description: Option<&str>,
    as_identity: Option<&str>,
) -> Result<RepoSummary> {
    let name = RepositoryName::parse(name)?;
    let target = ConnectorTarget::parse(server_addr)?;
    let http = build_http_client(Some(REQUEST_TIMEOUT))?;
    let body = CreateRepoRequest {
        name: name.to_string(),
        description: description.map(str::to_string),
    };
    let request = forge_request(
        &http,
        reqwest::Method::POST,
        format!("{}/api/repos", target.base_url()),
        as_identity,
    )
    .json(&body);
    let response = forge_check(request, server_addr, "create repo")?;
    response.json().context("decode create repo response")
}

pub fn forge_delete_repo(server_addr: &str, name: &str, as_identity: Option<&str>) -> Result<()> {
    forge_delete_repo_with_purge(server_addr, name, false, as_identity)
}

pub fn forge_delete_repo_with_purge(
    server_addr: &str,
    name: &str,
    purge: bool,
    as_identity: Option<&str>,
) -> Result<()> {
    let name = RepositoryName::parse(name)?;
    let target = ConnectorTarget::parse(server_addr)?;
    let http = build_http_client(Some(REQUEST_TIMEOUT))?;
    let mut url = format!("{}/api/repos/{name}", target.base_url());
    if purge {
        url.push_str("?purge=true");
    }
    let request = forge_request(&http, reqwest::Method::DELETE, url, as_identity);
    forge_check(request, server_addr, "delete repo")?;
    Ok(())
}

pub fn forge_import_git_bundle(
    server_addr: &str,
    name: &str,
    bundle_bytes: Vec<u8>,
    branch: Option<&str>,
    as_identity: Option<&str>,
) -> Result<ImportLocalGitResponse> {
    let name = RepositoryName::parse(name)?;
    let target = ConnectorTarget::parse(server_addr)?;
    let http = build_http_client(Some(BUNDLE_TIMEOUT))?;
    let mut url = reqwest::Url::parse(&format!(
        "{}/api/repos/{name}/import-bundle",
        target.base_url()
    ))
    .with_context(|| format!("build import-bundle URL for {server_addr}"))?;
    if let Some(branch) = branch {
        url.query_pairs_mut().append_pair("branch", branch);
    }
    let request = forge_request(&http, reqwest::Method::POST, url.to_string(), as_identity)
        .header(reqwest::header::CONTENT_TYPE, wire::CONTENT_TYPE_OCTETS)
        .body(bundle_bytes);
    let response = forge_check(request, server_addr, "import git bundle")?;
    response.json().context("decode import-bundle response")
}

pub fn forge_import_local_git(
    server_addr: &str,
    name: &str,
    path: &str,
    branch: Option<&str>,
    as_identity: Option<&str>,
) -> Result<ImportLocalGitResponse> {
    let name = RepositoryName::parse(name)?;
    let target = ConnectorTarget::parse(server_addr)?;
    let http = build_http_client(Some(REQUEST_TIMEOUT))?;
    let body = ImportLocalGitRequest {
        path: path.to_string(),
        branch: branch.map(str::to_string),
    };
    let request = forge_request(
        &http,
        reqwest::Method::POST,
        format!("{}/api/repos/{name}/import-local", target.base_url()),
        as_identity,
    )
    .json(&body);
    let response = forge_check(request, server_addr, "import local git repository")?;
    response.json().context("decode import-local response")
}

pub fn forge_github_app_status(
    server_addr: &str,
    as_identity: Option<&str>,
) -> Result<GitHubAppStatusResponse> {
    let target = ConnectorTarget::parse(server_addr)?;
    let http = build_http_client(Some(REQUEST_TIMEOUT))?;
    let request = forge_request(
        &http,
        reqwest::Method::GET,
        format!("{}/api/github/app", target.base_url()),
        as_identity,
    );
    let response = forge_check(request, server_addr, "github app status")?;
    response.json().context("decode github app status response")
}

pub fn forge_github_app_disconnect(server_addr: &str, as_identity: Option<&str>) -> Result<()> {
    let target = ConnectorTarget::parse(server_addr)?;
    let http = build_http_client(Some(REQUEST_TIMEOUT))?;
    let request = forge_request(
        &http,
        reqwest::Method::DELETE,
        format!("{}/api/github/app", target.base_url()),
        as_identity,
    );
    forge_check(request, server_addr, "disconnect github app")?;
    Ok(())
}

pub fn forge_import_github(
    server_addr: &str,
    name: &str,
    req: &ImportGitHubRequest,
    as_identity: Option<&str>,
) -> Result<ImportGitHubResponse> {
    let name = RepositoryName::parse(name)?;
    let target = ConnectorTarget::parse(server_addr)?;
    let http = build_http_client(Some(BUNDLE_TIMEOUT))?;
    let request = forge_request(
        &http,
        reqwest::Method::POST,
        format!("{}/api/repos/{name}/import-github", target.base_url()),
        as_identity,
    )
    .json(req);
    let response = forge_check(request, server_addr, "import github repository")?;
    response.json().context("decode import-github response")
}

// ─── Helpers ──────────────────────────────────────────────────────────────────

fn validate_file_response(
    expected_id: &[u8],
    data: &[u8],
    id: &[u8],
    normalized: &[u8],
) -> Result<()> {
    if id != expected_id {
        bail!("file upload returned a different Git object ID");
    }
    if normalized != data {
        bail!("file upload returned different file bytes");
    }
    Ok(())
}

fn validate_file_batch(
    files: &BTreeMap<Vec<u8>, Vec<u8>>,
    outcomes: &[wire::BatchOutcome],
) -> Result<()> {
    if outcomes.len() != files.len() {
        bail!(
            "file batch returned {} results for {} files",
            outcomes.len(),
            files.len()
        );
    }
    for ((expected_id, data), outcome) in files.iter().zip(outcomes) {
        match outcome {
            wire::BatchOutcome::Written { id, normalized } => {
                validate_file_response(expected_id, data, id, normalized)?;
            }
            wire::BatchOutcome::Failed { message } => bail!("file batch upload failed: {message}"),
        }
    }
    Ok(())
}

fn header_id(response: &reqwest::blocking::Response, header: &str) -> Result<Vec<u8>> {
    let value = response
        .headers()
        .get(header)
        .ok_or_else(|| anyhow!("server response is missing the {header} header"))?
        .to_str()
        .map_err(|e| anyhow!("{header} header is not text: {e}"))?;
    from_hex(value).with_context(|| format!("{header} header is not hex"))
}

/// Check an object that was read or written on its own. Of a commit only the
/// structure: its id covers the raw Git commit, which the wire form does not carry.
fn verify_object(kind: u16, id: &[u8], data: &[u8], tree_id: verify::TreeId) -> Result<()> {
    if kind == wire::KIND_COMMIT {
        return verify::commit(id, data);
    }
    let Some(kind) = ObjectKind::from_wire_kind(kind) else {
        return Ok(());
    };
    let id = id
        .try_into()
        .with_context(|| format!("{} is not a SHA-1 id", to_hex(id)))?;
    verify::object(&ObjectKey { kind, id }, data, tree_id)?;
    Ok(())
}

fn header_text(response: &reqwest::blocking::Response, header: &str) -> Result<String> {
    let value = response
        .headers()
        .get(header)
        .ok_or_else(|| anyhow!("server response is missing the {header} header"))?
        .to_str()
        .map_err(|e| anyhow!("{header} header is not text: {e}"))?;
    Ok(value.to_string())
}

fn heads_state_from_body(body: wire::HeadsBody) -> Result<HeadsState> {
    let mut heads = Vec::with_capacity(body.heads.len());
    for hex in &body.heads {
        heads.push(from_hex(hex).context("head id")?);
    }

    let mut workspace_heads = BTreeMap::new();
    for (workspace, hex) in &body.workspace_heads {
        if workspace.is_empty() || hex.is_empty() {
            continue;
        }
        workspace_heads.insert(
            workspace.clone(),
            from_hex(hex).context("workspace head id")?,
        );
    }

    Ok(HeadsState {
        heads,
        version: body.version,
        workspace_heads,
        unseen_workspaces: body.unseen_workspaces,
    })
}

fn validate_repo_info(
    info: &RepoInfoResponse,
    required_capabilities: &[RepoCapability],
) -> Result<()> {
    if info.protocol_major != PROTOCOL_MAJOR {
        bail!(
            "repo compatibility mismatch: protocol_major expected {PROTOCOL_MAJOR} but server advertised {}",
            info.protocol_major
        );
    }

    if info.protocol_minor != PROTOCOL_MINOR {
        bail!(
            "repo compatibility mismatch: protocol_minor expected {PROTOCOL_MINOR} but server advertised {}",
            info.protocol_minor
        );
    }

    if info.backend_name != EXPECTED_BACKEND_NAME {
        bail!(
            "repo compatibility mismatch: backend_name expected {:?} but server advertised {:?}",
            EXPECTED_BACKEND_NAME,
            info.backend_name
        );
    }

    if info.op_store_name != EXPECTED_OP_STORE_NAME {
        bail!(
            "repo compatibility mismatch: op_store_name expected {:?} but server advertised {:?}",
            EXPECTED_OP_STORE_NAME,
            info.op_store_name
        );
    }

    if info.commit_id_length != 20 {
        bail!("repo compatibility mismatch: Tandem requires 20-byte Git SHA-1 object IDs");
    }

    if info.change_id_length == 0 {
        bail!("repo compatibility mismatch: change_id_length must be > 0");
    }

    if info.root_commit_id.len() != info.commit_id_length {
        bail!(
            "repo compatibility mismatch: root_commit_id length {} does not match commit_id_length {}",
            info.root_commit_id.len(),
            info.commit_id_length
        );
    }

    if info.root_change_id.len() != info.change_id_length {
        bail!(
            "repo compatibility mismatch: root_change_id length {} does not match change_id_length {}",
            info.root_change_id.len(),
            info.change_id_length
        );
    }

    if info.empty_tree_id.len() != info.commit_id_length {
        bail!(
            "repo compatibility mismatch: empty_tree_id length {} does not match commit_id_length {}",
            info.empty_tree_id.len(),
            info.commit_id_length
        );
    }

    if info.root_operation_id.len() != ROOT_OPERATION_ID_LENGTH {
        bail!(
            "repo compatibility mismatch: root_operation_id length {} does not match expected {}",
            info.root_operation_id.len(),
            ROOT_OPERATION_ID_LENGTH
        );
    }

    for capability in required_capabilities {
        if !info.capabilities.contains(capability) {
            bail!(
                "repo compatibility mismatch: missing required capability {}",
                capability.as_str()
            );
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;
    use std::sync::Mutex;

    use jj_tandem_protocol::wire::KIND_FILE;

    // ─── A server that counts ─────────────────────────────────────────
    //
    // The cache's whole claim is that a hit costs nothing, and "nothing" is a
    // statement about the network, not about the clock. Counting at the far
    // end of a real socket is the only way to say it without believing the
    // client's own bookkeeping. Fifty lines of HTTP/1.1 is cheaper than a
    // mocking crate, and the tree has no mocking crate for a reason.

    #[test]
    fn failed_or_invalid_file_batches_retain_pending_bytes_and_do_not_warm_cache() {
        use crate::pending_files::PendingFiles;
        let files = BTreeMap::from([
            (vec![1; 20], vec![0, 255]),
            (vec![2; 20], b"second".to_vec()),
        ]);
        let good = files
            .iter()
            .map(|(id, data)| wire::BatchOutcome::Written {
                id: id.clone(),
                normalized: data.clone(),
            })
            .collect::<Vec<_>>();
        let mut partial = good.clone();
        partial[1] = wire::BatchOutcome::Failed {
            message: "staging full".into(),
        };
        let mut wrong_id = good.clone();
        wrong_id[1] = wire::BatchOutcome::Written {
            id: vec![3; 20],
            normalized: b"second".to_vec(),
        };
        let mut wrong_bytes = good.clone();
        wrong_bytes[1] = wire::BatchOutcome::Written {
            id: vec![2; 20],
            normalized: b"changed".to_vec(),
        };
        let mut extra = good.clone();
        extra.push(good[0].clone());
        let responses = [
            wire::encode_batch_response(&partial),
            wire::encode_batch_response(&good[..1]),
            wire::encode_batch_response(&extra),
            wire::encode_batch_response(&wrong_id),
            wire::encode_batch_response(&wrong_bytes),
            b"truncated".to_vec(),
        ];
        for response in responses {
            let server =
                CountingServer::start(HashMap::from([("/api/objects:batch".into(), response)]));
            let cache_dir = tempfile::tempdir().unwrap();
            let cache = Arc::new(DiskCache::open(cache_dir.path()));
            let scoped = cache.repository(&format!("http://{}", server.addr));
            let client =
                TandemClient::connect_with_cache(&server.addr, &[], Some(cache.clone()), None)
                    .unwrap();
            let mut pending = PendingFiles::default();
            for (id, data) in &files {
                pending.insert(id.clone(), data.clone());
            }
            assert!(pending
                .flush(|files| client.put_files_batch(files))
                .is_err());
            for (id, data) in &files {
                assert_eq!(pending.get(id), Some(data));
                assert!(scoped.get("file", id).is_none());
            }
            // Even successes from a partial response are sent again. The
            // server's content-addressed writes make this retry harmless.
            pending
                .flush(|retried| {
                    assert_eq!(retried, &files);
                    validate_file_batch(retried, &good)
                })
                .unwrap();
        }
    }

    #[test]
    fn a_valid_file_batch_populates_the_cache_after_validation() {
        let files = BTreeMap::from([(vec![1; 20], vec![0, 255])]);
        let response = wire::encode_batch_response(&[wire::BatchOutcome::Written {
            id: vec![1; 20],
            normalized: vec![0, 255],
        }]);
        let server =
            CountingServer::start(HashMap::from([("/api/objects:batch".into(), response)]));
        let cache_dir = tempfile::tempdir().unwrap();
        let cache = Arc::new(DiskCache::open(cache_dir.path()));
        let scoped = cache.repository(&format!("http://{}", server.addr));
        let client =
            TandemClient::connect_with_cache(&server.addr, &[], Some(cache.clone()), None).unwrap();
        client.put_files_batch(&files).unwrap();
        assert_eq!(scoped.get("file", &[1; 20]), Some(vec![0, 255]));
    }

    #[test]
    fn a_lost_connection_preserves_the_batch_and_keeps_the_cache_empty() {
        use crate::pending_files::PendingFiles;
        let server = CountingServer::start(HashMap::new());
        let cache_dir = tempfile::tempdir().unwrap();
        let cache = Arc::new(DiskCache::open(cache_dir.path()));
        let scoped = cache.repository(&format!("http://{}", server.addr));
        let client =
            TandemClient::connect_with_cache(&server.addr, &[], Some(cache.clone()), None).unwrap();
        drop(server);

        let mut pending = PendingFiles::default();
        pending.insert(vec![1; 20], vec![0, 255]);
        let error = pending
            .flush(|files| client.put_files_batch(files))
            .unwrap_err();
        assert!(
            error.downcast_ref::<reqwest::Error>().is_some(),
            "actual transport error: {error:#}"
        );
        assert_eq!(pending.get(&[1; 20]), Some(&vec![0, 255]));
        assert!(scoped.get("file", &[1; 20]).is_none());
    }

    #[test]
    fn the_handshake_rejects_non_sha1_git_object_ids() {
        let mut info = RepoInfoResponse {
            protocol_major: PROTOCOL_MAJOR,
            protocol_minor: PROTOCOL_MINOR,
            backend_name: EXPECTED_BACKEND_NAME.into(),
            op_store_name: EXPECTED_OP_STORE_NAME.into(),
            commit_id_length: 32,
            ..Default::default()
        };
        assert!(validate_repo_info(&info, &[])
            .unwrap_err()
            .to_string()
            .contains("20-byte Git SHA-1"));
        info.commit_id_length = 0;
        assert!(validate_repo_info(&info, &[])
            .unwrap_err()
            .to_string()
            .contains("20-byte Git SHA-1"));
    }

    struct CountingServer {
        addr: String,
        requests: Arc<AtomicU64>,
        identities: Arc<Mutex<Vec<String>>>,
        stop: Arc<AtomicBool>,
        acceptor: Option<std::thread::JoinHandle<()>>,
        connections: Arc<Mutex<Vec<std::net::TcpStream>>>,
    }

    impl CountingServer {
        fn start(objects: HashMap<String, Vec<u8>>) -> Self {
            Self::start_with_headers(objects, String::new())
        }

        fn start_with_headers(objects: HashMap<String, Vec<u8>>, headers: String) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind the counting server");
            let addr = listener.local_addr().expect("local addr").to_string();
            listener
                .set_nonblocking(true)
                .expect("nonblocking listener");

            let requests = Arc::new(AtomicU64::new(0));
            let identities = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let objects = Arc::new(objects);
            let connections = Arc::new(Mutex::new(Vec::new()));

            let acceptor = {
                let requests = Arc::clone(&requests);
                let identities = Arc::clone(&identities);
                let stop = Arc::clone(&stop);
                let connections = Arc::clone(&connections);
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        match listener.accept() {
                            Ok((stream, _)) => {
                                // macOS inherits the listener's nonblocking mode.
                                // This fixture serves each connection with blocking I/O.
                                stream.set_nonblocking(false).expect("blocking connection");
                                connections
                                    .lock()
                                    .unwrap()
                                    .push(stream.try_clone().unwrap());
                                let requests = Arc::clone(&requests);
                                let identities = Arc::clone(&identities);
                                let objects = Arc::clone(&objects);
                                let headers = headers.clone();
                                std::thread::spawn(move || {
                                    serve(stream, requests, identities, objects, headers)
                                });
                            }
                            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                                std::thread::sleep(Duration::from_millis(2));
                            }
                            Err(_) => break,
                        }
                    }
                })
            };

            Self {
                addr,
                requests,
                identities,
                stop,
                acceptor: Some(acceptor),
                connections,
            }
        }

        fn requests(&self) -> u64 {
            self.requests.load(Ordering::Relaxed)
        }

        fn identities(&self) -> Vec<String> {
            self.identities.lock().expect("identities").clone()
        }
    }

    impl Drop for CountingServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.acceptor.take() {
                let _ = handle.join();
            }
            for connection in self.connections.lock().unwrap().drain(..) {
                let _ = connection.shutdown(std::net::Shutdown::Both);
            }
        }
    }

    fn serve(
        stream: std::net::TcpStream,
        requests: Arc<AtomicU64>,
        identities: Arc<Mutex<Vec<String>>>,
        objects: Arc<HashMap<String, Vec<u8>>>,
        headers: String,
    ) {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        let mut writer = stream.try_clone().expect("clone the stream");
        let mut reader = BufReader::new(stream);

        loop {
            let mut request_line = String::new();
            match reader.read_line(&mut request_line) {
                Ok(0) => return,
                Ok(_) => {}
                Err(_) => return,
            }
            let Some(path) = request_line.split_whitespace().nth(1).map(str::to_string) else {
                return;
            };

            // Headers, so the body length is known and the connection stays
            // framed for the next request on it.
            let mut content_length = 0usize;
            loop {
                let mut header = String::new();
                match reader.read_line(&mut header) {
                    Ok(0) => return,
                    Ok(_) => {}
                    Err(_) => return,
                }
                let header = header.trim_end();
                if header.is_empty() {
                    break;
                }
                if let Some(value) = header
                    .split_once(':')
                    .filter(|(name, _)| name.eq_ignore_ascii_case("x-tandem-as"))
                    .map(|(_, value)| value.trim())
                {
                    identities
                        .lock()
                        .expect("identities")
                        .push(value.to_string());
                }
                if let Some(value) = header
                    .split_once(':')
                    .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    .map(|(_, value)| value.trim())
                {
                    content_length = value.parse().unwrap_or(0);
                }
            }
            if content_length > 0 {
                let mut body = vec![0u8; content_length];
                if reader.read_exact(&mut body).is_err() {
                    return;
                }
            }

            requests.fetch_add(1, Ordering::Relaxed);

            let response = if path == "/api/info" {
                let body = serde_json::to_vec(&repo_info_body()).expect("encode repo info");
                http_response(200, "application/json", &body)
            } else if let Some(body) = objects.get(&path) {
                let mut response = http_response(200, wire::CONTENT_TYPE_OCTETS, body);
                let position = response
                    .windows(2)
                    .position(|bytes| bytes == b"\r\n")
                    .unwrap()
                    + 2;
                response.splice(position..position, headers.bytes());
                response
            } else {
                http_response(404, "application/json", br#"{"error":"not found"}"#)
            };

            if writer.write_all(&response).is_err() || writer.flush().is_err() {
                return;
            }
        }
    }

    fn http_response(status: u16, content_type: &str, body: &[u8]) -> Vec<u8> {
        let reason = if status == 200 { "OK" } else { "Not Found" };
        let mut out = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        out.extend_from_slice(body);
        out
    }

    fn repo_info_body() -> wire::RepoInfoBody {
        wire::RepoInfoBody {
            protocol_major: PROTOCOL_MAJOR,
            protocol_minor: PROTOCOL_MINOR,
            tandem_version: "test".to_string(),
            backend_name: EXPECTED_BACKEND_NAME.to_string(),
            op_store_name: EXPECTED_OP_STORE_NAME.to_string(),
            commit_id_length: 20,
            change_id_length: 16,
            root_commit_id: to_hex(&[0u8; 20]),
            root_change_id: to_hex(&[0u8; 16]),
            empty_tree_id: to_hex(&[1u8; 20]),
            root_operation_id: to_hex(&[0u8; ROOT_OPERATION_ID_LENGTH]),
            capabilities: Vec::new(),
        }
    }

    /// Every file under a directory, so a test can reach into the cache
    /// without the cache having to expose where it put things.
    fn files_under(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut found = Vec::new();
        let Ok(entries) = std::fs::read_dir(dir) else {
            return found;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                found.extend(files_under(&path));
            } else {
                found.push(path);
            }
        }
        found
    }

    fn blob_id(data: &[u8]) -> Vec<u8> {
        use jj_lib::object_id::ObjectId as _;
        jj_tandem_jj::ids::git_file(data).unwrap().to_bytes()
    }

    fn cache_at(dir: &std::path::Path) -> Option<Arc<DiskCache>> {
        Some(Arc::new(DiskCache::open(dir)))
    }

    #[test]
    fn incorrect_metadata_upload_ids_never_enter_the_cache() {
        use jj_lib::backend::CommitId;
        use jj_lib::op_store::{Operation, View, ViewId};
        use jj_tandem_jj::proto_convert;
        use prost::Message as _;
        let wrong = vec![9; 64];
        let server = CountingServer::start_with_headers(
            HashMap::from([("/api/views".into(), vec![]), ("/api/ops".into(), vec![])]),
            format!(
                "{}: {}\r\n{}: {}\r\n",
                wire::HEADER_VIEW_ID,
                to_hex(&wrong),
                wire::HEADER_OPERATION_ID,
                to_hex(&wrong)
            ),
        );
        let temp = tempfile::tempdir().unwrap();
        let cache = Arc::new(DiskCache::open(temp.path()));
        let scoped = cache.repository(&format!("http://{}", server.addr));
        let client =
            TandemClient::connect_with_cache(&server.addr, &[], Some(cache.clone()), None).unwrap();
        let view = View::make_root(CommitId::from_bytes(&[37; 20]));
        let view_id = jj_lib::content_hash::blake2b_hash(&view).to_vec();
        let operation = Operation::make_root(ViewId::new(view_id.clone()));
        let operation_id = jj_lib::content_hash::blake2b_hash(&operation).to_vec();
        let view_result = client.put_view(
            &proto_convert::view_to_proto(&view).encode_to_vec(),
            &view_id,
        );
        let operation_result = client.put_operation(
            &proto_convert::operation_to_proto(&operation).encode_to_vec(),
            &operation_id,
        );
        for (namespace, correct) in [
            (NAMESPACE_VIEW, &view_id),
            (NAMESPACE_OPERATION, &operation_id),
        ] {
            assert!(
                scoped.get(namespace, &wrong).is_none(),
                "wrong ID poisoned cache"
            );
            assert!(
                scoped.get(namespace, correct).is_none(),
                "unverified upload populated correct ID"
            );
        }
        assert!(view_result.is_err());
        assert!(operation_result.is_err());
    }

    #[test]
    fn malformed_metadata_responses_retain_displaced_pending_view() {
        use jj_lib::backend::CommitId;
        use jj_lib::op_store::{OpStore as _, Operation, RootOperationData, View, ViewId};
        let server = CountingServer::start_with_headers(
            HashMap::from([("/api/views".into(), vec![]), ("/api/ops".into(), vec![])]),
            format!(
                "{}: {}\r\n{}: {}\r\n",
                wire::HEADER_VIEW_ID,
                to_hex(&[9; 64]),
                wire::HEADER_OPERATION_ID,
                to_hex(&[9; 64])
            ),
        );
        let temp = tempfile::tempdir().unwrap();
        let store = crate::op_store::TandemOpStore::init(
            temp.path(),
            &server.addr,
            RootOperationData {
                root_commit_id: CommitId::from_bytes(&[0; 20]),
            },
        )
        .unwrap();
        let first = View::make_root(CommitId::from_bytes(&[37; 20]));
        let first_id = futures::executor::block_on(store.write_view(&first)).unwrap();
        let second = View::make_root(CommitId::from_bytes(&[38; 20]));
        assert!(futures::executor::block_on(store.write_view(&second)).is_err());
        let before = server.requests();
        assert_eq!(
            futures::executor::block_on(store.read_view(&first_id)).unwrap(),
            first
        );
        assert_eq!(server.requests(), before, "pending reads must stay local");
        let mut operation = Operation::make_root(ViewId::from_bytes(&[2; 64]));
        operation.parents.push(store.root_operation_id().clone());
        assert!(futures::executor::block_on(store.write_operation(&operation)).is_err());
        let before = server.requests();
        assert_eq!(
            futures::executor::block_on(store.read_view(&first_id)).unwrap(),
            first
        );
        assert_eq!(server.requests(), before);
    }

    // ─── Cache behaviour at the client boundary ───────────────────────

    #[test]
    fn a_cached_object_is_served_with_no_request_at_all() {
        let payload = b"the bytes of one file object".to_vec();
        let id = blob_id(&payload);
        let server = CountingServer::start(HashMap::from([(
            format!("/api/objects/file/{}", to_hex(&id)),
            payload.clone(),
        )]));
        let tmp = tempfile::tempdir().expect("temp dir");

        let client =
            TandemClient::connect_with_cache(&server.addr, &[], cache_at(tmp.path()), None)
                .expect("connect");
        assert_eq!(client.requests_sent(), 1, "the handshake, and nothing else");

        let cold = client.get_object(KIND_FILE, &id).expect("cold read");
        assert_eq!(cold, payload);
        assert_eq!(client.requests_sent(), 2, "a cold read has to ask");

        let warm = client.get_object(KIND_FILE, &id).expect("warm read");
        assert_eq!(warm, payload);
        assert_eq!(
            client.requests_sent(),
            2,
            "a warm read must not send a request"
        );
        assert_eq!(server.requests(), 2, "and none must arrive either");
    }

    #[test]
    fn a_second_command_on_the_same_machine_reads_from_the_cache() {
        // Two clients over one directory is what two `tandem` commands are,
        // and what the three jj store traits are within one command: nothing
        // is shared in memory, only the cache directory.
        let payload = b"shared between commands".to_vec();
        let id = blob_id(&payload);
        let server = CountingServer::start(HashMap::from([(
            format!("/api/objects/file/{}", to_hex(&id)),
            payload.clone(),
        )]));
        let tmp = tempfile::tempdir().expect("temp dir");

        let first = TandemClient::connect_with_cache(&server.addr, &[], cache_at(tmp.path()), None)
            .expect("connect the first client");
        assert_eq!(
            first.get_object(KIND_FILE, &id).expect("cold read"),
            payload
        );
        let after_warming = server.requests();

        let second =
            TandemClient::connect_with_cache(&server.addr, &[], cache_at(tmp.path()), None)
                .expect("connect the second client");
        assert_eq!(
            second.get_object(KIND_FILE, &id).expect("warm read"),
            payload
        );
        assert_eq!(
            second.requests_sent(),
            1,
            "the second client's only request must be its handshake"
        );
        assert_eq!(
            server.requests(),
            after_warming + 1,
            "the handshake arrived; the object read did not"
        );
    }

    #[test]
    fn a_corrupt_cache_entry_is_refetched_rather_than_believed() {
        let payload = b"the true bytes".to_vec();
        let id = blob_id(&payload);
        let server = CountingServer::start(HashMap::from([(
            format!("/api/objects/file/{}", to_hex(&id)),
            payload.clone(),
        )]));
        let tmp = tempfile::tempdir().expect("temp dir");

        let client =
            TandemClient::connect_with_cache(&server.addr, &[], cache_at(tmp.path()), None)
                .expect("connect");
        assert_eq!(
            client.get_object(KIND_FILE, &id).expect("cold read"),
            payload
        );

        let entries = files_under(tmp.path());
        assert_eq!(entries.len(), 1, "one read, one entry: {entries:?}");
        let mut raw = std::fs::read(&entries[0]).expect("read the entry");
        let last = raw.len() - 1;
        raw[last] ^= 0xff;
        std::fs::write(&entries[0], &raw).expect("corrupt the entry");

        let before = client.requests_sent();
        let repaired = client
            .get_object(KIND_FILE, &id)
            .expect("read past the corruption");
        assert_eq!(repaired, payload, "corruption must not reach the caller");
        assert_eq!(
            client.requests_sent(),
            before + 1,
            "a corrupt entry must cost exactly one refetch"
        );

        let before = client.requests_sent();
        assert_eq!(
            client.get_object(KIND_FILE, &id).expect("warm read"),
            payload
        );
        assert_eq!(
            client.requests_sent(),
            before,
            "and the refetch must have repaired the entry"
        );
    }

    #[test]
    fn an_operation_or_view_with_another_id_is_refused_and_not_cached() {
        use jj_lib::backend::CommitId;
        use jj_lib::op_store::{Operation, View, ViewId};
        use jj_tandem_jj::proto_convert;
        use prost::Message as _;

        let view = View::make_root(CommitId::from_bytes(&[37; 20]));
        let view = proto_convert::view_to_proto(&view).encode_to_vec();
        let view_id = ids::view_with_id(&view).unwrap().0;
        let operation = Operation::make_root(ViewId::new(view_id.clone()));
        let operation = proto_convert::operation_to_proto(&operation).encode_to_vec();
        let operation_id = ids::operation_with_id(&operation).unwrap().0;
        let wrong = vec![9; 64];
        let route = |kind: &str, id: &[u8]| format!("/api/{kind}/{}", to_hex(id));
        let server = CountingServer::start(HashMap::from([
            (route("views", &view_id), view.clone()),
            (route("views", &wrong), view.clone()),
            (route("ops", &operation_id), operation.clone()),
            (route("ops", &wrong), operation.clone()),
        ]));
        let tmp = tempfile::tempdir().unwrap();
        let client =
            TandemClient::connect_with_cache(&server.addr, &[], cache_at(tmp.path()), None)
                .unwrap();

        for error in [
            client.get_view(&wrong).unwrap_err(),
            client.get_operation(&wrong).unwrap_err(),
        ] {
            assert!(error.to_string().contains(&to_hex(&wrong)), "{error:#}");
        }
        assert!(files_under(tmp.path()).is_empty());
        assert_eq!(client.get_view(&view_id).unwrap(), view);
        assert_eq!(client.get_operation(&operation_id).unwrap(), operation);
        assert_eq!(files_under(tmp.path()).len(), 2);
    }

    #[test]
    fn a_tree_with_another_id_needs_the_mark_of_a_server_that_can_give_it() {
        use crate::mock_server::{repo_info, MockServer, Reply};
        use prost::Message as _;

        let tree = jj_tandem_jj::protos::simple_store::Tree::default().encode_to_vec();
        let id = [9; 20];
        for (capabilities, marked, accepted, cached) in [
            (&["objectStream"][..], false, false, false),
            (&["objectStream"], true, true, true),
            // Nobody checked this one.
            (&[], false, true, false),
        ] {
            let body = tree.clone();
            let server = MockServer::start(move |request| {
                if request.path == "/api/info" {
                    return Reply::json(&repo_info(capabilities));
                }
                let mut reply = Reply::new(200, body.clone());
                if marked {
                    let mark = (wire::HEADER_NORMALIZED_TREE, "true".to_string());
                    reply.headers.push(mark);
                }
                reply
            });
            let tmp = tempfile::tempdir().unwrap();
            let client =
                TandemClient::connect_with_cache(&server.addr, &[], cache_at(tmp.path()), None)
                    .unwrap();
            let got = client.get_object(wire::KIND_TREE, &id);
            assert_eq!(got.ok(), accepted.then(|| tree.clone()), "{capabilities:?}");
            let held = client.get_cached_object(wire::KIND_TREE, &id);
            assert_eq!(held, cached.then(|| tree.clone()), "{capabilities:?}");
        }
    }

    #[test]
    fn a_single_read_outlasts_a_server_that_is_away() {
        use std::sync::atomic::AtomicUsize;

        use crate::mock_server::{repo_info, MockServer, Reply};

        let id = blob_id(b"back");
        for (status, failures, requests, succeeds) in [
            (502, 3, 4, true),
            (502, 9, 6, false),
            // The server answered. It will not answer otherwise next time.
            (500, 1, 1, false),
            (404, 1, 1, false),
        ] {
            let turn = AtomicUsize::new(0);
            let server = MockServer::start(move |request| {
                if request.path == "/api/info" {
                    return Reply::json(&repo_info(&[]));
                }
                if turn.fetch_add(1, Ordering::SeqCst) < failures {
                    return Reply::new(status, Vec::new());
                }
                Reply::new(200, b"back".to_vec())
            });
            let mut client =
                TandemClient::connect_with_cache(&server.addr, &[], None, None).unwrap();
            Arc::get_mut(&mut client).unwrap().first_wait = Duration::from_millis(1);
            let got = client.get_object(KIND_FILE, &id);
            assert_eq!(got.ok(), succeeds.then(|| b"back".to_vec()), "{status}");
            // The handshake is the other one.
            assert_eq!(client.requests_sent(), 1 + requests, "{status}");
        }
    }

    #[test]
    fn a_write_returns_and_caches_what_the_server_settled_on() {
        use crate::mock_server::{repo_info, MockServer, Reply};

        let settled = b"settled".to_vec();
        let id = blob_id(&settled);
        let (body, header) = (settled.clone(), to_hex(&id));
        let server = MockServer::start(move |request| {
            if request.path == "/api/info" {
                return Reply::json(&repo_info(&[]));
            }
            let mut reply = Reply::new(200, body.clone());
            reply.headers.push((wire::HEADER_OBJECT_ID, header.clone()));
            reply
        });
        let tmp = tempfile::tempdir().unwrap();
        let client =
            TandemClient::connect_with_cache(&server.addr, &[], cache_at(tmp.path()), None)
                .unwrap();
        let written = client.put_object(KIND_FILE, b"sent").unwrap();
        assert_eq!(written, (id.clone(), settled.clone()));
        assert_eq!(client.get_cached_object(KIND_FILE, &id), Some(settled));
    }

    #[test]
    fn a_missing_object_is_not_remembered_as_missing() {
        // The server keeps "there is no such object" and "this disk would not
        // answer" apart on purpose. A client that wrote either to disk would
        // remember a fault as a fact, so nothing but a body gets cached.
        let id = vec![0x77];
        let server = CountingServer::start(HashMap::new());
        let tmp = tempfile::tempdir().expect("temp dir");

        let client =
            TandemClient::connect_with_cache(&server.addr, &[], cache_at(tmp.path()), None)
                .expect("connect");
        assert!(client.get_object(KIND_FILE, &id).is_err());
        assert!(
            files_under(tmp.path()).is_empty(),
            "a 404 must leave nothing on disk"
        );

        let before = client.requests_sent();
        assert!(client.get_object(KIND_FILE, &id).is_err());
        assert_eq!(
            client.requests_sent(),
            before + 1,
            "the second attempt must ask the server again"
        );
    }

    #[test]
    fn a_client_without_a_cache_still_reads() {
        let payload = b"no cache here".to_vec();
        let id = blob_id(&payload);
        let server = CountingServer::start(HashMap::from([(
            format!("/api/objects/file/{}", to_hex(&id)),
            payload.clone(),
        )]));

        let client =
            TandemClient::connect_with_cache(&server.addr, &[], None, None).expect("connect");
        assert_eq!(
            client.get_object(KIND_FILE, &id).expect("first read"),
            payload
        );
        assert_eq!(
            client.get_object(KIND_FILE, &id).expect("second read"),
            payload
        );
        assert_eq!(
            server.requests(),
            3,
            "every read asks when there is no cache"
        );
    }

    #[test]
    fn connector_target_parses_raw_host_port_as_http() {
        let parsed = ConnectorTarget::parse("127.0.0.1:12345").expect("parse endpoint");
        assert_eq!(parsed.base_url(), "http://127.0.0.1:12345");
        assert_eq!(parsed.display_addr(), "127.0.0.1:12345");
    }

    #[test]
    fn connector_target_accepts_an_explicit_http_url() {
        let parsed = ConnectorTarget::parse("http://example.com:8080/").expect("parse endpoint");
        assert_eq!(parsed.base_url(), "http://example.com:8080");
        assert_eq!(parsed.display_addr(), "example.com:8080");
    }

    #[test]
    fn connector_target_rejects_malformed_endpoints_offline() {
        for endpoint in [
            "https:///repo",
            "host:invalid",
            "host?query",
            "host#fragment",
            "bad host",
            "host\\repo",
        ] {
            let err = ConnectorTarget::parse(endpoint).expect_err(endpoint);
            assert!(err.to_string().contains(&format!("{endpoint:?}")), "{err}");
        }
        let target = ConnectorTarget::parse("[::1]:8080/").unwrap();
        assert_eq!(target.base_url(), "http://[::1]:8080");
    }

    #[test]
    fn connector_target_rejects_unknown_transport_scheme() {
        let err = ConnectorTarget::parse("wss://example.com:443").expect_err("must reject wss");
        assert!(
            err.to_string()
                .contains("unsupported tandem transport scheme"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn every_request_carries_the_dev_identity_when_one_was_given() {
        let id = blob_id(b"payload");
        let server = CountingServer::start(HashMap::from([(
            format!("/api/objects/file/{}", to_hex(&id)),
            b"payload".to_vec(),
        )]));

        let client =
            TandemClient::connect_with_cache(&server.addr, &[], None, Some("workspace:agent-a"))
                .expect("connect");
        client.get_object(KIND_FILE, &id).expect("read");

        let seen = server.identities();
        assert_eq!(
            seen.len(),
            2,
            "the handshake and the read, both identified: {seen:?}"
        );
        for identity in seen {
            assert_eq!(identity, "workspace:agent-a");
        }
    }

    #[test]
    fn requests_send_no_identity_header_without_one() {
        let server = CountingServer::start(HashMap::new());
        let client =
            TandemClient::connect_with_cache(&server.addr, &[], None, None).expect("connect");
        assert!(client.get_object(KIND_FILE, &[1]).is_err());
        assert!(
            server.identities().is_empty(),
            "no X-Tandem-As header must be sent when no identity is set"
        );
    }

    struct ForgeRequest {
        method: String,
        path: String,
        identity: Option<String>,
        body: String,
    }

    struct ForgeServer {
        addr: String,
        requests: Arc<Mutex<Vec<ForgeRequest>>>,
        stop: Arc<AtomicBool>,
        acceptor: Option<std::thread::JoinHandle<()>>,
        connections: Arc<Mutex<Vec<std::net::TcpStream>>>,
    }

    impl ForgeServer {
        fn start(responses: HashMap<(String, String), (u16, Vec<u8>)>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind forge server");
            let addr = listener.local_addr().expect("local addr").to_string();
            listener
                .set_nonblocking(true)
                .expect("nonblocking listener");

            let requests = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let connections = Arc::new(Mutex::new(Vec::new()));
            let responses = Arc::new(responses);
            let acceptor = {
                let requests = Arc::clone(&requests);
                let stop = Arc::clone(&stop);
                let connections = Arc::clone(&connections);
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        match listener.accept() {
                            Ok((stream, _)) => {
                                stream.set_nonblocking(false).expect("blocking connection");
                                connections
                                    .lock()
                                    .unwrap()
                                    .push(stream.try_clone().unwrap());
                                let requests = Arc::clone(&requests);
                                let responses = Arc::clone(&responses);
                                std::thread::spawn(move || {
                                    serve_forge(stream, requests, responses)
                                });
                            }
                            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                                std::thread::sleep(Duration::from_millis(2));
                            }
                            Err(_) => break,
                        }
                    }
                })
            };
            Self {
                addr,
                requests,
                stop,
                acceptor: Some(acceptor),
                connections,
            }
        }

        fn take_requests(&self) -> Vec<ForgeRequest> {
            std::mem::take(&mut *self.requests.lock().unwrap())
        }
    }

    impl Drop for ForgeServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.acceptor.take() {
                let _ = handle.join();
            }
            for connection in self.connections.lock().unwrap().drain(..) {
                let _ = connection.shutdown(std::net::Shutdown::Both);
            }
        }
    }

    fn serve_forge(
        stream: std::net::TcpStream,
        requests: Arc<Mutex<Vec<ForgeRequest>>>,
        responses: Arc<HashMap<(String, String), (u16, Vec<u8>)>>,
    ) {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        let mut writer = stream.try_clone().expect("clone stream");
        let mut reader = BufReader::new(stream);

        loop {
            let mut request_line = String::new();
            match reader.read_line(&mut request_line) {
                Ok(0) => return,
                Ok(_) => {}
                Err(_) => return,
            }
            let mut parts = request_line.split_whitespace();
            let method = parts.next().unwrap_or_default().to_string();
            let path = parts.next().unwrap_or_default().to_string();
            if method.is_empty() {
                return;
            }

            let mut identity = None;
            let mut content_length = 0usize;
            loop {
                let mut header = String::new();
                match reader.read_line(&mut header) {
                    Ok(0) => return,
                    Ok(_) => {}
                    Err(_) => return,
                }
                let header = header.trim_end();
                if header.is_empty() {
                    break;
                }
                if let Some((name, value)) = header.split_once(':') {
                    if name.eq_ignore_ascii_case("x-tandem-as") {
                        identity = Some(value.trim().to_string());
                    } else if name.eq_ignore_ascii_case("content-length") {
                        content_length = value.trim().parse().unwrap_or(0);
                    }
                }
            }
            let mut body = vec![0u8; content_length];
            if content_length > 0 && reader.read_exact(&mut body).is_err() {
                return;
            }
            requests.lock().unwrap().push(ForgeRequest {
                method: method.clone(),
                path: path.clone(),
                identity,
                body: String::from_utf8_lossy(&body).into_owned(),
            });

            let (status, response_body) = responses
                .get(&(method, path))
                .cloned()
                .unwrap_or_else(|| (404, br#"{"error":"not found"}"#.to_vec()));
            let reason = match status {
                200 => "OK",
                201 => "Created",
                204 => "No Content",
                403 => "Forbidden",
                404 => "Not Found",
                409 => "Conflict",
                _ => "Status",
            };
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                response_body.len()
            );
            if writer.write_all(response.as_bytes()).is_err()
                || writer.write_all(&response_body).is_err()
                || writer.flush().is_err()
            {
                return;
            }
        }
    }

    #[test]
    fn forge_whoami_gets_whoami_with_the_explicit_identity() {
        let who = WhoAmIResponse {
            identity: "workspace:agent-a".to_string(),
            node_name: Some("dev".to_string()),
            auth_mode: "none".to_string(),
            role: jj_tandem_protocol::forge::ForgeRole::Workspace,
            workspace: Some("agent-a".to_string()),
            repos: vec!["*".to_string()],
            grants: Vec::new(),
            can_write_checks: false,
        };
        let server = ForgeServer::start(HashMap::from([(
            ("GET".to_string(), "/api/whoami".to_string()),
            (200, serde_json::to_vec(&who).unwrap()),
        )]));

        let answer = forge_whoami(&server.addr, Some("workspace:agent-a")).unwrap();
        assert_eq!(answer, who);
        let requests = server.take_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].path, "/api/whoami");
        assert_eq!(requests[0].identity.as_deref(), Some("workspace:agent-a"));
    }

    #[test]
    fn forge_list_repos_and_create_repo_use_the_control_endpoints() {
        let summary = RepoSummary {
            name: "project".to_string(),
            description: Some("desc".to_string()),
            created_at: 42,
        };
        let list = ListReposResponse {
            repos: vec![summary.clone()],
        };
        let server = ForgeServer::start(HashMap::from([
            (
                ("GET".to_string(), "/api/repos".to_string()),
                (200, serde_json::to_vec(&list).unwrap()),
            ),
            (
                ("POST".to_string(), "/api/repos".to_string()),
                (201, serde_json::to_vec(&summary).unwrap()),
            ),
        ]));

        assert_eq!(
            forge_list_repos(&server.addr, Some("readonly")).unwrap(),
            list
        );
        assert_eq!(
            forge_create_repo(&server.addr, "project", Some("desc"), Some("admin")).unwrap(),
            summary
        );
        let requests = server.take_requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].identity.as_deref(), Some("readonly"));
        assert_eq!(requests[1].method, "POST");
        assert_eq!(requests[1].identity.as_deref(), Some("admin"));
        let body: CreateRepoRequest = serde_json::from_str(&requests[1].body).unwrap();
        assert_eq!(body.name, "project");
        assert_eq!(body.description.as_deref(), Some("desc"));
    }

    #[test]
    fn invalid_repository_names_fail_before_building_control_requests() {
        let server = "127.0.0.1:1";
        let name = "demo?purge=true";
        for error in [
            forge_delete_repo(server, name, None).unwrap_err(),
            forge_import_git_bundle(server, name, vec![], None, None).unwrap_err(),
            forge_import_local_git(server, name, ".", None, None).unwrap_err(),
            forge_create_repo(server, name, None, None).unwrap_err(),
        ] {
            assert!(error.to_string().contains("repository name"), "{error}");
        }
    }

    #[test]
    fn forge_delete_repo_reports_status_and_body_on_failure() {
        let server = ForgeServer::start(HashMap::from([(
            ("DELETE".to_string(), "/api/repos/project".to_string()),
            (403, br#"{"error":"forbidden repo"}"#.to_vec()),
        )]));
        let error = forge_delete_repo(&server.addr, "project", None).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("403"), "{message}");
        assert!(message.contains("forbidden repo"), "{message}");
        let requests = server.take_requests();
        assert_eq!(requests[0].method, "DELETE");
        assert_eq!(requests[0].path, "/api/repos/project");
    }

    #[test]
    fn forge_import_local_git_posts_the_request_and_decodes_the_response() {
        let response = ImportLocalGitResponse {
            repo: RepoSummary {
                name: "project".to_string(),
                description: None,
                created_at: 7,
            },
            imported_bookmarks: vec!["main".to_string()],
            head_commit_id: Some("deadbeef".to_string()),
        };
        let server = ForgeServer::start(HashMap::from([(
            (
                "POST".to_string(),
                "/api/repos/project/import-local".to_string(),
            ),
            (200, serde_json::to_vec(&response).unwrap()),
        )]));
        let actual = forge_import_local_git(
            &server.addr,
            "project",
            "/tmp/repo",
            Some("main"),
            Some("admin"),
        )
        .unwrap();
        assert_eq!(actual, response);
        let requests = server.take_requests();
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].path, "/api/repos/project/import-local");
        assert_eq!(requests[0].identity.as_deref(), Some("admin"));
        let body: ImportLocalGitRequest = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(body.path, "/tmp/repo");
        assert_eq!(body.branch.as_deref(), Some("main"));
    }

    #[test]
    fn forge_urls_reject_segments_that_would_change_the_request_path() {
        let client = forge_base_client("https://forge.example/repos/project");
        for segment in [".", "..", ""] {
            assert!(client
                .forge_url(&["api", "bookmarks", segment, "main"], &[])
                .is_err());
        }
    }

    #[test]
    fn forge_url_preserves_a_repository_path_prefix() {
        let client = TandemClient {
            http: build_http_client(Some(REQUEST_TIMEOUT)).unwrap(),
            target: ConnectorTarget::parse("http://127.0.0.1:1234/repos/project").unwrap(),
            as_identity: None,
            repo_info: RepoInfoResponse::default(),
            injected_rtt: Duration::ZERO,
            first_wait: FIRST_WAIT,
            cache: None,
            requests_sent: AtomicU64::new(0),
            preparation: Default::default(),
        };
        let url = client
            .forge_url(&["api", "tree"], &[("rev", "main".to_string())])
            .unwrap();
        assert_eq!(
            url.as_str(),
            "http://127.0.0.1:1234/repos/project/api/tree?rev=main"
        );
    }

    #[test]
    fn forge_tree_and_search_use_encoded_query_parameters() {
        use jj_tandem_protocol::forge::{
            SearchMatch, SearchResponse, TreeEntry, TreeEntryKind, TreeListResponse,
        };

        let tree = TreeListResponse {
            commit_id: "cc".repeat(20),
            change_id: "dd".repeat(16),
            tree_id: "ee".repeat(20),
            entries: vec![TreeEntry {
                path: "src/lib.rs".to_string(),
                kind: TreeEntryKind::File,
                id: Some("ff".repeat(20)),
                executable: false,
                conflict: false,
            }],
        };
        let search = SearchResponse {
            commit_id: "cc".repeat(20),
            query: "needle".to_string(),
            matches: vec![SearchMatch {
                path: "src/lib.rs".to_string(),
                line_number: 3,
                line: "let needle = 1;".to_string(),
            }],
            truncated: false,
        };
        let server = ForgeServer::start(HashMap::from([
            (
                ("GET".to_string(), "/api/info".to_string()),
                (200, serde_json::to_vec(&repo_info_body()).unwrap()),
            ),
            (
                (
                    "GET".to_string(),
                    "/api/tree?rev=main&path=src&sparse=src&sparse=docs".to_string(),
                ),
                (200, serde_json::to_vec(&tree).unwrap()),
            ),
            (
                (
                    "GET".to_string(),
                    "/api/search?rev=main&q=needle&path=src&regex=true&limit=10".to_string(),
                ),
                (200, serde_json::to_vec(&search).unwrap()),
            ),
        ]));
        let client = TandemClient::connect_with_cache(&server.addr, &[], None, Some("readonly"))
            .expect("connect");
        let actual_tree = client
            .forge_tree(
                "main",
                Some("src"),
                &["src".to_string(), "docs".to_string()],
            )
            .expect("tree");
        assert_eq!(actual_tree, tree);
        let actual_search = client
            .forge_search("main", "needle", Some("src"), true, 10)
            .expect("search");
        assert_eq!(actual_search, search);
        let requests = server.take_requests();
        assert_eq!(requests.len(), 3);
        assert!(requests
            .iter()
            .all(|req| req.identity.as_deref() == Some("readonly")));
        assert_eq!(
            requests[1].path,
            "/api/tree?rev=main&path=src&sparse=src&sparse=docs"
        );
    }

    #[test]
    fn forge_land_409_surfaces_conflict_detail_and_paths() {
        let body = LandConflictBody {
            error: "landing would conflict".to_string(),
            conflicted_paths: vec!["src/a.rs".to_string(), "src/b.rs".to_string()],
        };
        let server = ForgeServer::start(HashMap::from([
            (
                ("GET".to_string(), "/api/info".to_string()),
                (200, serde_json::to_vec(&repo_info_body()).unwrap()),
            ),
            (
                ("POST".to_string(), "/api/land".to_string()),
                (409, serde_json::to_vec(&body).unwrap()),
            ),
        ]));
        let client =
            TandemClient::connect_with_cache(&server.addr, &[], None, None).expect("connect");
        let request = LandRequest {
            source: "ws".to_string(),
            target_bookmark: Some("main".to_string()),
            allow_conflicts: Some(false),
            message: None,
        };
        let error = client.forge_land(&request).expect_err("conflict");
        let message = format!("{error:#}");
        assert!(message.contains("409"), "{message}");
        assert!(message.contains("landing would conflict"), "{message}");
        assert!(message.contains("src/a.rs"), "{message}");
        assert!(message.contains("src/b.rs"), "{message}");
        let requests = server.take_requests();
        assert_eq!(requests[1].method, "POST");
        assert_eq!(requests[1].path, "/api/land");
        let sent: LandRequest = serde_json::from_str(&requests[1].body).unwrap();
        assert_eq!(sent, request);
    }

    #[test]
    fn forge_list_checks_roundtrips_and_encodes_filters() {
        use jj_tandem_protocol::forge::{CheckStatus, ListChecksResponse};

        let run = CheckRun {
            name: "unit".to_string(),
            change_id: "cc".repeat(16),
            commit_id: "dd".repeat(20),
            status: CheckStatus::Passed,
            summary: Some("all green".to_string()),
            url: None,
            reporter: "local:ci".to_string(),
            updated_at: 42,
            duration_ms: Some(120),
        };
        let list = ListChecksResponse { checks: vec![run] };
        let server = ForgeServer::start(HashMap::from([
            (
                ("GET".to_string(), "/api/info".to_string()),
                (200, serde_json::to_vec(&repo_info_body()).unwrap()),
            ),
            (
                (
                    "GET".to_string(),
                    "/api/checks?change_id=cc&commit_id=dd&rev=main".to_string(),
                ),
                (200, serde_json::to_vec(&list).unwrap()),
            ),
        ]));
        let client = TandemClient::connect_with_cache(&server.addr, &[], None, Some("readonly"))
            .expect("connect");

        let actual = client
            .forge_list_checks(Some("cc"), Some("dd"), Some("main"))
            .expect("list checks");
        assert_eq!(actual, list);

        let requests = server.take_requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].method, "GET");
        assert_eq!(
            requests[1].path,
            "/api/checks?change_id=cc&commit_id=dd&rev=main"
        );
        assert_eq!(requests[1].identity.as_deref(), Some("readonly"));
    }

    #[test]
    fn forge_report_check_roundtrips_a_passed_check() {
        use jj_tandem_protocol::forge::CheckStatus;

        let request = ReportCheckRequest {
            name: "unit".to_string(),
            change_id: "cc".repeat(16),
            commit_id: "dd".repeat(20),
            status: CheckStatus::Passed,
            summary: Some("all green".to_string()),
            url: Some("https://ci.example.test/run/1".to_string()),
            duration_ms: Some(456),
        };
        let run = CheckRun {
            name: request.name.clone(),
            change_id: request.change_id.clone(),
            commit_id: request.commit_id.clone(),
            status: request.status,
            summary: request.summary.clone(),
            url: request.url.clone(),
            reporter: "local:ci".to_string(),
            updated_at: 7,
            duration_ms: request.duration_ms,
        };
        let server = ForgeServer::start(HashMap::from([
            (
                ("GET".to_string(), "/api/info".to_string()),
                (200, serde_json::to_vec(&repo_info_body()).unwrap()),
            ),
            (
                ("POST".to_string(), "/api/checks".to_string()),
                (200, serde_json::to_vec(&run).unwrap()),
            ),
        ]));
        let client =
            TandemClient::connect_with_cache(&server.addr, &[], None, Some("ci")).expect("connect");

        let actual = client.forge_report_check(&request).expect("report check");
        assert_eq!(actual, run);

        let requests = server.take_requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].method, "POST");
        assert_eq!(requests[1].path, "/api/checks");
        assert_eq!(requests[1].identity.as_deref(), Some("ci"));
        let sent: ReportCheckRequest = serde_json::from_str(&requests[1].body).unwrap();
        assert_eq!(sent, request);
    }

    #[test]
    fn forge_report_check_surfaces_403_refusal() {
        use jj_tandem_protocol::forge::CheckStatus;

        let server = ForgeServer::start(HashMap::from([
            (
                ("GET".to_string(), "/api/info".to_string()),
                (200, serde_json::to_vec(&repo_info_body()).unwrap()),
            ),
            (
                ("POST".to_string(), "/api/checks".to_string()),
                (
                    403,
                    br#"{"error":"this identity cannot report CI checks"}"#.to_vec(),
                ),
            ),
        ]));
        let client = TandemClient::connect_with_cache(&server.addr, &[], None, Some("readonly"))
            .expect("connect");
        let request = ReportCheckRequest {
            name: "unit".to_string(),
            change_id: "cc".repeat(16),
            commit_id: "dd".repeat(20),
            status: CheckStatus::Failed,
            summary: None,
            url: None,
            duration_ms: None,
        };

        let error = client
            .forge_report_check(&request)
            .expect_err("403 refusal");
        let message = format!("{error:#}");
        assert!(message.contains("403"), "{message}");
        assert!(message.contains("cannot report CI checks"), "{message}");

        let requests = server.take_requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].method, "POST");
        assert_eq!(requests[1].path, "/api/checks");
        assert_eq!(requests[1].identity.as_deref(), Some("readonly"));
    }

    fn forge_base_client(base_url: &str) -> TandemClient {
        TandemClient {
            http: build_http_client(Some(REQUEST_TIMEOUT)).unwrap(),
            target: ConnectorTarget::parse(base_url).unwrap(),
            as_identity: None,
            repo_info: RepoInfoResponse::default(),
            injected_rtt: Duration::ZERO,
            first_wait: FIRST_WAIT,
            cache: None,
            requests_sent: AtomicU64::new(0),
            preparation: Default::default(),
        }
    }

    #[test]
    fn forge_storage_stats_gets_and_decodes_stats() {
        let stats = StorageStatsResponse {
            backend: "filesystem".to_string(),
            location: "/srv/bucket".to_string(),
            checkpoint_loaded: true,
            checkpoint_id: Some("cp-1".to_string()),
            segment_count: 3,
            indexed_objects: 42,
            replayed_entries: 7,
            nvme_cache_used_bytes: 1024,
            nvme_cache_max_bytes: 65536,
            nvme_cache_entries: 4,
            nvme_cache_hits: 11,
            nvme_cache_misses: 3,
            nvme_cache_evictions: 2,
        };
        let server = ForgeServer::start(HashMap::from([(
            ("GET".to_string(), "/repos/monorepo/api/storage".to_string()),
            (200, serde_json::to_vec(&stats).unwrap()),
        )]));
        let client = forge_base_client(&format!("http://{}/repos/monorepo", server.addr));

        let actual = client.forge_storage_stats().expect("storage stats");
        assert_eq!(actual, stats);

        let requests = server.take_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].path, "/repos/monorepo/api/storage");
    }

    #[test]
    fn forge_storage_stats_reports_403_status_and_message() {
        let server = ForgeServer::start(HashMap::from([(
            ("GET".to_string(), "/repos/monorepo/api/storage".to_string()),
            (403, br#"{"error":"storage stats are forbidden"}"#.to_vec()),
        )]));
        let client = forge_base_client(&format!("http://{}/repos/monorepo", server.addr));

        let error = client.forge_storage_stats().expect_err("403 storage stats");
        let message = format!("{error:#}");
        assert!(message.contains("403"), "{message}");
        assert!(message.contains("storage stats are forbidden"), "{message}");
    }

    #[test]
    fn forge_compact_posts_gc_request_and_decodes_response() {
        let response = CompactResponse {
            checkpoint_id: "cp-2".to_string(),
            new_segment_ids: vec!["seg-9".to_string()],
            packed_objects: 30,
            packed_raw_bytes: 9000,
            packed_compressed_bytes: 3000,
            live_segments: 5,
            swept_wal_entries: 40,
            swept_segments: 3,
            swept_checkpoints: 2,
        };
        let server = ForgeServer::start(HashMap::from([(
            (
                "POST".to_string(),
                "/repos/monorepo/api/compact".to_string(),
            ),
            (200, serde_json::to_vec(&response).unwrap()),
        )]));
        let client = forge_base_client(&format!("http://{}/repos/monorepo", server.addr));

        let actual = client.forge_compact(true).expect("compact");
        assert_eq!(actual, response);

        let requests = server.take_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].path, "/repos/monorepo/api/compact");
        let sent: CompactRequest = serde_json::from_str(&requests[0].body).unwrap();
        assert!(sent.gc);
    }

    #[test]
    fn forge_compact_surfaces_403_refusal() {
        let server = ForgeServer::start(HashMap::from([(
            (
                "POST".to_string(),
                "/repos/monorepo/api/compact".to_string(),
            ),
            (
                403,
                br#"{"error":"admin authority is required to compact repository storage"}"#
                    .to_vec(),
            ),
        )]));
        let client = forge_base_client(&format!("http://{}/repos/monorepo", server.addr));

        let error = client.forge_compact(true).expect_err("403 compact");
        let message = format!("{error:#}");
        assert!(message.contains("403"), "{message}");
        assert!(
            message.contains("admin authority is required to compact repository storage"),
            "{message}"
        );
        let requests = server.take_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].path, "/repos/monorepo/api/compact");
    }

    #[test]
    fn forge_import_export_bundle_and_delete_purge_send_expected_requests() {
        let imported = ImportLocalGitResponse {
            repo: RepoSummary {
                name: "demo".to_string(),
                description: None,
                created_at: 1,
            },
            imported_bookmarks: vec!["main".to_string()],
            head_commit_id: Some("abc".to_string()),
        };
        let bundle = b"# v2 git bundle\n".to_vec();
        let server = ForgeServer::start(HashMap::from([
            (
                (
                    "POST".to_string(),
                    "/api/repos/demo/import-bundle?branch=main".to_string(),
                ),
                (201, serde_json::to_vec(&imported).unwrap()),
            ),
            (
                (
                    "DELETE".to_string(),
                    "/api/repos/demo?purge=true".to_string(),
                ),
                (204, Vec::new()),
            ),
            (
                (
                    "GET".to_string(),
                    "/repos/demo/api/export/git-bundle?rev=main&branch=release".to_string(),
                ),
                (200, bundle.clone()),
            ),
        ]));
        let base = format!("http://{}", server.addr);

        let result = forge_import_git_bundle(&base, "demo", bundle.clone(), Some("main"), None)
            .expect("import bundle");
        assert_eq!(result, imported);

        let client = forge_base_client(&format!("{base}/repos/demo"));
        let exported = client
            .forge_export_git_bundle(Some("main"), Some("release"))
            .expect("export bundle");
        assert_eq!(exported, bundle);

        forge_delete_repo_with_purge(&base, "demo", true, None).expect("delete purge");

        let requests = server.take_requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(
            requests[0].path,
            "/api/repos/demo/import-bundle?branch=main"
        );
        assert_eq!(requests[1].method, "GET");
        assert_eq!(
            requests[1].path,
            "/repos/demo/api/export/git-bundle?rev=main&branch=release"
        );
        assert_eq!(requests[2].method, "DELETE");
        assert_eq!(requests[2].path, "/api/repos/demo?purge=true");
    }

    #[test]
    fn forge_get_github_mirror_gets_and_decodes_response() {
        use jj_tandem_protocol::forge::{GitHubMirrorConfig, MirrorSyncState, MirrorSyncStatus};

        let expected = GitHubMirrorResponse {
            app_configured: true,
            config: Some(GitHubMirrorConfig {
                owner: "acme".to_string(),
                repo: "tandem".to_string(),
                installation_id: Some(42),
                bookmarks: vec!["main".to_string(), "release".to_string()],
                force: false,
                enabled: true,
                updated_at: 100,
            }),
            status: Some(MirrorSyncStatus {
                state: MirrorSyncState::Synced,
                last_attempt_at: Some(110),
                last_success_at: Some(110),
                last_error: None,
                pushed_refs: BTreeMap::from([("refs/heads/main".to_string(), "aa".repeat(20))]),
            }),
        };
        let server = ForgeServer::start(HashMap::from([(
            (
                "GET".to_string(),
                "/repos/monorepo/api/mirror/github".to_string(),
            ),
            (200, serde_json::to_vec(&expected).unwrap()),
        )]));
        let client = forge_base_client(&format!("http://{}/repos/monorepo", server.addr));

        let actual = client.forge_get_github_mirror().expect("get github mirror");
        assert_eq!(actual, expected);

        let requests = server.take_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].path, "/repos/monorepo/api/mirror/github");
    }

    #[test]
    fn forge_set_github_mirror_puts_json_and_decodes_response() {
        use jj_tandem_protocol::forge::GitHubMirrorConfig;

        let req = SetGitHubMirrorRequest {
            owner: "acme".to_string(),
            repo: "tandem".to_string(),
            installation_id: Some(7),
            bookmarks: Some(vec!["main".to_string()]),
            force: true,
            enabled: Some(true),
        };
        let expected = GitHubMirrorResponse {
            app_configured: true,
            config: Some(GitHubMirrorConfig {
                owner: "acme".to_string(),
                repo: "tandem".to_string(),
                installation_id: Some(7),
                bookmarks: vec!["main".to_string()],
                force: true,
                enabled: true,
                updated_at: 200,
            }),
            status: None,
        };
        let server = ForgeServer::start(HashMap::from([(
            (
                "PUT".to_string(),
                "/repos/monorepo/api/mirror/github".to_string(),
            ),
            (200, serde_json::to_vec(&expected).unwrap()),
        )]));
        let client = forge_base_client(&format!("http://{}/repos/monorepo", server.addr));

        let actual = client
            .forge_set_github_mirror(&req)
            .expect("set github mirror");
        assert_eq!(actual, expected);

        let requests = server.take_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "PUT");
        assert_eq!(requests[0].path, "/repos/monorepo/api/mirror/github");
        let sent: SetGitHubMirrorRequest = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(sent, req);
    }

    #[test]
    fn forge_delete_github_mirror_accepts_200_and_204() {
        for (status, body) in [(200, b"{}".to_vec()), (204, Vec::new())] {
            let server = ForgeServer::start(HashMap::from([(
                (
                    "DELETE".to_string(),
                    "/repos/monorepo/api/mirror/github".to_string(),
                ),
                (status, body),
            )]));
            let client = forge_base_client(&format!("http://{}/repos/monorepo", server.addr));

            client
                .forge_delete_github_mirror()
                .expect("delete github mirror");

            let requests = server.take_requests();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].method, "DELETE");
            assert_eq!(requests[0].path, "/repos/monorepo/api/mirror/github");
        }
    }

    #[test]
    fn forge_sync_github_mirror_posts_force_forwards_identity_and_decodes_response() {
        use jj_tandem_protocol::forge::{MirrorSyncState, MirrorSyncStatus};

        let expected = MirrorSyncResponse {
            pushed_refs: BTreeMap::from([("refs/heads/main".to_string(), "bb".repeat(20))]),
            skipped: false,
            status: MirrorSyncStatus {
                state: MirrorSyncState::Synced,
                last_attempt_at: Some(300),
                last_success_at: Some(300),
                last_error: None,
                pushed_refs: BTreeMap::from([("refs/heads/main".to_string(), "bb".repeat(20))]),
            },
        };
        let server = ForgeServer::start(HashMap::from([(
            (
                "POST".to_string(),
                "/repos/monorepo/api/mirror/github/sync".to_string(),
            ),
            (200, serde_json::to_vec(&expected).unwrap()),
        )]));
        let client = TandemClient {
            as_identity: Some("admin".to_string()),
            ..forge_base_client(&format!("http://{}/repos/monorepo", server.addr))
        };

        let actual = client
            .forge_sync_github_mirror(true)
            .expect("sync github mirror");
        assert_eq!(actual, expected);

        let requests = server.take_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].path, "/repos/monorepo/api/mirror/github/sync");
        assert_eq!(requests[0].identity.as_deref(), Some("admin"));
        let sent_value: serde_json::Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(sent_value, serde_json::json!({"force": true}));
    }

    #[test]
    fn forge_github_mirror_write_methods_propagate_403_errors() {
        let server = ForgeServer::start(HashMap::from([
            (
                (
                    "PUT".to_string(),
                    "/repos/monorepo/api/mirror/github".to_string(),
                ),
                (
                    403,
                    br#"{"error":"admin required to configure mirror"}"#.to_vec(),
                ),
            ),
            (
                (
                    "DELETE".to_string(),
                    "/repos/monorepo/api/mirror/github".to_string(),
                ),
                (
                    403,
                    br#"{"error":"admin required to delete mirror"}"#.to_vec(),
                ),
            ),
            (
                (
                    "POST".to_string(),
                    "/repos/monorepo/api/mirror/github/sync".to_string(),
                ),
                (
                    403,
                    br#"{"error":"admin required to sync mirror"}"#.to_vec(),
                ),
            ),
        ]));
        let client = forge_base_client(&format!("http://{}/repos/monorepo", server.addr));

        let set_err = client
            .forge_set_github_mirror(&SetGitHubMirrorRequest {
                owner: "acme".to_string(),
                repo: "tandem".to_string(),
                installation_id: None,
                bookmarks: None,
                force: false,
                enabled: None,
            })
            .expect_err("403 set mirror");
        let set_msg = format!("{set_err:#}");
        assert!(set_msg.contains("403"), "{set_msg}");
        assert!(
            set_msg.contains("admin required to configure mirror"),
            "{set_msg}"
        );

        let delete_err = client
            .forge_delete_github_mirror()
            .expect_err("403 delete mirror");
        let delete_msg = format!("{delete_err:#}");
        assert!(delete_msg.contains("403"), "{delete_msg}");
        assert!(
            delete_msg.contains("admin required to delete mirror"),
            "{delete_msg}"
        );

        let sync_err = client
            .forge_sync_github_mirror(false)
            .expect_err("403 sync mirror");
        let sync_msg = format!("{sync_err:#}");
        assert!(sync_msg.contains("403"), "{sync_msg}");
        assert!(
            sync_msg.contains("admin required to sync mirror"),
            "{sync_msg}"
        );

        let requests = server.take_requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].method, "PUT");
        assert_eq!(requests[1].method, "DELETE");
        assert_eq!(requests[2].method, "POST");
    }

    #[test]
    fn forge_github_app_status_gets_with_identity_and_propagates_403() {
        use jj_tandem_protocol::forge::GitHubAppSource;

        let expected = GitHubAppStatusResponse {
            configured: true,
            source: GitHubAppSource::Manifest,
            app_id: Some(12345),
            slug: Some("tandem-dev".to_string()),
            name: Some("Tandem Dev".to_string()),
            html_url: Some("https://github.com/apps/tandem-dev".to_string()),
            install_url: Some("https://github.com/apps/tandem-dev/installations/new".to_string()),
            default_installation_id: Some(67890),
            setup_url: Some("http://127.0.0.1:8080/github/setup".to_string()),
        };
        let server = ForgeServer::start(HashMap::from([(
            ("GET".to_string(), "/api/github/app".to_string()),
            (200, serde_json::to_vec(&expected).unwrap()),
        )]));

        let actual = forge_github_app_status(&server.addr, Some("admin")).unwrap();
        assert_eq!(actual, expected);
        let requests = server.take_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].path, "/api/github/app");
        assert_eq!(requests[0].identity.as_deref(), Some("admin"));

        let forbidden_server = ForgeServer::start(HashMap::from([(
            ("GET".to_string(), "/api/github/app".to_string()),
            (
                403,
                br#"{"error":"admin required to read github app status"}"#.to_vec(),
            ),
        )]));
        let err = forge_github_app_status(&forbidden_server.addr, Some("readonly"))
            .expect_err("403 github app status");
        let message = format!("{err:#}");
        assert!(message.contains("403"), "{message}");
        assert!(
            message.contains("admin required to read github app status"),
            "{message}"
        );
    }

    #[test]
    fn forge_github_app_disconnect_accepts_200_and_204_and_propagates_errors() {
        for (status, body) in [(200, b"{}".to_vec()), (204, Vec::new())] {
            let server = ForgeServer::start(HashMap::from([(
                ("DELETE".to_string(), "/api/github/app".to_string()),
                (status, body),
            )]));

            forge_github_app_disconnect(&server.addr, Some("admin")).unwrap();
            let requests = server.take_requests();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].method, "DELETE");
            assert_eq!(requests[0].path, "/api/github/app");
            assert_eq!(requests[0].identity.as_deref(), Some("admin"));
        }

        for (status, error_text) in [
            (403, "admin required to disconnect github app"),
            (409, "github app is managed by environment"),
        ] {
            let server = ForgeServer::start(HashMap::from([(
                ("DELETE".to_string(), "/api/github/app".to_string()),
                (
                    status,
                    serde_json::to_vec(&serde_json::json!({ "error": error_text })).unwrap(),
                ),
            )]));

            let err = forge_github_app_disconnect(&server.addr, Some("readonly"))
                .expect_err("disconnect error");
            let message = format!("{err:#}");
            assert!(message.contains(&status.to_string()), "{message}");
            assert!(message.contains(error_text), "{message}");
            let requests = server.take_requests();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].method, "DELETE");
            assert_eq!(requests[0].path, "/api/github/app");
            assert_eq!(requests[0].identity.as_deref(), Some("readonly"));
        }
    }

    #[test]
    fn forge_import_github_posts_json_with_identity_and_propagates_errors() {
        use jj_tandem_protocol::forge::GitHubMirrorConfig;

        let req = ImportGitHubRequest {
            owner: "acme".to_string(),
            repo: "tandem".to_string(),
            branch: Some("main".to_string()),
            installation_id: Some(77),
            mirror: true,
            bookmarks: Some(vec!["main".to_string(), "release".to_string()]),
            force: true,
        };
        let expected = ImportGitHubResponse {
            repo: RepoSummary {
                name: "demo".to_string(),
                description: None,
                created_at: 99,
            },
            imported_bookmarks: vec!["main".to_string()],
            head_commit_id: Some("aa".repeat(20)),
            mirror: Some(GitHubMirrorConfig {
                owner: "acme".to_string(),
                repo: "tandem".to_string(),
                installation_id: Some(77),
                bookmarks: vec!["main".to_string(), "release".to_string()],
                force: true,
                enabled: true,
                updated_at: 100,
            }),
        };

        for status in [200, 201] {
            let server = ForgeServer::start(HashMap::from([(
                (
                    "POST".to_string(),
                    "/api/repos/demo/import-github".to_string(),
                ),
                (status, serde_json::to_vec(&expected).unwrap()),
            )]));

            let actual = forge_import_github(&server.addr, "demo", &req, Some("admin")).unwrap();
            assert_eq!(actual, expected);
            let requests = server.take_requests();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].method, "POST");
            assert_eq!(requests[0].path, "/api/repos/demo/import-github");
            assert_eq!(requests[0].identity.as_deref(), Some("admin"));
            let sent: ImportGitHubRequest = serde_json::from_str(&requests[0].body).unwrap();
            assert_eq!(sent, req);
            let sent_json: serde_json::Value = serde_json::from_str(&requests[0].body).unwrap();
            assert_eq!(sent_json["installationId"], serde_json::json!(77));
        }

        for (status, error_text) in [
            (403, "admin required to import github repository"),
            (409, "repository demo already exists"),
        ] {
            let server = ForgeServer::start(HashMap::from([(
                (
                    "POST".to_string(),
                    "/api/repos/demo/import-github".to_string(),
                ),
                (
                    status,
                    serde_json::to_vec(&serde_json::json!({ "error": error_text })).unwrap(),
                ),
            )]));

            let err = forge_import_github(&server.addr, "demo", &req, Some("readonly"))
                .expect_err("import github error");
            let message = format!("{err:#}");
            assert!(message.contains(&status.to_string()), "{message}");
            assert!(message.contains(error_text), "{message}");
            let requests = server.take_requests();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].method, "POST");
            assert_eq!(requests[0].path, "/api/repos/demo/import-github");
            assert_eq!(requests[0].identity.as_deref(), Some("readonly"));
        }
    }
}
