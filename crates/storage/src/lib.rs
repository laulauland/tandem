//! ObjectStore — the bucket abstraction behind tandem's write-ahead log.
//!
//! The bucket is the durable source of truth (see the repository's canonical
//! reliability document):
//! immutable WAL entries plus one
//! CAS-updated index object. Two backends exist — a directory on disk (dev and
//! `cargo test`) and any S3-compatible endpoint (SeaweedFS locally, a real
//! bucket in production).
//!
//! The trait is deliberately synchronous: the server's publish path is sync and
//! already serialized behind one mutex, and jj-lib's async traits are driven
//! with `pollster`. The S3 backend therefore owns a private tokio runtime and
//! blocks the calling thread on it; blocking the caller's reactor is safe
//! because the I/O runs on threads that reactor does not own.

#[cfg(feature = "s3")]
mod http_trace;

mod cache_mark;
mod cache_root;
mod directory;
mod disk;
pub mod guard;
mod measured;
pub mod metrics;
pub mod nvme_cache;
pub mod runs;
pub mod segment_cache;
pub mod segments;

use anyhow::{anyhow, bail, ensure, Context, Result};
#[cfg(feature = "s3")]
use object_store::ObjectStoreExt as _;
use std::fmt;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;

pub use cache_mark::{enter_cache, mark_clean_stop, UntrustedCache, CACHE_MARK};
pub use cache_root::hold_cache_root;
pub use directory::{sync_dir, FsObjectStore};
pub use disk::DiskSpace;
use guard::Guard;
use metrics::Metrics;

// ─── Trait ────────────────────────────────────────────────────────────────────

/// Failure modes of a conditional put.
#[derive(Debug)]
pub enum CasError {
    /// The stored object did not match the expected version. Retryable.
    Conflict,
    /// Anything else — network, permissions, corruption.
    Other(anyhow::Error),
}

impl fmt::Display for CasError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CasError::Conflict => write!(f, "conditional put conflict"),
            CasError::Other(err) => write!(f, "{err:#}"),
        }
    }
}

impl From<anyhow::Error> for CasError {
    fn from(err: anyhow::Error) -> Self {
        CasError::Other(err)
    }
}

/// Marks an error of the bucket itself. The same call can succeed later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BucketUnavailable;

impl fmt::Display for BucketUnavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the bucket did not do what it was asked")
    }
}

/// A bucket: flat key space, immutable writes plus one compare-and-swap slot.
pub trait ObjectStore: Send + Sync + fmt::Debug {
    /// Short backend name for logs (`filesystem` / `s3`).
    fn backend_name(&self) -> &'static str;

    /// Human-readable location, safe to log (no credentials).
    fn describe(&self) -> String;

    /// Write once. Succeeds whether this call stored the bytes or an earlier
    /// one did, so retrying an interrupted WAL write is free.
    ///
    /// Returns `true` when this call stored the bytes and `false` when the key
    /// was already taken. The caller needs the difference: a WAL entry that was
    /// already there holds someone else's record list, so anything this caller
    /// meant to put in it is still undurable.
    fn put_immutable(&self, key: &str, data: &[u8]) -> Result<bool>;

    /// Whether the key is taken, without fetching the bytes.
    ///
    /// The WAL ancestry walk needs this: an in-process cache cannot tell a new
    /// process what an earlier one already made durable, and re-putting every
    /// ancestor to find out costs a full entry body per operation.
    fn exists(&self, key: &str) -> Result<bool>;

    fn get(&self, key: &str) -> Result<Option<Vec<u8>>>;

    fn get_with_etag(&self, key: &str) -> Result<Option<(Vec<u8>, String)>>;

    /// Unconditional write. A call that arrives late would replace newer data,
    /// so only [`check_access`] uses it, which always writes the same bytes.
    fn put_overwrite(&self, key: &str, data: &[u8]) -> Result<String>;

    /// Compare-and-swap. `expected` of `None` means "must not exist yet".
    /// Returns the new etag.
    fn compare_and_put(
        &self,
        key: &str,
        data: &[u8],
        expected: Option<&str>,
    ) -> std::result::Result<String, CasError>;

    /// List all keys under `prefix` in lexicographic order.
    ///
    /// An empty prefix lists every key. A non-empty prefix is a raw key prefix,
    /// not a directory name.
    fn list_prefix(&self, prefix: &str) -> Result<Vec<String>>;

    /// A key that sorts after `after`, or none if there is no such key.
    ///
    /// This is one request of limited size, however many keys there are.
    fn any_key_after(&self, after: &str) -> Result<Option<String>>;

    /// Remove the key. Missing keys are not an error.
    fn delete(&self, key: &str) -> Result<()>;

    /// Remove many keys. After an error, some of them can be gone.
    fn delete_all(&self, keys: &[String]) -> Result<()> {
        keys.iter().try_for_each(|key| self.delete(key))
    }
}

// ─── Backend selection ────────────────────────────────────────────────────────

/// Open a bucket from a `--bucket` argument.
///
/// Accepted forms:
///   * `/path/to/dir` or `file:///path/to/dir` — a directory as a bucket
///   * `s3://<bucket>[/<prefix>][?endpoint=..&region=..&anonymous=true]`
///
/// Every call through the returned store is reported to `metrics`, and is sent
/// only while `guard` is open. A guard with a deadline is for a server that has, or
/// wants, the lease in this bucket: it does not create the bucket.
pub fn open(spec: &str, metrics: &Metrics, guard: &Guard) -> Result<Arc<dyn ObjectStore>> {
    let spec = spec.trim();
    if spec.is_empty() {
        bail!("empty bucket specification");
    }
    let inner = if let Some(rest) = spec.strip_prefix("s3://") {
        open_s3(rest, guard)
    } else if let Some(rest) = spec.strip_prefix("file://") {
        open_filesystem(Path::new(rest), guard)
    } else if spec.contains("://") {
        bail!("unsupported bucket scheme: {spec}");
    } else {
        open_filesystem(Path::new(spec), guard)
    }?;
    Ok(measured::wrap(inner, repository_of(spec), metrics, guard))
}

/// The repository that a forge keeps at `<root>/repos/<name>`, for the logs.
fn repository_of(spec: &str) -> Option<String> {
    let path = spec.split('?').next()?;
    let (_, name) = path.rsplit_once("/repos/")?;
    // `<name>@<id>`: the prefix of one creation of the repository.
    let name = name.trim_matches('/').split('@').next()?;
    (!name.is_empty()).then(|| name.to_string())
}

#[cfg(feature = "s3")]
fn open_s3(rest: &str, guard: &Guard) -> Result<Arc<dyn ObjectStore>> {
    Ok(Arc::new(S3ObjectStore::open(rest, guard)?))
}

#[cfg(not(feature = "s3"))]
fn open_s3(_rest: &str, _guard: &Guard) -> Result<Arc<dyn ObjectStore>> {
    bail!("S3 bucket support is not enabled in this build")
}

fn open_filesystem(root: &Path, guard: &Guard) -> Result<Arc<dyn ObjectStore>> {
    let opened = match guard.time_left() {
        Some(_) => FsObjectStore::open_existing(root),
        None => FsObjectStore::open(root),
    };
    Ok(Arc::new(opened.context(BucketUnavailable)?))
}

/// The directory bucket of a server that has no `--bucket` argument.
pub fn open_directory(root: &Path, metrics: &Metrics) -> Result<Arc<dyn ObjectStore>> {
    let guard = Guard::default();
    let inner = open_filesystem(root, &guard)?;
    Ok(measured::wrap(inner, None, metrics, &guard))
}

/// The object that [`check_access`] writes and reads back. No other code uses
/// it, so a check never touches repository data.
const READY_KEY: &str = "_tandem/ready";
/// Always the same bytes: two hosts of one bucket can check it at one time, and
/// neither must read an answer that looks wrong.
const READY_BYTES: &[u8] = b"tandem bucket check\n";

/// Why the host cannot use its bucket.
#[derive(Debug)]
pub struct AccessFailure {
    /// A fixed word that is safe to show to anybody.
    pub reason: &'static str,
    /// The complete error, for the log only.
    pub error: anyhow::Error,
}

/// Prove that the bucket can be written and read: do both.
///
/// Nothing weaker is evidence. A missing bucket answers a read with "no such
/// object", and a refused conditional write says nothing about a real one.
pub fn check_access(store: &dyn ObjectStore) -> std::result::Result<(), AccessFailure> {
    store
        .put_overwrite(READY_KEY, READY_BYTES)
        .map_err(|error| AccessFailure {
            reason: "bucket_write_failed",
            error,
        })?;
    let read = match store.get(READY_KEY) {
        Ok(Some(bytes)) if bytes == READY_BYTES => return Ok(()),
        Ok(Some(_)) => anyhow!("{READY_KEY} has other bytes than the ones just written"),
        Ok(None) => anyhow!("{READY_KEY} is missing just after it was written"),
        Err(error) => error,
    };
    Err(AccessFailure {
        reason: "bucket_read_failed",
        error: read,
    })
}

const PROBE_PREFIX: &str = "_tandem/probe/";
const STALE_ETAG: &str = "\"tandem-deliberately-stale-etag\"";

/// Prove that the bucket enforces conditional writes, or fail.
///
/// Config is not evidence: a store that silently ignores a condition lets a
/// lost update through unnoticed. So this makes such writes under a key of its
/// own and believes only what a read then returns. `id` must be new for each
/// call, because two servers can check one bucket at one time.
pub fn check_conditional_writes(store: &dyn ObjectStore, id: &str) -> Result<()> {
    let key = format!("{PROBE_PREFIX}{id}");
    let checked = check_conditions(store, &key);
    let deleted = store.delete(&key).context("delete the probe object");
    checked.and(deleted)
}

fn check_conditions(store: &dyn ObjectStore, key: &str) -> Result<()> {
    let read = || -> Result<(Vec<u8>, String)> {
        let object = store.get_with_etag(key).context("read the probe object")?;
        object.context("the probe object is missing just after it was written")
    };
    // The replies are not evidence: the client can repeat a write that worked,
    // and then reports a conflict with itself.
    store
        .put_immutable(key, b"first")
        .context("create the probe object")?;
    store
        .put_immutable(key, b"second")
        .context("create the probe object again")?;
    let (bytes, etag) = read()?;
    ensure!(
        bytes == b"first",
        "the bucket ignores `If-None-Match` on a write: {UNSUPPORTED}"
    );
    let replace = |bytes: &[u8], etag: &str| match store.compare_and_put(key, bytes, Some(etag)) {
        Ok(_) | Err(CasError::Conflict) => Ok(()),
        Err(CasError::Other(error)) => Err(error.context("replace the probe object")),
    };
    replace(b"stale", STALE_ETAG)?;
    ensure!(
        read()?.0 == b"first",
        "the bucket ignores `If-Match` on a write: {UNSUPPORTED}"
    );
    replace(b"fresh", &etag)?;
    ensure!(
        read()?.0 == b"fresh",
        "the bucket refuses a write with a correct `If-Match`: {UNSUPPORTED}"
    );
    Ok(())
}

const UNSUPPORTED: &str = "Tandem needs a bucket with conditional writes";

// ─── Keys and etags ───────────────────────────────────────────────────────────

fn content_etag(data: &[u8]) -> String {
    use blake2::Digest as _;
    let mut hasher = blake2::Blake2b512::new();
    hasher.update(data);
    let digest = hasher.finalize();
    let mut etag = String::with_capacity(34);
    etag.push('"');
    for byte in &digest[..16] {
        write!(&mut etag, "{byte:02x}").expect("writing to a String cannot fail");
    }
    etag.push('"');
    etag
}

fn validate_key(key: &str) -> Result<()> {
    if key.is_empty() {
        bail!("empty bucket key");
    }
    if key.contains(['\\', '\0']) || key.split('/').any(|part| matches!(part, "" | "." | "..")) {
        bail!("unsafe bucket key: {key}");
    }
    Ok(())
}

fn validate_prefix(prefix: &str) -> Result<()> {
    if !prefix.is_empty() {
        validate_key(prefix.strip_suffix('/').unwrap_or(prefix))
            .with_context(|| format!("unsafe bucket prefix: {prefix}"))?;
    }
    Ok(())
}

// ─── S3 backend ───────────────────────────────────────────────────────────────

/// Any S3-compatible endpoint, driven through the `object_store` crate.
#[cfg(feature = "s3")]
pub struct S3ObjectStore {
    inner: Arc<dyn object_store::ObjectStore>,
    /// `Some` for the whole life of the store; `None` only inside `drop`.
    /// See the `Drop` impl below for why it has to be takeable.
    runtime: Option<tokio::runtime::Runtime>,
    prefix: String,
    description: String,
    guard: Guard,
}

/// Shut the private runtime down without waiting for it.
///
/// Dropping a `Runtime` the ordinary way blocks until its worker threads stop,
/// and tokio panics rather than block when the drop happens on a reactor
/// thread. The server builds this store inside `run_serve`, which is such a
/// thread, so an error anywhere after the store is open would end as
/// "Cannot drop a runtime in a context where blocking is not allowed" — a
/// panic with none of the information the real error carried. Handing the
/// threads to `shutdown_background` lets the drop return at once, so the
/// error that started it survives to be reported.
#[cfg(feature = "s3")]
impl Drop for S3ObjectStore {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

#[cfg(feature = "s3")]
impl fmt::Debug for S3ObjectStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3ObjectStore")
            .field("location", &self.description)
            .finish()
    }
}

/// Parsed `s3://…` bucket specification.
#[derive(Debug, PartialEq, Eq)]
#[cfg(feature = "s3")]
struct S3Spec {
    bucket: String,
    prefix: String,
    endpoint: Option<String>,
    region: Option<String>,
    anonymous: bool,
    allow_http: Option<bool>,
    virtual_hosted: bool,
}

#[cfg(feature = "s3")]
fn parse_s3_spec(rest: &str) -> Result<S3Spec> {
    let (location, query) = match rest.split_once('?') {
        Some((location, query)) => (location, Some(query)),
        None => (rest, None),
    };
    let (bucket, prefix) = match location.split_once('/') {
        Some((bucket, prefix)) => (bucket, prefix.trim_matches('/')),
        None => (location, ""),
    };
    if bucket.is_empty() {
        bail!("s3 bucket name is missing (expected s3://<bucket>[/<prefix>])");
    }

    let mut spec = S3Spec {
        bucket: bucket.to_string(),
        prefix: if prefix.is_empty() {
            String::new()
        } else {
            format!("{prefix}/")
        },
        endpoint: std::env::var("AWS_ENDPOINT").ok(),
        region: std::env::var("AWS_REGION").ok(),
        anonymous: false,
        allow_http: None,
        virtual_hosted: false,
    };

    for pair in query.into_iter().flat_map(|q| q.split('&')) {
        if pair.is_empty() {
            continue;
        }
        let (name, value) = pair
            .split_once('=')
            .ok_or_else(|| anyhow!("bad bucket query parameter: {pair}"))?;
        match name {
            "endpoint" => spec.endpoint = Some(value.to_string()),
            "region" => spec.region = Some(value.to_string()),
            "anonymous" => spec.anonymous = parse_bool(value)?,
            "allow_http" => spec.allow_http = Some(parse_bool(value)?),
            "virtual_hosted" => spec.virtual_hosted = parse_bool(value)?,
            other => bail!("unknown bucket query parameter: {other}"),
        }
    }
    Ok(spec)
}

#[cfg(feature = "s3")]
fn parse_bool(value: &str) -> Result<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        other => bail!("expected a boolean, got {other}"),
    }
}

#[cfg(feature = "s3")]
impl S3ObjectStore {
    fn open(rest: &str, guard: &Guard) -> Result<Self> {
        let spec = parse_s3_spec(rest)?;

        let mut builder = object_store::aws::AmazonS3Builder::from_env()
            .with_http_connector(http_trace::ObservedConnector)
            .with_bucket_name(&spec.bucket)
            .with_region(spec.region.clone().unwrap_or_else(|| "us-east-1".into()))
            .with_virtual_hosted_style_request(spec.virtual_hosted)
            .with_conditional_put(object_store::aws::S3ConditionalPut::ETagMatch);

        if let Some(endpoint) = &spec.endpoint {
            builder = builder.with_endpoint(endpoint.clone());
        }
        let allow_http = spec.allow_http.unwrap_or_else(|| {
            spec.endpoint
                .as_deref()
                .map(|e| e.starts_with("http://"))
                .unwrap_or(false)
        });
        builder = builder.with_allow_http(allow_http);
        if spec.anonymous {
            builder = builder.with_skip_signature(true);
        }

        let inner = builder.build().context("configure S3 bucket")?;

        // A private runtime: the caller's reactor is blocked while these
        // futures run, so they must not need it to make progress.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("tandem-bucket")
            .build()
            .context("build bucket runtime")?;

        let description = match &spec.endpoint {
            Some(endpoint) => format!("s3://{}/{} @ {endpoint}", spec.bucket, spec.prefix),
            None => format!("s3://{}/{}", spec.bucket, spec.prefix),
        };

        Ok(Self {
            inner: Arc::new(inner),
            runtime: Some(runtime),
            prefix: spec.prefix,
            description,
            guard: guard.clone(),
        })
    }

    fn location(&self, key: &str) -> Result<object_store::path::Path> {
        validate_key(key)?;
        Ok(object_store::path::Path::from(format!(
            "{}{key}",
            self.prefix
        )))
    }

    /// Run a request on the private runtime and block until it finishes, or
    /// until the guard closes.
    ///
    /// `std::sync::mpsc::Receiver::recv` is used on purpose: tokio's blocking
    /// receivers panic when called from inside a runtime, and the server's
    /// publish path always is.
    fn block_on<F, T>(&self, request: F) -> object_store::Result<T>
    where
        F: std::future::Future<Output = object_store::Result<T>> + Send + 'static,
        T: Send + 'static,
    {
        let guard = self.guard.clone();
        let request = async move {
            guard.run(request).await.unwrap_or_else(|closed| {
                Err(object_store::Error::Generic {
                    store: "tandem",
                    source: closed.into(),
                })
            })
        };
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let runtime = self
            .runtime
            .as_ref()
            .expect("bucket runtime is only taken while dropping the store");
        use tracing::{instrument::WithSubscriber, Instrument};
        runtime.spawn(
            async move {
                let _ = tx.send(http_trace::observe(request).await);
            }
            .instrument(tracing::Span::current())
            .with_current_subscriber(),
        );
        rx.recv().expect("bucket runtime stopped unexpectedly")
    }

    fn put_with_mode(
        &self,
        key: &str,
        data: &[u8],
        mode: object_store::PutMode,
    ) -> std::result::Result<object_store::PutResult, object_store::Error> {
        let location = match self.location(key) {
            Ok(location) => location,
            Err(err) => {
                return Err(object_store::Error::Generic {
                    store: "tandem",
                    source: err.into(),
                })
            }
        };
        let inner = self.inner.clone();
        let payload = object_store::PutPayload::from(data.to_vec());
        let options = object_store::PutOptions::from(mode);
        self.block_on(async move { inner.put_opts(&location, payload, options).await })
    }
}

/// A version that the bucket did not name cannot protect the next write.
#[cfg(feature = "s3")]
fn required_etag(etag: Option<String>, key: &str) -> Result<String> {
    etag.ok_or_else(|| anyhow!("the bucket did not return an ETag for {key}"))
}

#[cfg(feature = "s3")]
impl ObjectStore for S3ObjectStore {
    fn backend_name(&self) -> &'static str {
        "s3"
    }

    fn describe(&self) -> String {
        self.description.clone()
    }

    fn put_immutable(&self, key: &str, data: &[u8]) -> Result<bool> {
        let _span = tracing::debug_span!("S3 adapter write", key_class = http_trace::key_class(key), key_fingerprint = %content_etag(key.as_bytes())).entered();
        match self.put_with_mode(key, data, object_store::PutMode::Create) {
            Ok(_) => Ok(true),
            // An earlier attempt, or another writer, got there first.
            Err(object_store::Error::AlreadyExists { .. }) => Ok(false),
            Err(err) => Err(anyhow!("put {key}: {err}")),
        }
    }

    fn exists(&self, key: &str) -> Result<bool> {
        let location = self.location(key)?;
        let inner = self.inner.clone();
        match self.block_on(async move { inner.head(&location).await }) {
            Ok(_) => Ok(true),
            Err(object_store::Error::NotFound { .. }) => Ok(false),
            Err(err) => Err(anyhow!("head {key}: {err}")),
        }
    }

    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        Ok(self.get_with_etag(key)?.map(|(bytes, _)| bytes))
    }

    fn get_with_etag(&self, key: &str) -> Result<Option<(Vec<u8>, String)>> {
        let location = self.location(key)?;
        let inner = self.inner.clone();
        let result = self.block_on(async move {
            let response = inner.get(&location).await?;
            let e_tag = response.meta.e_tag.clone();
            let bytes = response.bytes().await?;
            Ok::<_, object_store::Error>((bytes, e_tag))
        });
        match result {
            Ok((bytes, e_tag)) => Ok(Some((bytes.to_vec(), required_etag(e_tag, key)?))),
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(err) => Err(anyhow!("get {key}: {err}")),
        }
    }

    fn put_overwrite(&self, key: &str, data: &[u8]) -> Result<String> {
        let _span = tracing::debug_span!("S3 adapter write", key_class = http_trace::key_class(key), key_fingerprint = %content_etag(key.as_bytes())).entered();
        let result = self
            .put_with_mode(key, data, object_store::PutMode::Overwrite)
            .map_err(|err| anyhow!("put {key}: {err}"))?;
        required_etag(result.e_tag, key)
    }

    fn compare_and_put(
        &self,
        key: &str,
        data: &[u8],
        expected: Option<&str>,
    ) -> std::result::Result<String, CasError> {
        let _span = tracing::debug_span!("S3 adapter write", key_class = http_trace::key_class(key), key_fingerprint = %content_etag(key.as_bytes())).entered();
        let mode = match expected {
            Some(etag) => object_store::PutMode::Update(object_store::UpdateVersion {
                e_tag: Some(etag.to_string()),
                version: None,
            }),
            None => object_store::PutMode::Create,
        };
        match self.put_with_mode(key, data, mode) {
            Ok(result) => Ok(required_etag(result.e_tag, key)?),
            Err(object_store::Error::Precondition { .. })
            | Err(object_store::Error::AlreadyExists { .. })
            | Err(object_store::Error::NotFound { .. }) => Err(CasError::Conflict),
            Err(err) => Err(CasError::Other(anyhow!("conditional put {key}: {err}"))),
        }
    }

    fn list_prefix(&self, prefix: &str) -> Result<Vec<String>> {
        validate_prefix(prefix)?;
        let directory_prefix = match prefix.rfind('/') {
            Some(index) => &prefix[..=index],
            None => "",
        };
        let full_prefix = format!("{}{directory_prefix}", self.prefix);
        let list_prefix = if full_prefix.is_empty() {
            None
        } else {
            Some(object_store::path::Path::from(full_prefix))
        };
        let inner = self.inner.clone();
        let metas = self
            .block_on(async move {
                futures::TryStreamExt::try_collect::<Vec<_>>(inner.list(list_prefix.as_ref())).await
            })
            .with_context(|| format!("list {prefix}"))?;
        let mut keys: Vec<String> = metas
            .into_iter()
            .filter_map(|meta| {
                let location = meta.location.as_ref();
                let key = location.strip_prefix(&self.prefix)?;
                key.starts_with(prefix).then(|| key.to_string())
            })
            .collect();
        keys.sort();
        Ok(keys)
    }

    fn any_key_after(&self, after: &str) -> Result<Option<String>> {
        let offset = self.location(after)?;
        let prefix = match self.prefix.is_empty() {
            true => None,
            false => Some(object_store::path::Path::from(self.prefix.as_str())),
        };
        let inner = self.inner.clone();
        // The stream asks for the next page only when somebody reads that far.
        let first = self
            .block_on(async move {
                let mut keys = inner.list_with_offset(prefix.as_ref(), &offset);
                futures::TryStreamExt::try_next(&mut keys).await
            })
            .with_context(|| format!("list one key after {after}"))?;
        Ok(first.and_then(|meta| {
            let key = meta.location.as_ref().strip_prefix(&self.prefix)?;
            Some(key.to_string())
        }))
    }

    fn delete(&self, key: &str) -> Result<()> {
        let location = self.location(key)?;
        let inner = self.inner.clone();
        match self.block_on(async move { inner.delete(&location).await }) {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
            Err(err) => Err(anyhow!("delete {key}: {err}")),
        }
    }

    /// With as few requests as S3 allows: 1,000 keys each.
    fn delete_all(&self, keys: &[String]) -> Result<()> {
        use futures::{StreamExt as _, TryStreamExt as _};
        let locations: Vec<_> = keys
            .iter()
            .map(|key| self.location(key).map(Ok))
            .collect::<Result<_>>()?;
        let inner = self.inner.clone();
        self.block_on(async move {
            let deleted = inner.delete_stream(futures::stream::iter(locations).boxed());
            deleted.try_for_each(|_| async { Ok(()) }).await
        })
        .context("delete keys")
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// Every test that sends an S3 request must have a subscriber. A call site
    /// that a thread without one reaches first can stay off for all threads.
    #[cfg(feature = "s3")]
    fn with_http_trace(test: impl FnOnce()) -> http_trace::Capture {
        let output = http_trace::test_capture();
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(output.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, test);
        output
    }

    /// S3 answers 404 for a missing bucket too, and a read maps that to "no such
    /// object".
    #[cfg(feature = "s3")]
    #[test]
    fn an_access_check_fails_on_a_missing_s3_bucket() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let mut socket = socket.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 1024];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    let read = socket.read(&mut buffer).unwrap();
                    assert_ne!(read, 0, "the client closed the connection");
                    request.extend_from_slice(&buffer[..read]);
                }
                let body = "<Error><Code>NoSuchBucket</Code></Error>";
                let _ = write!(
                    socket,
                    "HTTP/1.1 404 Not Found\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        with_http_trace(|| {
            let spec = format!("missing?endpoint=http://{address}&anonymous=true");
            let store = S3ObjectStore::open(&spec, &Guard::default()).unwrap();
            assert_eq!(store.get(READY_KEY).unwrap(), None);
            assert_eq!(
                check_access(&store).unwrap_err().reason,
                "bucket_write_failed"
            );
        });
    }

    /// A repository without its index can have any number of objects.
    #[cfg(feature = "s3")]
    #[test]
    fn any_s3_key_is_found_with_one_request() {
        use std::io::{Read, Write};
        for (prefix, start) in [("", "_z"), ("repos/a%40b/", "repos%2Fa%40b%2F_z")] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let key = format!("{}wal/one", prefix.replace("%40", "@"));
            let server = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                let mut request = String::new();
                while !request.ends_with("\r\n\r\n") {
                    let mut byte = [0];
                    socket.read_exact(&mut byte).unwrap();
                    request.push(byte[0].into());
                }
                // There is a second page, and nobody answers a request for it.
                let body = format!(
                    "<ListBucketResult><IsTruncated>true</IsTruncated>\
                     <NextContinuationToken>next</NextContinuationToken>\
                     <Contents><Key>{key}</Key><Size>1</Size><ETag>\"e\"</ETag>\
                     <LastModified>2026-01-01T00:00:00.000Z</LastModified></Contents>\
                     </ListBucketResult>"
                );
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                request
            });
            with_http_trace(|| {
                let prefix = prefix.replace("%40", "@");
                let spec = format!("bucket/{prefix}?endpoint=http://{address}&anonymous=true");
                let store = S3ObjectStore::open(&spec, &Guard::default()).unwrap();
                assert_eq!(
                    store.any_key_after("_z").unwrap().as_deref(),
                    Some("wal/one")
                );
            });
            let request = server.join().unwrap();
            let parameter = format!("start-after={start}");
            let line = request.lines().next().unwrap().to_owned();
            assert!(
                line.split(['?', '&', ' ']).any(|part| part == parameter),
                "{line}"
            );
        }
    }

    /// A compaction deletes hundreds of entries. One request for each would be
    /// slower than the publishes that write them.
    #[cfg(feature = "s3")]
    #[test]
    fn many_s3_keys_are_deleted_with_one_request() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let answer = |body: &str| {
                let (mut socket, _) = listener.accept().unwrap();
                let mut request = String::new();
                while !request.ends_with("</Delete>") {
                    let mut byte = [0];
                    socket.read_exact(&mut byte).unwrap();
                    request.push(byte[0].into());
                }
                let length = body.len();
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}"
                )
                .unwrap();
                request
            };
            let deleted = "<Deleted><Key>prefix/wal/a</Key></Deleted>";
            let error = "<Error><Key>prefix/wal/b</Key><Code>AccessDenied</Code>\
                         <Message>no</Message></Error>";
            [
                answer(&format!(
                    "<DeleteResult>{deleted}<Deleted><Key>prefix/wal/b</Key></Deleted></DeleteResult>"
                )),
                answer(&format!("<DeleteResult>{deleted}{error}</DeleteResult>")),
            ]
        });
        with_http_trace(|| {
            let spec = format!("test/prefix?endpoint=http://{address}&anonymous=true");
            let store = S3ObjectStore::open(&spec, &Guard::default()).unwrap();
            let keys = ["wal/a".to_string(), "wal/b".to_string()];
            store.delete_all(&keys).unwrap();
            let error = store.delete_all(&keys).unwrap_err();
            assert!(format!("{error:#}").contains("wal/b"), "{error:#}");
            store.delete_all(&[]).unwrap();
        });
        for request in server.join().unwrap() {
            for key in ["prefix/wal/a", "prefix/wal/b"] {
                assert!(request.contains(&format!("<Key>{key}</Key>")), "{request}");
            }
        }
    }

    #[cfg(feature = "s3")]
    #[test]
    fn s3_attempt_trace_distinguishes_retry_and_missing_etag_rejection() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut methods = Vec::new();
            for (status, etag) in [(503, None), (200, Some("first")), (200, None)] {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                    .unwrap();
                let mut request = Vec::new();
                let mut byte = [0];
                while !request.ends_with(b"\r\n\r\n") {
                    socket.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                }
                let header = String::from_utf8(request).unwrap();
                methods.push(header.split_whitespace().next().unwrap().to_string());
                let length: usize = header
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse().unwrap())
                    })
                    .unwrap_or(0);
                socket.read_exact(&mut vec![0; length]).unwrap();
                let etag = etag
                    .map(|v| format!("ETag: \"{v}\"\r\n"))
                    .unwrap_or_default();
                write!(socket, "HTTP/1.1 {status} test\r\nContent-Length: 0\r\nLast-Modified: Tue, 15 Sep 2026 00:00:00 GMT\r\n{etag}Connection: close\r\n\r\n").unwrap();
            }
            methods
        });
        let output = with_http_trace(|| {
            let store = S3ObjectStore::open(
                &format!("test/prefix?endpoint=http://{address}&anonymous=true"),
                &Guard::default(),
            )
            .unwrap();
            assert_eq!(
                store.compare_and_put("index/heads", b"one", None).unwrap(),
                "\"first\""
            );
            let error = store
                .compare_and_put("index/heads", b"two", Some("\"first\""))
                .unwrap_err();
            assert!(error.to_string().contains("ETag"));
        });
        assert_eq!(server.join().unwrap(), ["PUT", "PUT", "PUT"]);
        let rows = output.events();
        let attempts: Vec<_> = rows
            .iter()
            .filter(|e| e["fields"]["message"] == "S3 HTTP attempt finished")
            .collect();
        assert_eq!(attempts.len(), 3);
        assert_eq!(attempts[0]["fields"]["status"], 503);
        assert_eq!(attempts[1]["fields"]["attempt"], 2);
        assert_eq!(attempts[1]["fields"]["previous_outcome"], "http_503");
        assert!(attempts[1]["fields"]["inter_attempt_us"].as_u64().unwrap() > 0);
        assert_eq!(attempts[1]["fields"]["etag_present"], true);
        assert_eq!(attempts[2]["fields"]["etag_present"], false);
    }

    /// Every backend must behave the same way for the WAL and index writes.
    fn assert_bucket_contract(store: &dyn ObjectStore, salt: &str) {
        let immutable = format!("wal/{salt}-entry");
        let index = format!("index/{salt}-heads.json");

        assert!(
            !store.exists(&immutable).unwrap(),
            "a key that was never written must not report as present"
        );
        assert!(
            store.put_immutable(&immutable, b"first").unwrap(),
            "the first immutable write must report that it stored the bytes"
        );
        assert!(
            store.exists(&immutable).unwrap(),
            "a key that was written must report as present"
        );
        // Immutable writes are idempotent, the first write wins, and the second
        // caller is told its bytes were not stored.
        assert!(
            !store.put_immutable(&immutable, b"second").unwrap(),
            "an immutable write over an existing key must report that it stored nothing"
        );
        assert_eq!(store.get(&immutable).unwrap().unwrap(), b"first");
        assert!(store.get("wal/definitely-absent").unwrap().is_none());

        // Creating the index requires that it does not exist yet.
        let etag = store.compare_and_put(&index, b"v1", None).unwrap();
        assert!(matches!(
            store.compare_and_put(&index, b"v1-again", None),
            Err(CasError::Conflict)
        ));

        // A stale etag is rejected; the fresh one is accepted.
        assert!(matches!(
            store.compare_and_put(&index, b"v2", Some("\"stale\"")),
            Err(CasError::Conflict)
        ));
        let etag2 = store.compare_and_put(&index, b"v2", Some(&etag)).unwrap();
        assert_ne!(etag, etag2);

        let (bytes, read_etag) = store.get_with_etag(&index).unwrap().unwrap();
        assert_eq!(bytes, b"v2");
        assert_eq!(read_etag, etag2);

        let after = format!("wal/{salt}");
        assert_eq!(store.any_key_after(&after).unwrap(), Some(immutable));

        check_conditional_writes(store, salt).unwrap();
        assert_eq!(store.list_prefix(PROBE_PREFIX).unwrap(), [""; 0]);
    }

    /// A bucket that does not keep the contract in one way.
    #[derive(Debug)]
    struct Broken {
        inner: FsObjectStore,
        fault: Fault,
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Fault {
        IgnoresCreateOnly,
        IgnoresTheVersion,
        RefusesEachVersion,
        /// Each write works, but its reply says that another one was first.
        RepeatsItsWrites,
        Offline,
    }

    impl ObjectStore for Broken {
        fn backend_name(&self) -> &'static str {
            "broken"
        }
        fn describe(&self) -> String {
            "broken".into()
        }
        fn put_immutable(&self, key: &str, data: &[u8]) -> Result<bool> {
            match self.fault {
                Fault::IgnoresCreateOnly => self.inner.put_overwrite(key, data).map(|_| true),
                Fault::RepeatsItsWrites => self.inner.put_immutable(key, data).map(|_| false),
                _ => self.inner.put_immutable(key, data),
            }
        }
        fn exists(&self, key: &str) -> Result<bool> {
            self.inner.exists(key)
        }
        fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
            self.inner.get(key)
        }
        fn get_with_etag(&self, key: &str) -> Result<Option<(Vec<u8>, String)>> {
            self.inner.get_with_etag(key)
        }
        fn put_overwrite(&self, key: &str, data: &[u8]) -> Result<String> {
            self.inner.put_overwrite(key, data)
        }
        fn compare_and_put(
            &self,
            key: &str,
            data: &[u8],
            expected: Option<&str>,
        ) -> std::result::Result<String, CasError> {
            match self.fault {
                Fault::IgnoresTheVersion => Ok(self.inner.put_overwrite(key, data)?),
                Fault::RefusesEachVersion => Err(CasError::Conflict),
                Fault::RepeatsItsWrites => {
                    self.inner.compare_and_put(key, data, expected)?;
                    Err(CasError::Conflict)
                }
                Fault::Offline => Err(CasError::Other(anyhow!("offline"))),
                Fault::IgnoresCreateOnly => self.inner.compare_and_put(key, data, expected),
            }
        }
        fn list_prefix(&self, prefix: &str) -> Result<Vec<String>> {
            self.inner.list_prefix(prefix)
        }
        fn any_key_after(&self, after: &str) -> Result<Option<String>> {
            self.inner.any_key_after(after)
        }
        fn delete(&self, key: &str) -> Result<()> {
            self.inner.delete(key)
        }
    }

    #[test]
    fn the_check_refuses_a_bucket_without_real_conditional_writes() {
        let check = |fault| {
            let dir = tempfile::tempdir().unwrap();
            let inner = FsObjectStore::open(dir.path()).unwrap();
            let store = Broken { inner, fault };
            let checked = check_conditional_writes(&store, "one");
            assert_eq!(store.list_prefix("").unwrap(), [""; 0], "{fault:?}");
            checked.map_err(|error| format!("{error:#}"))
        };
        for fault in [
            Fault::IgnoresCreateOnly,
            Fault::IgnoresTheVersion,
            Fault::RefusesEachVersion,
        ] {
            let error = check(fault).unwrap_err();
            assert!(error.contains(UNSUPPORTED), "{fault:?}: {error}");
        }
        check(Fault::RepeatsItsWrites).unwrap();
        // No answer is not the answer "not supported".
        let error = check(Fault::Offline).unwrap_err();
        assert!(error.contains("offline"), "{error}");
        assert!(!error.contains(UNSUPPORTED), "{error}");
    }

    #[test]
    fn two_servers_can_check_one_bucket_at_one_time() {
        let dir = tempfile::tempdir().unwrap();
        std::thread::scope(|scope| {
            for server in 0..4 {
                let store = FsObjectStore::open(dir.path()).unwrap();
                scope.spawn(move || {
                    for round in 0..20 {
                        check_conditional_writes(&store, &format!("{server}-{round}")).unwrap();
                    }
                });
            }
        });
    }

    #[test]
    fn filesystem_backend_honours_the_bucket_contract() {
        let tmp = tempfile::tempdir().unwrap();
        let store = FsObjectStore::open(tmp.path()).unwrap();
        assert_bucket_contract(&store, "fs");
        assert_eq!(store.any_key_after("wal/z").unwrap(), None);
        assert_eq!(store.backend_name(), "filesystem");
    }

    /// Two keys that share a stem must not share a temp file while being
    /// written, or concurrent writers of the two keys interleave.
    #[test]
    fn filesystem_backend_keeps_keys_with_a_shared_stem_apart() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(FsObjectStore::open(tmp.path()).unwrap());

        let threads: Vec<_> = ["index/heads.json", "index/heads.bak", "index/heads"]
            .into_iter()
            .map(|key| {
                let store = store.clone();
                std::thread::spawn(move || {
                    let payload = key.repeat(4096);
                    for _ in 0..20 {
                        store.put_overwrite(key, payload.as_bytes()).unwrap();
                        let read = store.get(key).unwrap().unwrap();
                        assert_eq!(
                            read,
                            payload.as_bytes(),
                            "key {key} was written through a shared temp file"
                        );
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
    }

    #[test]
    fn filesystem_backend_rejects_unsafe_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let store = FsObjectStore::open(tmp.path()).unwrap();
        assert!(store.get("../escape").is_err());
        assert!(store.get("/absolute").is_err());
        assert!(store.get("").is_err());
    }

    #[test]
    fn bucket_paths_distinguish_embedded_dots_from_path_components() {
        let tmp = tempfile::tempdir().unwrap();
        let store = FsObjectStore::open(tmp.path()).unwrap();
        // "trailing." is a valid workspace name.
        let key = "workspaces/trailing..json";
        store.put_immutable(key, b"saved").unwrap();
        assert_eq!(store.list_prefix("workspaces/trailing..").unwrap(), [key]);
        assert_eq!(store.get(key).unwrap().unwrap(), b"saved");
        for alias in ["workspaces/./a", "workspaces//a", "workspaces/../a", "a/"] {
            assert!(store.get(alias).is_err(), "{alias}");
        }
    }

    #[test]
    fn filesystem_lists_workspace_keys_containing_temp_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let store = FsObjectStore::open(tmp.path()).unwrap();
        let key = "workspaces/build.tmp-12-34.json";
        store.put_overwrite(key, b"saved").unwrap();
        assert_eq!(store.list_prefix("workspaces/").unwrap(), [key]);
    }

    #[test]
    fn filesystem_lists_repository_directories_with_temporary_suffixes() {
        let tmp = tempfile::tempdir().unwrap();
        let store = FsObjectStore::open(tmp.path()).unwrap();
        let key = "repos/build.tmp-12-34/index";
        store.put_overwrite(key, b"saved").unwrap();
        store
            .put_overwrite("repos/build/foo.tmp-12-34", b"temporary")
            .unwrap();
        assert_eq!(store.list_prefix("repos/build.tmp-12-34/").unwrap(), [key]);
        assert_eq!(store.list_prefix("repos/").unwrap(), [key]);
    }

    #[test]
    fn fs_store_list_prefix_and_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let store = FsObjectStore::open(tmp.path()).unwrap();
        for key in [
            "wal/aa",
            "wal/ab",
            "wal/cc",
            "index/heads.json",
            "workspaces/a.json",
        ] {
            store.put_overwrite(key, key.as_bytes()).unwrap();
        }
        let leftover_tmp = tmp.path().join("wal/aa.tmp-123-0");
        std::fs::write(&leftover_tmp, b"stale temp file").unwrap();
        assert!(tmp.path().join(".tandem-bucket-lock").exists());
        assert!(leftover_tmp.exists());

        assert_eq!(
            store.list_prefix("").unwrap(),
            vec![
                "index/heads.json",
                "wal/aa",
                "wal/ab",
                "wal/cc",
                "workspaces/a.json",
            ]
        );
        assert_eq!(
            store.list_prefix("wal/").unwrap(),
            vec!["wal/aa", "wal/ab", "wal/cc"]
        );
        assert_eq!(
            store.list_prefix("wal/a").unwrap(),
            vec!["wal/aa", "wal/ab"]
        );
        assert!(store.list_prefix("nonexistent/").unwrap().is_empty());

        let listed = store.list_prefix("").unwrap();
        assert!(!listed.iter().any(|key| key == ".tandem-bucket-lock"));
        assert!(!listed.iter().any(|key| key.contains(".tmp-")));

        for prefix in ["..", "/foo", "a\\b"] {
            assert!(
                store.list_prefix(prefix).is_err(),
                "prefix {prefix:?} must be rejected"
            );
        }

        store.delete("wal/aa").unwrap();
        store.delete("wal/aa").unwrap();
        assert_eq!(store.list_prefix("wal/").unwrap(), vec!["wal/ab", "wal/cc"]);
    }

    #[cfg(feature = "s3")]
    #[test]
    fn s3_spec_parsing() {
        let spec = parse_s3_spec("tandem-wal/repo-a?endpoint=http://127.0.0.1:8333&anonymous=true")
            .unwrap();
        assert_eq!(spec.bucket, "tandem-wal");
        assert_eq!(spec.prefix, "repo-a/");
        assert_eq!(spec.endpoint.as_deref(), Some("http://127.0.0.1:8333"));
        assert!(spec.anonymous);
        assert!(!spec.virtual_hosted);

        let bare = parse_s3_spec("tandem-wal").unwrap();
        assert_eq!(bare.bucket, "tandem-wal");
        assert_eq!(bare.prefix, "");

        assert!(parse_s3_spec("tandem-wal?nonsense=1").is_err());
        assert!(parse_s3_spec("").is_err());
    }

    /// Tier-2 validation (see the design doc): a real S3 API from SeaweedFS.
    /// Opt in with `TANDEM_TEST_S3_BUCKET=s3://<bucket>?endpoint=...`.
    #[cfg(feature = "s3")]
    #[test]
    fn s3_backend_honours_the_bucket_contract() {
        let Ok(spec) = std::env::var("TANDEM_TEST_S3_BUCKET") else {
            eprintln!("skipping: set TANDEM_TEST_S3_BUCKET to run the S3 backend test");
            return;
        };
        let store = open(&spec, &Metrics::default(), &Guard::default()).expect("open S3 bucket");
        assert_eq!(store.backend_name(), "s3");
        let salt = format!(
            "s3-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        assert_bucket_contract(store.as_ref(), &salt);
    }

    /// The server opens its bucket from inside the HTTP runtime, so the store
    /// is also dropped there whenever startup fails afterwards. A blocking
    /// drop turns that failure into a tokio panic and throws the real error
    /// away, so the drop must not block. No endpoint is contacted here:
    /// opening the store only builds the config and the private runtime.
    #[cfg(feature = "s3")]
    #[test]
    fn an_s3_store_can_be_dropped_from_inside_an_async_context() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let store = open(
                "s3://tandem-drop-probe?endpoint=http://127.0.0.1:1&anonymous=true",
                &Metrics::default(),
                &Guard::default(),
            )
            .expect("open S3 bucket");
            drop(store);
        });
    }
}
