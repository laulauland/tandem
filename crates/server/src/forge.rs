//! Self-hosted multi-repository Forge control plane.
//!
//! Repositories live under one bucket prefix (`repos/<name>`) and a flat
//! catalog is kept in a single CAS object `_forge/catalog.json`. Local jj
//! repositories are disposable caches under `<cache_root>/repos/<name>`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path as AxumPath, Query, Request, State};
use axum::http::{header, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use jj_tandem_protocol::forge::{
    CreateRepoRequest, ImportLocalGitRequest, ImportLocalGitResponse, ListReposResponse,
    RepoSummary,
};
use jj_tandem_protocol::names::RepositoryName;
use jj_tandem_protocol::wire;
use jj_tandem_repository::{ImportLocalGitSummary, Repository};
use jj_tandem_storage::{CasError, ObjectStore};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

use crate::auth::{self, AuthMode, PeerContext};
use crate::Server;

pub const CATALOG_KEY: &str = "_forge/catalog.json";
pub const DEFAULT_MAX_RESIDENT_ENGINES: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogRepo {
    name: String,
    #[serde(default)]
    description: Option<String>,
    created_at: u64,
    state: RepoState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum RepoState {
    Provisioning,
    Ready,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Catalog {
    #[serde(default)]
    repos: BTreeMap<String, CatalogRepo>,
}

enum CatalogInsert {
    Inserted,
    AlreadyExists,
}

enum CasWrite {
    Written,
    Conflict,
}

pub struct ForgeServer {
    cache_root: PathBuf,
    bucket_spec: String,
    bucket: Arc<dyn ObjectStore>,
    conditional_put: bool,
    engines: LoadingSlots<Server>,
    auth_mode: AuthMode,
    body_admission: Arc<Semaphore>,
    control_body_admission: Arc<Semaphore>,
    publish_admission: Arc<Semaphore>,
    faults: Arc<jj_tandem_repository::FaultPoints>,
    staging_budget: Arc<jj_tandem_repository::StagingBudget>,
    public_url: String,
    max_resident_engines: usize,
    github_app: Option<Arc<crate::github_mirror::GitHubAppAuth>>,
    mirror_notify: Arc<tokio::sync::Notify>,
}

impl ForgeServer {
    pub fn new(
        cache_root: PathBuf,
        bucket_spec: impl Into<String>,
        auth_mode: AuthMode,
    ) -> Result<Self> {
        let bucket_spec = bucket_spec.into();
        let bucket = jj_tandem_storage::open(&bucket_spec)
            .with_context(|| format!("open forge bucket {bucket_spec}"))?;
        let conditional_put = match jj_tandem_storage::probe_conditional_put(bucket.as_ref()) {
            Ok(supported) => supported,
            Err(error) => {
                tracing::warn!(
                    %error,
                    bucket = %bucket.describe(),
                    "conditional-put probe failed; using unconditional catalog writes"
                );
                false
            }
        };
        if !conditional_put {
            tracing::warn!(
                bucket = %bucket.describe(),
                "forge bucket does not enforce conditional puts; catalog writes rely on one active host"
            );
        }
        let public_url = std::env::var("TANDEM_PUBLIC_URL")
            .unwrap_or_default()
            .trim_end_matches('/')
            .to_string();
        let max_resident_engines = DEFAULT_MAX_RESIDENT_ENGINES;
        Ok(Self {
            cache_root,
            bucket_spec,
            bucket,
            conditional_put,
            engines: LoadingSlots::new(max_resident_engines),
            auth_mode,
            body_admission: Arc::new(Semaphore::new(crate::FORGE_BODY_ADMISSION)),
            control_body_admission: Arc::new(Semaphore::new(
                crate::FORGE_CONTROL_BODY_ADMISSION,
            )),
            publish_admission: Arc::new(Semaphore::new(crate::FORGE_PUBLISH_ADMISSION)),
            faults: jj_tandem_repository::FaultPoints::from_environment(),
            staging_budget: Arc::new(jj_tandem_repository::StagingBudget::default()),
            public_url,
            max_resident_engines,
            github_app: None,
            mirror_notify: Arc::new(tokio::sync::Notify::new()),
        })
    }

    pub fn with_github_app(
        mut self,
        github_app: Option<Arc<crate::github_mirror::GitHubAppAuth>>,
    ) -> Self {
        self.github_app = github_app;
        self
    }

    pub fn with_mirror_notify(mut self, mirror_notify: Arc<tokio::sync::Notify>) -> Self {
        self.mirror_notify = mirror_notify;
        self
    }

    pub fn with_max_resident_engines(mut self, maximum: usize) -> Self {
        let maximum = maximum.max(1);
        self.max_resident_engines = maximum;
        self.engines = LoadingSlots::new(maximum);
        self
    }

    pub fn with_public_url(mut self, public_url: impl Into<String>) -> Self {
        self.public_url = public_url.into().trim_end_matches('/').to_string();
        self
    }

    pub fn max_resident_engines(&self) -> usize {
        self.max_resident_engines
    }

    /// Evict resident engines that no active request is using.
    pub fn evict_idle(&self) -> usize {
        self.engines.evict_idle()
    }

    fn repo_cache_dir(&self, name: &str) -> PathBuf {
        self.cache_root.join("repos").join(name)
    }

    fn read_catalog(&self) -> Result<(Catalog, Option<String>)> {
        match self.bucket.get_with_etag(CATALOG_KEY)? {
            Some((bytes, etag)) => {
                let catalog: Catalog =
                    serde_json::from_slice(&bytes).context("decode forge catalog")?;
                Ok((catalog, Some(etag)))
            }
            None => Ok((Catalog::default(), None)),
        }
    }

    fn write_catalog(&self, catalog: &Catalog, expected: Option<&str>) -> Result<CasWrite> {
        let bytes = serde_json::to_vec(catalog).context("encode forge catalog")?;
        if self.conditional_put {
            match self.bucket.compare_and_put(CATALOG_KEY, &bytes, expected) {
                Ok(_) => Ok(CasWrite::Written),
                Err(CasError::Conflict) => Ok(CasWrite::Conflict),
                Err(CasError::Other(error)) => Err(error.context("write forge catalog")),
            }
        } else {
            self.bucket
                .put_overwrite(CATALOG_KEY, &bytes)
                .context("write forge catalog")?;
            Ok(CasWrite::Written)
        }
    }

    fn insert_provisioning(&self, record: CatalogRepo) -> Result<CatalogInsert> {
        for _ in 0..16 {
            let (mut catalog, etag) = self.read_catalog()?;
            if catalog.repos.contains_key(&record.name) {
                return Ok(CatalogInsert::AlreadyExists);
            }
            catalog.repos.insert(record.name.clone(), record.clone());
            match self.write_catalog(&catalog, etag.as_deref())? {
                CasWrite::Written => return Ok(CatalogInsert::Inserted),
                CasWrite::Conflict => continue,
            }
        }
        bail!("forge catalog insert conflicted repeatedly")
    }

    fn mark_ready(&self, name: &str) -> Result<bool> {
        for _ in 0..16 {
            let (mut catalog, etag) = self.read_catalog()?;
            let Some(record) = catalog.repos.get_mut(name) else {
                return Ok(false);
            };
            if record.state == RepoState::Ready {
                return Ok(true);
            }
            record.state = RepoState::Ready;
            match self.write_catalog(&catalog, etag.as_deref())? {
                CasWrite::Written => return Ok(true),
                CasWrite::Conflict => continue,
            }
        }
        bail!("forge catalog ready update conflicted repeatedly")
    }

    fn remove_provisioning_record(&self, name: &str) -> Result<()> {
        for _ in 0..16 {
            let (mut catalog, etag) = self.read_catalog()?;
            match catalog.repos.get(name) {
                None => return Ok(()),
                Some(record) if record.state != RepoState::Provisioning => return Ok(()),
                Some(_) => {}
            }
            catalog.repos.remove(name);
            match self.write_catalog(&catalog, etag.as_deref())? {
                CasWrite::Written => return Ok(()),
                CasWrite::Conflict => continue,
            }
        }
        bail!("forge catalog cleanup conflicted repeatedly")
    }

    fn remove_catalog_record(&self, name: &str) -> Result<bool> {
        for _ in 0..16 {
            let (mut catalog, etag) = self.read_catalog()?;
            if catalog.repos.remove(name).is_none() {
                return Ok(false);
            }
            match self.write_catalog(&catalog, etag.as_deref())? {
                CasWrite::Written => return Ok(true),
                CasWrite::Conflict => continue,
            }
        }
        bail!("forge catalog remove conflicted repeatedly")
    }

    fn open_engine(&self, name: &str, initialize: bool) -> Result<Arc<Server>> {
        let settings = crate::user_settings()?;
        let cache = self.repo_cache_dir(name);
        let bucket_spec = repository_bucket_spec(&self.bucket_spec, name);

        let open = || -> Result<Arc<Server>> {
            let repository = Repository::new_with_faults_and_budget(
                &settings,
                cache.clone(),
                Some(&bucket_spec),
                self.faults.clone(),
                self.staging_budget.clone(),
            )?;
            let server = Arc::new(
                Server::from_repository_with_admissions(
                    repository,
                    self.auth_mode.clone(),
                    self.body_admission.clone(),
                    self.control_body_admission.clone(),
                    self.publish_admission.clone(),
                )
                .with_github_app(self.github_app.clone())
                .with_mirror_notify(Arc::clone(&self.mirror_notify)),
            );
            if initialize {
                server.durably_initialize()?;
            }
            Ok(server)
        };

        let cache_existed = cache.exists();
        match open() {
            Ok(server) => Ok(server),
            Err(error) if !initialize && cache_existed => {
                tracing::warn!(
                    %error,
                    repository = name,
                    "discarding unusable repository cache and reconstructing from bucket"
                );
                std::fs::remove_dir_all(&cache)
                    .with_context(|| format!("discard repository cache {}", cache.display()))?;
                open().with_context(|| format!("reconstruct repository {name} from bucket"))
            }
            Err(error) => Err(error),
        }
    }

    fn import_engine(
        &self,
        name: &str,
        source: &Path,
        branch: Option<&str>,
    ) -> Result<(Arc<Server>, ImportLocalGitSummary)> {
        let settings = crate::user_settings()?;
        let cache = self.repo_cache_dir(name);
        let bucket_spec = repository_bucket_spec(&self.bucket_spec, name);
        let (repository, summary) = Repository::import_local_git_with_faults_and_budget(
            &settings,
            cache,
            Some(&bucket_spec),
            source,
            branch,
            self.faults.clone(),
            self.staging_budget.clone(),
        )?;
        let server = Arc::new(
            Server::from_repository_with_admissions(
                repository,
                self.auth_mode.clone(),
                self.body_admission.clone(),
                self.control_body_admission.clone(),
                self.publish_admission.clone(),
            )
            .with_github_app(self.github_app.clone())
            .with_mirror_notify(Arc::clone(&self.mirror_notify)),
        );
        Ok((server, summary))
    }

    fn import_bundle_engine(
        &self,
        name: &str,
        bundle_bytes: &[u8],
        branch: Option<&str>,
    ) -> Result<(Arc<Server>, ImportLocalGitSummary)> {
        let settings = crate::user_settings()?;
        let cache = self.repo_cache_dir(name);
        let bucket_spec = repository_bucket_spec(&self.bucket_spec, name);
        let (repository, summary) = Repository::import_git_bundle_with_faults_and_budget(
            &settings,
            cache,
            Some(&bucket_spec),
            bundle_bytes,
            branch,
            self.faults.clone(),
            self.staging_budget.clone(),
        )?;
        let server = Arc::new(
            Server::from_repository_with_admissions(
                repository,
                self.auth_mode.clone(),
                self.body_admission.clone(),
                self.control_body_admission.clone(),
                self.publish_admission.clone(),
            )
            .with_github_app(self.github_app.clone())
            .with_mirror_notify(Arc::clone(&self.mirror_notify)),
        );
        Ok((server, summary))
    }

    pub async fn compact_due_repos(self: &Arc<Self>) -> usize {
        let repo_names = match blocking(Arc::clone(self), |server| {
            Ok(server
                .read_catalog()?
                .0
                .repos
                .into_iter()
                .filter(|(_, record)| record.state == RepoState::Ready)
                .map(|(name, _)| name)
                .collect::<Vec<_>>())
        })
        .await
        {
            Ok(names) => names,
            Err(error) => {
                tracing::warn!(%error, "could not read forge catalog for background compaction");
                return 0;
            }
        };

        let mut compacted = 0usize;
        for name in repo_names {
            let loaded = blocking(Arc::clone(self), {
                let name = name.clone();
                move |server| {
                    if server.engines.at_capacity() {
                        server.engines.evict_idle();
                    }
                    server
                        .engines
                        .load(name.clone(), || server.open_engine(&name, false))
                }
            })
            .await;
            let engine = match loaded {
                Ok(engine) => engine,
                Err(error) => {
                    tracing::warn!(repository = %name, %error, "could not open repository for background compaction");
                    continue;
                }
            };
            match engine.compact_if_due().await {
                Ok(Some(stats)) => {
                    compacted += 1;
                    tracing::info!(
                        repository = %name,
                        checkpoint_id = %stats.checkpoint_id,
                        packed_objects = stats.packed_objects,
                        swept_wal_entries = stats.swept_wal_entries,
                        "background forge compaction completed"
                    );
                }
                Ok(None) => {
                    tracing::debug!(repository = %name, "background forge compaction skipped; repository is up to date");
                }
                Err(error) => {
                    tracing::warn!(repository = %name, %error, "background forge compaction failed");
                }
            }
        }
        compacted
    }

    /// Sync enabled GitHub mirrors across Ready repositories without loading
    /// non-mirrored or disabled repositories into memory.
    pub async fn sync_due_mirrors(self: &Arc<Self>) -> usize {
        if self.github_app.is_none() {
            return 0;
        }
        let repo_names = match blocking(Arc::clone(self), |server| {
            Ok(server
                .read_catalog()?
                .0
                .repos
                .into_iter()
                .filter(|(_, record)| record.state == RepoState::Ready)
                .map(|(name, _)| name)
                .collect::<Vec<_>>())
        })
        .await
        {
            Ok(names) => names,
            Err(error) => {
                tracing::warn!(%error, "could not read forge catalog for background GitHub mirror sync");
                return 0;
            }
        };

        let mut synced = 0usize;
        for name in repo_names {
            let mirror_enabled = blocking(Arc::clone(self), {
                let name = name.clone();
                move |server| {
                    let key = format!("repos/{name}/mirror/github.json");
                    let Some(bytes) = server.bucket.get(&key)? else {
                        return Ok(false);
                    };
                    let config: jj_tandem_protocol::forge::GitHubMirrorConfig =
                        serde_json::from_slice(&bytes)
                            .with_context(|| format!("decode mirror config {key}"))?;
                    Ok(config.enabled)
                }
            })
            .await;
            match mirror_enabled {
                Ok(true) => {}
                Ok(false) => continue,
                Err(error) => {
                    tracing::warn!(repository = %name, %error, "could not inspect GitHub mirror config");
                    continue;
                }
            }

            let loaded = blocking(Arc::clone(self), {
                let name = name.clone();
                move |server| {
                    if server.engines.at_capacity() {
                        server.engines.evict_idle();
                    }
                    server
                        .engines
                        .load(name.clone(), || server.open_engine(&name, false))
                }
            })
            .await;
            let engine = match loaded {
                Ok(engine) => engine,
                Err(error) => {
                    tracing::warn!(repository = %name, %error, "could not open repository for GitHub mirror sync");
                    continue;
                }
            };

            match engine.sync_github_mirror(false, false).await {
                Ok(response) => {
                    if !response.skipped {
                        synced += 1;
                        tracing::info!(
                            repository = %name,
                            refs = response.pushed_refs.len(),
                            "background forge GitHub mirror sync completed"
                        );
                    }
                }
                Err(error) => {
                    tracing::warn!(repository = %name, %error, "background forge GitHub mirror sync failed");
                }
            }
        }
        synced
    }

    fn install_engine(&self, name: &str, engine: Arc<Server>) {
        if !self
            .engines
            .insert_ready(name.to_string(), engine)
        {
            tracing::debug!(
                repository = name,
                max_resident_engines = self.max_resident_engines,
                "engine not cached because resident capacity is full"
            );
        }
    }

    fn remove_engine(&self, name: &str) -> bool {
        self.engines.remove(name)
    }

    fn remove_cache_dir(&self, name: &str) {
        let cache = self.repo_cache_dir(name);
        match std::fs::remove_dir_all(&cache) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(
                    %error,
                    repository = name,
                    path = %cache.display(),
                    "could not remove repository cache"
                );
            }
        }
    }
}

struct LoadingSlots<T> {
    entries: Mutex<HashMap<String, Arc<LoadSlot<T>>>>,
    max_resident: usize,
}

#[derive(Debug)]
struct EngineCapacity;

impl std::fmt::Display for EngineCapacity {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "resident repository engine capacity is full")
    }
}

impl std::error::Error for EngineCapacity {}

struct LoadSlot<T> {
    state: Mutex<LoadState<T>>,
    changed: Condvar,
}

enum LoadState<T> {
    Loading { waiters: usize },
    Ready(Arc<T>),
    Failed(Arc<str>),
}

impl<T> LoadingSlots<T> {
    fn new(max_resident: usize) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            max_resident,
        }
    }

    fn len(&self) -> usize {
        self.entries
            .lock()
            .map(|entries| entries.len())
            .unwrap_or_else(|error| error.into_inner().len())
    }

    fn at_capacity(&self) -> bool {
        self.len() >= self.max_resident
    }

    fn load(&self, name: String, open: impl FnOnce() -> Result<Arc<T>>) -> Result<Arc<T>> {
        let (slot, leader) = {
            let mut entries = self
                .entries
                .lock()
                .map_err(|error| anyhow::anyhow!("engine registry lock: {error}"))?;
            match entries.get(&name) {
                Some(slot) => (slot.clone(), false),
                None => {
                    if entries.len() >= self.max_resident {
                        return Err(EngineCapacity.into());
                    }
                    let slot = Arc::new(LoadSlot {
                        state: Mutex::new(LoadState::Loading { waiters: 0 }),
                        changed: Condvar::new(),
                    });
                    entries.insert(name.clone(), slot.clone());
                    (slot, true)
                }
            }
        };

        if leader {
            let opened = std::panic::catch_unwind(std::panic::AssertUnwindSafe(open))
                .map_err(|_| anyhow::anyhow!("repository engine loader panicked"))
                .and_then(|result| result);
            match opened {
                Ok(value) => {
                    {
                        *slot
                            .state
                            .lock()
                            .map_err(|error| anyhow::anyhow!("engine load slot lock: {error}"))? =
                            LoadState::Ready(value.clone());
                    }
                    slot.changed.notify_all();
                    Ok(value)
                }
                Err(error) => {
                    let message: Arc<str> = error.to_string().into();
                    {
                        *slot
                            .state
                            .lock()
                            .map_err(|error| anyhow::anyhow!("engine load slot lock: {error}"))? =
                            LoadState::Failed(message.clone());
                    }
                    slot.changed.notify_all();
                    if let Ok(mut entries) = self.entries.lock() {
                        if entries
                            .get(&name)
                            .is_some_and(|current| Arc::ptr_eq(current, &slot))
                        {
                            entries.remove(&name);
                        }
                    }
                    Err(error)
                }
            }
        } else {
            let mut state = slot
                .state
                .lock()
                .map_err(|error| anyhow::anyhow!("engine load slot lock: {error}"))?;
            let mut registered = false;
            loop {
                match &mut *state {
                    LoadState::Loading { waiters } => {
                        if !registered {
                            *waiters += 1;
                            registered = true;
                            slot.changed.notify_all();
                        }
                        state = slot
                            .changed
                            .wait(state)
                            .map_err(|error| anyhow::anyhow!("engine load slot wait: {error}"))?;
                    }
                    LoadState::Ready(value) => return Ok(value.clone()),
                    LoadState::Failed(message) => {
                        return Err(anyhow::anyhow!(message.to_string()))
                    }
                }
            }
        }
    }

    fn insert_ready(&self, name: String, value: Arc<T>) -> bool {
        self.evict_idle();
        let mut entries = match self.entries.lock() {
            Ok(entries) => entries,
            Err(error) => error.into_inner(),
        };
        if !entries.contains_key(&name) && entries.len() >= self.max_resident {
            return false;
        }
        entries.insert(
            name,
            Arc::new(LoadSlot {
                state: Mutex::new(LoadState::Ready(value)),
                changed: Condvar::new(),
            }),
        );
        true
    }

    fn remove(&self, name: &str) -> bool {
        match self.entries.lock() {
            Ok(mut entries) => entries.remove(name).is_some(),
            Err(error) => error.into_inner().remove(name).is_some(),
        }
    }

    fn evict_idle(&self) -> usize {
        let mut entries = match self.entries.lock() {
            Ok(entries) => entries,
            Err(error) => error.into_inner(),
        };
        let idle: Vec<String> = entries
            .iter()
            .filter_map(|(name, slot)| {
                let state = slot.state.lock().ok()?;
                match &*state {
                    LoadState::Ready(value) if Arc::strong_count(value) == 1 => Some(name.clone()),
                    _ => None,
                }
            })
            .collect();
        let count = idle.len();
        for name in idle {
            entries.remove(&name);
        }
        count
    }

    fn is_capacity_error(error: &anyhow::Error) -> bool {
        error.downcast_ref::<EngineCapacity>().is_some()
    }
}

fn repository_bucket_spec(root: &str, name: &str) -> String {
    let suffix = format!("repos/{name}");
    if let Some((base, query)) = root.split_once('?') {
        format!("{}/{suffix}?{query}", base.trim_end_matches('/'))
    } else {
        format!("{}/{suffix}", root.trim_end_matches('/'))
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn repo_summary(record: &CatalogRepo) -> RepoSummary {
    RepoSummary {
        name: record.name.clone(),
        description: record.description.clone(),
        created_at: record.created_at,
    }
}

// ─── Router ──────────────────────────────────────────────────────────────────

pub fn router(server: Arc<ForgeServer>) -> Router {
    Router::new()
        .route("/healthz", get(health))
        .route("/", get(homepage))
        .route("/architecture", get(architecture))
        .route("/site.css", get(site_css))
        .route("/api/whoami", get(whoami))
        .route("/api/openapi.json", get(openapi_json))
        .route("/api/repos", get(list_repos).post(create_repo))
        .route("/api/repos/{name}", delete(delete_repo))
        .route("/api/repos/{name}/import-local", post(import_local_repo))
        .route("/api/repos/{name}/import-bundle", post(import_bundle_repo))
        .fallback(forward_repository)
        .layer(axum::extract::DefaultBodyLimit::max(
            wire::MAX_REQUEST_BODY_BYTES,
        ))
        .with_state(server)
}

// ─── Errors and request helpers ──────────────────────────────────────────────

struct ForgeError {
    status: axum::http::StatusCode,
    message: String,
}

impl ForgeError {
    fn new(status: axum::http::StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    fn bad_request(message: impl Into<String>) -> Self {
        Self::new(axum::http::StatusCode::BAD_REQUEST, message)
    }

    fn internal(error: impl std::fmt::Display) -> Self {
        tracing::error!(%error, "forge request failed");
        Self::new(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            error.to_string(),
        )
    }
}

impl IntoResponse for ForgeError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(wire::ErrorBody {
                error: self.message,
            }),
        )
            .into_response()
    }
}

type ForgeResult<T> = std::result::Result<T, ForgeError>;

async fn blocking<T, F>(server: Arc<ForgeServer>, work: F) -> Result<T>
where
    F: FnOnce(&ForgeServer) -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    let span = tracing::Span::current();
    tokio::task::spawn_blocking(move || {
        let _entered = span.enter();
        work(&server)
    })
    .await
    .map_err(|error| anyhow::anyhow!("worker task failed: {error}"))?
}

fn auth_inputs(request: &Request) -> (Option<std::net::SocketAddr>, axum::http::HeaderMap) {
    let connect_info = request
        .extensions()
        .get::<ConnectInfo<std::net::SocketAddr>>()
        .map(|info| info.0)
        .or_else(|| {
            request
                .extensions()
                .get::<axum::extract::connect_info::MockConnectInfo<std::net::SocketAddr>>()
                .map(|info| info.0)
        });
    (connect_info, request.headers().clone())
}

async fn authenticate(
    server: &Arc<ForgeServer>,
    connect_info: Option<std::net::SocketAddr>,
    headers: &axum::http::HeaderMap,
    repo: Option<&str>,
) -> ForgeResult<PeerContext> {
    auth::authenticate_request(&server.auth_mode, connect_info, headers, repo)
        .await
        .map_err(|(status, message)| ForgeError::new(status, message))
}

fn require_admin(context: &PeerContext) -> ForgeResult<()> {
    if context.authority.is_admin() {
        Ok(())
    } else {
        Err(ForgeError::new(
            axum::http::StatusCode::FORBIDDEN,
            "admin authority is required for this operation",
        ))
    }
}

async fn request_body(request: Request) -> ForgeResult<Bytes> {
    axum::body::to_bytes(request.into_body(), wire::MAX_REQUEST_BODY_BYTES)
        .await
        .map_err(|error| {
            ForgeError::new(
                axum::http::StatusCode::PAYLOAD_TOO_LARGE,
                format!("request body could not be read: {error}"),
            )
        })
}

fn parse_json<T: DeserializeOwned>(body: &[u8]) -> ForgeResult<T> {
    serde_json::from_slice(body)
        .map_err(|error| ForgeError::bad_request(format!("invalid JSON body: {error}")))
}

async fn cleanup_failed_provisioning(server: Arc<ForgeServer>, name: String) {
    let cleanup_name = name.clone();
    let result = blocking(server, move |server| {
        if let Err(error) = server.remove_provisioning_record(&cleanup_name) {
            tracing::warn!(
                %error,
                repository = %cleanup_name,
                "failed to remove provisioning catalog entry"
            );
        }
        server.remove_cache_dir(&cleanup_name);
        Ok(())
    })
    .await;
    if let Err(error) = result {
        tracing::warn!(%error, repository = %name, "failed to clean up provisioning state");
    }
}

// ─── Site assets ─────────────────────────────────────────────────────────────

async fn health() -> &'static str {
    "ok\n"
}

async fn homepage(State(server): State<Arc<ForgeServer>>) -> Response {
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        render_html_asset(include_str!("../assets/homepage.html"), &server.public_url),
    )
        .into_response()
}

async fn architecture(State(server): State<Arc<ForgeServer>>) -> Response {
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        render_html_asset(
            include_str!("../assets/architecture.html"),
            &server.public_url,
        ),
    )
        .into_response()
}

async fn site_css() -> Response {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        include_str!("../assets/site.css"),
    )
        .into_response()
}

fn render_html_asset(asset: &str, public_url: &str) -> String {
    asset.replace("@@TANDEM_PUBLIC_URL@@", &escape_html(public_url))
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

// ─── Identity and repository catalog handlers ─────────────────────────────────

async fn whoami(State(server): State<Arc<ForgeServer>>, request: Request) -> ForgeResult<Response> {
    let (connect_info, headers) = auth_inputs(&request);
    let context = authenticate(&server, connect_info, &headers, None).await?;
    Ok(Json(context.to_whoami()).into_response())
}

async fn openapi_json(
    State(server): State<Arc<ForgeServer>>,
    request: Request,
) -> ForgeResult<Response> {
    let (connect_info, headers) = auth_inputs(&request);
    let _context = authenticate(&server, connect_info, &headers, None).await?;
    Ok(Json(crate::openapi::openapi_document()).into_response())
}

async fn list_repos(
    State(server): State<Arc<ForgeServer>>,
    request: Request,
) -> ForgeResult<Response> {
    let (connect_info, headers) = auth_inputs(&request);
    let context = authenticate(&server, connect_info, &headers, None).await?;
    let catalog = blocking(Arc::clone(&server), |server| {
        Ok(server.read_catalog()?.0)
    })
    .await
    .map_err(ForgeError::internal)?;
    let repos = catalog
        .repos
        .values()
        .filter(|record| record.state == RepoState::Ready)
        .filter(|record| {
            context.authority.is_admin()
                || context
                    .grants
                    .iter()
                    .any(|grant| grant.matches_repo(&record.name))
        })
        .map(repo_summary)
        .collect();
    Ok(Json(ListReposResponse { repos }).into_response())
}

async fn create_repo(
    State(server): State<Arc<ForgeServer>>,
    request: Request,
) -> ForgeResult<Response> {
    let (connect_info, headers) = auth_inputs(&request);
    let context = authenticate(&server, connect_info, &headers, None).await?;
    require_admin(&context)?;
    let body = request_body(request).await?;
    let request: CreateRepoRequest = parse_json(&body)?;
    let name = RepositoryName::parse(&request.name)
        .map_err(|error| ForgeError::bad_request(error.to_string()))?;
    let record = CatalogRepo {
        name: name.as_str().to_string(),
        description: request.description,
        created_at: unix_now(),
        state: RepoState::Provisioning,
    };

    let inserted = blocking(Arc::clone(&server), {
        let record = record.clone();
        move |server| server.insert_provisioning(record)
    })
    .await
    .map_err(ForgeError::internal)?;
    if matches!(inserted, CatalogInsert::AlreadyExists) {
        return Err(ForgeError::new(
            axum::http::StatusCode::CONFLICT,
            format!("repository {} already exists", name),
        ));
    }

    let engine_result = blocking(Arc::clone(&server), {
        let name = name.as_str().to_string();
        move |server| server.open_engine(&name, true)
    })
    .await;
    let engine = match engine_result {
        Ok(engine) => engine,
        Err(error) => {
            cleanup_failed_provisioning(Arc::clone(&server), name.as_str().to_string()).await;
            return Err(ForgeError::internal(error));
        }
    };

    let marked_result = blocking(Arc::clone(&server), {
        let name = name.as_str().to_string();
        move |server| server.mark_ready(&name)
    })
    .await;
    match marked_result {
        Ok(true) => {}
        Ok(false) => {
            cleanup_failed_provisioning(Arc::clone(&server), name.as_str().to_string()).await;
            return Err(ForgeError::new(
                axum::http::StatusCode::CONFLICT,
                format!("repository {name} disappeared from the catalog while provisioning"),
            ));
        }
        Err(error) => {
            cleanup_failed_provisioning(Arc::clone(&server), name.as_str().to_string()).await;
            return Err(ForgeError::internal(error));
        }
    }
    server.install_engine(name.as_str(), engine);
    Ok((
        axum::http::StatusCode::CREATED,
        Json(repo_summary(&record)),
    )
        .into_response())
}

#[derive(Deserialize, Default)]
struct DeleteRepoQuery {
    #[serde(default)]
    purge: bool,
}

#[derive(Deserialize, Default)]
struct ImportBundleQuery {
    #[serde(default)]
    branch: Option<String>,
}

async fn delete_repo(
    State(server): State<Arc<ForgeServer>>,
    AxumPath(name): AxumPath<String>,
    Query(query): Query<DeleteRepoQuery>,
    request: Request,
) -> ForgeResult<Response> {
    let (connect_info, headers) = auth_inputs(&request);
    let context = authenticate(&server, connect_info, &headers, None).await?;
    require_admin(&context)?;
    let name = RepositoryName::parse(&name)
        .map_err(|error| ForgeError::bad_request(error.to_string()))?;
    let removed = blocking(Arc::clone(&server), {
        let name = name.as_str().to_string();
        move |server| server.remove_catalog_record(&name)
    })
    .await
    .map_err(ForgeError::internal)?;
    if !removed {
        return Err(ForgeError::new(
            axum::http::StatusCode::NOT_FOUND,
            format!("repository {name} was not found"),
        ));
    }
    server.remove_engine(name.as_str());
    let server_for_cleanup = Arc::clone(&server);
    let cleanup_name = name.as_str().to_string();
    let purge = query.purge;
    let purge_result = tokio::task::spawn_blocking(move || -> Result<()> {
        server_for_cleanup.remove_cache_dir(&cleanup_name);
        if purge {
            let prefix = format!("repos/{cleanup_name}/");
            for key in server_for_cleanup.bucket.list_prefix(&prefix)? {
                server_for_cleanup
                    .bucket
                    .delete(&key)
                    .with_context(|| format!("purge bucket object {key}"))?;
            }
        }
        Ok(())
    })
    .await
    .map_err(|error| ForgeError::internal(format!("cleanup task failed: {error}")))?;
    if let Err(error) = purge_result {
        return Err(ForgeError::internal(error));
    }
    Ok(axum::http::StatusCode::NO_CONTENT.into_response())
}

fn is_local_git_repository(path: &Path) -> bool {
    path.exists()
        && (path.join(".git").exists()
            || (path.join("HEAD").is_file() && path.join("objects").is_dir()))
}

async fn import_local_repo(
    State(server): State<Arc<ForgeServer>>,
    AxumPath(name): AxumPath<String>,
    request: Request,
) -> ForgeResult<Response> {
    let (connect_info, headers) = auth_inputs(&request);
    let context = authenticate(&server, connect_info, &headers, None).await?;
    require_admin(&context)?;
    let name = RepositoryName::parse(&name)
        .map_err(|error| ForgeError::bad_request(error.to_string()))?;
    let body = request_body(request).await?;
    let request: ImportLocalGitRequest = parse_json(&body)?;

    let exists = blocking(Arc::clone(&server), {
        let name = name.as_str().to_string();
        move |server| {
            Ok(server
                .read_catalog()?
                .0
                .repos
                .contains_key(&name))
        }
    })
    .await
    .map_err(ForgeError::internal)?;
    if exists {
        return Err(ForgeError::new(
            axum::http::StatusCode::CONFLICT,
            format!("repository {name} already exists"),
        ));
    }

    let source = PathBuf::from(&request.path);
    if !is_local_git_repository(&source) {
        return Err(ForgeError::bad_request(format!(
            "source path {} is not a local Git repository",
            request.path
        )));
    }

    let record = CatalogRepo {
        name: name.as_str().to_string(),
        description: None,
        created_at: unix_now(),
        state: RepoState::Provisioning,
    };
    let inserted = blocking(Arc::clone(&server), {
        let record = record.clone();
        move |server| server.insert_provisioning(record)
    })
    .await
    .map_err(ForgeError::internal)?;
    if matches!(inserted, CatalogInsert::AlreadyExists) {
        return Err(ForgeError::new(
            axum::http::StatusCode::CONFLICT,
            format!("repository {name} already exists"),
        ));
    }

    let import_result = blocking(Arc::clone(&server), {
        let name = name.as_str().to_string();
        let source = source.clone();
        let branch = request.branch.clone();
        move |server| server.import_engine(&name, &source, branch.as_deref())
    })
    .await;
    let (engine, summary) = match import_result {
        Ok(imported) => imported,
        Err(error) => {
            cleanup_failed_provisioning(Arc::clone(&server), name.as_str().to_string()).await;
            return Err(ForgeError::internal(error));
        }
    };

    server.install_engine(name.as_str(), engine);
    let marked_result = blocking(Arc::clone(&server), {
        let name = name.as_str().to_string();
        move |server| server.mark_ready(&name)
    })
    .await;
    match marked_result {
        Ok(true) => {}
        Ok(false) => {
            server.remove_engine(name.as_str());
            cleanup_failed_provisioning(Arc::clone(&server), name.as_str().to_string()).await;
            return Err(ForgeError::new(
                axum::http::StatusCode::CONFLICT,
                format!("repository {name} disappeared from the catalog while importing"),
            ));
        }
        Err(error) => {
            server.remove_engine(name.as_str());
            cleanup_failed_provisioning(Arc::clone(&server), name.as_str().to_string()).await;
            return Err(ForgeError::internal(error));
        }
    }

    let response = ImportLocalGitResponse {
        repo: repo_summary(&record),
        imported_bookmarks: summary.imported_bookmarks,
        head_commit_id: summary.head_commit_id,
    };
    Ok((axum::http::StatusCode::CREATED, Json(response)).into_response())
}

async fn import_bundle_repo(
    State(server): State<Arc<ForgeServer>>,
    AxumPath(name): AxumPath<String>,
    Query(query): Query<ImportBundleQuery>,
    request: Request,
) -> ForgeResult<Response> {
    let (connect_info, headers) = auth_inputs(&request);
    let context = authenticate(&server, connect_info, &headers, None).await?;
    require_admin(&context)?;
    let name = RepositoryName::parse(&name)
        .map_err(|error| ForgeError::bad_request(error.to_string()))?;
    let bundle_bytes = request_body(request).await?;
    if bundle_bytes.is_empty() {
        return Err(ForgeError::bad_request("Git bundle payload is empty"));
    }

    let exists = blocking(Arc::clone(&server), {
        let name = name.as_str().to_string();
        move |server| {
            Ok(server
                .read_catalog()?
                .0
                .repos
                .contains_key(&name))
        }
    })
    .await
    .map_err(ForgeError::internal)?;
    if exists {
        return Err(ForgeError::new(
            axum::http::StatusCode::CONFLICT,
            format!("repository {name} already exists"),
        ));
    }

    let record = CatalogRepo {
        name: name.as_str().to_string(),
        description: None,
        created_at: unix_now(),
        state: RepoState::Provisioning,
    };
    let inserted = blocking(Arc::clone(&server), {
        let record = record.clone();
        move |server| server.insert_provisioning(record)
    })
    .await
    .map_err(ForgeError::internal)?;
    if matches!(inserted, CatalogInsert::AlreadyExists) {
        return Err(ForgeError::new(
            axum::http::StatusCode::CONFLICT,
            format!("repository {name} already exists"),
        ));
    }

    let import_result = blocking(Arc::clone(&server), {
        let name = name.as_str().to_string();
        let branch = query.branch.clone();
        move |server| server.import_bundle_engine(&name, &bundle_bytes, branch.as_deref())
    })
    .await;
    let (engine, summary) = match import_result {
        Ok(imported) => imported,
        Err(error) => {
            cleanup_failed_provisioning(Arc::clone(&server), name.as_str().to_string()).await;
            if let Some(invalid) = error.downcast_ref::<jj_tandem_repository::InvalidRequest>() {
                return Err(ForgeError::bad_request(invalid.0.clone()));
            }
            return Err(ForgeError::internal(error));
        }
    };

    server.install_engine(name.as_str(), engine);
    let marked_result = blocking(Arc::clone(&server), {
        let name = name.as_str().to_string();
        move |server| server.mark_ready(&name)
    })
    .await;
    match marked_result {
        Ok(true) => {}
        Ok(false) => {
            server.remove_engine(name.as_str());
            cleanup_failed_provisioning(Arc::clone(&server), name.as_str().to_string()).await;
            return Err(ForgeError::new(
                axum::http::StatusCode::CONFLICT,
                format!("repository {name} disappeared from the catalog while importing"),
            ));
        }
        Err(error) => {
            server.remove_engine(name.as_str());
            cleanup_failed_provisioning(Arc::clone(&server), name.as_str().to_string()).await;
            return Err(ForgeError::internal(error));
        }
    }

    let response = ImportLocalGitResponse {
        repo: repo_summary(&record),
        imported_bookmarks: summary.imported_bookmarks,
        head_commit_id: summary.head_commit_id,
    };
    Ok((axum::http::StatusCode::CREATED, Json(response)).into_response())
}

async fn forward_repository(
    State(server): State<Arc<ForgeServer>>,
    mut request: Request,
) -> ForgeResult<Response> {
    let path = request.uri().path().to_string();
    let Some(rest) = path.strip_prefix("/repos/") else {
        return Err(ForgeError::new(
            axum::http::StatusCode::NOT_FOUND,
            "not found",
        ));
    };
    let Some((raw_name, rest_path)) = rest.split_once('/') else {
        return Err(ForgeError::new(
            axum::http::StatusCode::NOT_FOUND,
            "not found",
        ));
    };
    if !rest_path.starts_with("api/") {
        return Err(ForgeError::new(
            axum::http::StatusCode::NOT_FOUND,
            "not found",
        ));
    }
    let name = RepositoryName::parse(raw_name).map_err(|_| {
        ForgeError::new(
            axum::http::StatusCode::NOT_FOUND,
            "repository was not found",
        )
    })?;

    let ready = blocking(Arc::clone(&server), {
        let name = name.as_str().to_string();
        move |server| {
            Ok(server
                .read_catalog()?
                .0
                .repos
                .get(&name)
                .is_some_and(|record| record.state == RepoState::Ready))
        }
    })
    .await
    .map_err(ForgeError::internal)?;
    if !ready {
        return Err(ForgeError::new(
            axum::http::StatusCode::NOT_FOUND,
            format!("repository {name} was not found"),
        ));
    }

    let (connect_info, headers) = auth_inputs(&request);
    let context = authenticate(&server, connect_info, &headers, Some(name.as_str())).await?;

    let loaded = blocking(Arc::clone(&server), {
        let name = name.as_str().to_string();
        move |server| {
            if server.engines.at_capacity() {
                server.engines.evict_idle();
            }
            server
                .engines
                .load(name.clone(), || server.open_engine(&name, false))
        }
    })
    .await;
    let engine = match loaded {
        Ok(engine) => engine,
        Err(error) => {
            return Err(if LoadingSlots::<Server>::is_capacity_error(&error) {
                ForgeError::new(
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    "forge repository capacity is full",
                )
            } else {
                ForgeError::internal(error)
            });
        }
    };

    let original_path = request.uri().path().to_string();
    let original_query = request.uri().query().map(str::to_string);
    let prefix = format!("/repos/{name}");
    let Some(stripped) = original_path.strip_prefix(&prefix) else {
        return Err(ForgeError::new(
            axum::http::StatusCode::NOT_FOUND,
            "repository path was not found",
        ));
    };
    let path_and_query = match original_query {
        Some(query) => format!("{stripped}?{query}"),
        None => stripped.to_string(),
    };
    let uri: Uri = path_and_query.parse().map_err(|error| {
        ForgeError::bad_request(format!("invalid forwarded repository URI: {error}"))
    })?;
    *request.uri_mut() = uri;
    let authority = context.authority.clone();
    request.extensions_mut().insert(authority);
    request.extensions_mut().insert(context);
    use tower::ServiceExt as _;
    let response = crate::http::router(engine)
        .oneshot(request)
        .await
        .unwrap_or_else(|never| match never {});
    Ok(response)
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::future::Future;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::pin::Pin;
    use std::process::Command;

    use axum::body::Body;
    use axum::http::{HeaderMap, Method, Request as HttpRequest, StatusCode};
    use jj_tandem_protocol::forge::{
        CheckRun, CheckStatus, ForgeGrant, ForgeRole, ListChecksResponse, SnapshotResponse,
        WhoAmIResponse,
    };
    use jj_tandem_protocol::hex::to_hex;
    use jj_tandem_repository::protos::simple_op_store::{Operation, View};
    use jj_tandem_repository::protos::simple_store::{tree_value, Commit, Tree};
    use prost::Message as _;
    use tower::ServiceExt as _;

    use crate::tailscale::{PeerResolver, TailscalePeer, DEFAULT_CAP_KEY};

    struct Harness {
        _dir: tempfile::TempDir,
        cache_root: PathBuf,
        forge: Arc<ForgeServer>,
        router: Router,
    }

    fn harness_with_forge(
        forge: ForgeServer,
        dir: tempfile::TempDir,
        cache_root: PathBuf,
    ) -> Harness {
        let forge = Arc::new(forge);
        let router = router(Arc::clone(&forge));
        Harness {
            _dir: dir,
            cache_root,
            forge,
            router,
        }
    }

    fn harness_with_auth(auth_mode: AuthMode) -> Harness {
        let dir = tempfile::tempdir().unwrap();
        let cache_root = dir.path().join("cache");
        let bucket = dir.path().join("bucket");
        let forge = ForgeServer::new(
            cache_root.clone(),
            bucket.to_string_lossy().to_string(),
            auth_mode,
        )
        .unwrap();
        harness_with_forge(forge, dir, cache_root)
    }

    fn harness() -> Harness {
        harness_with_auth(AuthMode::None)
    }

    fn grant(role: ForgeRole, repos: &[&str], workspace: Option<&str>) -> ForgeGrant {
        ForgeGrant {
            role,
            repos: repos.iter().map(|repo| (*repo).to_string()).collect(),
            workspace: workspace.map(str::to_string),
            status_write: false,
        }
    }

    fn build_request(
        method: Method,
        uri: &str,
        body: Option<Body>,
        headers: &[(&str, &str)],
        peer: Option<SocketAddr>,
    ) -> HttpRequest<Body> {
        let mut builder = HttpRequest::builder().method(method).uri(uri);
        if body.is_some() {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
        }
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let mut request = builder.body(body.unwrap_or_else(Body::empty)).unwrap();
        if let Some(peer) = peer {
            request.extensions_mut().insert(ConnectInfo(peer));
        }
        request
    }

    fn json_body(value: serde_json::Value) -> Body {
        Body::from(serde_json::to_vec(&value).unwrap())
    }

    async fn call(
        router: &Router,
        request: HttpRequest<Body>,
    ) -> (StatusCode, HeaderMap, Bytes) {
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, headers, bytes)
    }

    async fn call_simple(
        router: &Router,
        method: Method,
        uri: &str,
        body: Option<serde_json::Value>,
        headers: &[(&str, &str)],
    ) -> (StatusCode, Bytes) {
        let request = build_request(method, uri, body.map(json_body), headers, None);
        let (status, _, bytes) = call(router, request).await;
        (status, bytes)
    }

    async fn call_with_peer(
        router: &Router,
        method: Method,
        uri: &str,
        body: Option<serde_json::Value>,
        peer: SocketAddr,
    ) -> (StatusCode, Bytes) {
        let request = build_request(method, uri, body.map(json_body), &[], Some(peer));
        let (status, _, bytes) = call(router, request).await;
        (status, bytes)
    }

    fn run_git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).expect("git stdout is UTF-8")
    }

    fn create_source_git(dir: &Path) -> (PathBuf, Vec<u8>, String) {
        let source = dir.join("source-git");
        std::fs::create_dir_all(&source).unwrap();
        run_git(&source, &["init", "-q", "-b", "main"]);
        run_git(&source, &["config", "user.name", "Forge Test"]);
        run_git(&source, &["config", "user.email", "forge@example.com"]);
        run_git(&source, &["config", "commit.gpgsign", "false"]);
        let content = b"forge imported bytes \x00\xff\n".to_vec();
        std::fs::write(source.join("hello.txt"), &content).unwrap();
        std::fs::create_dir_all(source.join("nested")).unwrap();
        std::fs::write(source.join("nested/readme.txt"), b"nested\n").unwrap();
        run_git(&source, &["add", "--all"]);
        run_git(&source, &["commit", "-q", "-m", "initial import"]);
        let tip = run_git(&source, &["rev-parse", "HEAD"]).trim().to_string();
        (source, content, tip)
    }

    #[tokio::test]
    async fn site_assets_health_and_local_whoami_are_served() {
        let dir = tempfile::tempdir().unwrap();
        let cache_root = dir.path().join("cache");
        let bucket = dir.path().join("bucket");
        let forge = ForgeServer::new(
            cache_root.clone(),
            bucket.to_string_lossy().to_string(),
            AuthMode::None,
        )
        .unwrap()
        .with_public_url("https://forge.example.org/");
        let harness = harness_with_forge(forge, dir, cache_root);

        let (status, _, body) = call(
            &harness.router,
            build_request(Method::GET, "/healthz", None, &[], None),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(&body[..], b"ok\n");

        let (status, headers, body) = call(
            &harness.router,
            build_request(Method::GET, "/", None, &[], None),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
        let html = String::from_utf8(body.to_vec()).unwrap();
        assert!(html.contains("https://forge.example.org"));
        assert!(!html.contains("@@TANDEM_PUBLIC_URL@@"));

        let (status, _, body) = call(
            &harness.router,
            build_request(Method::GET, "/architecture", None, &[], None),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(String::from_utf8(body.to_vec()).unwrap().contains("Architecture"));

        let (status, headers, body) = call(
            &harness.router,
            build_request(Method::GET, "/site.css", None, &[], None),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "text/css; charset=utf-8");
        assert!(!body.is_empty());

        let (status, body) =
            call_simple(&harness.router, Method::GET, "/api/whoami", None, &[]).await;
        assert_eq!(status, StatusCode::OK);
        let who: WhoAmIResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(who.identity, "local");
        assert_eq!(who.auth_mode, "none");
        assert_eq!(who.role, ForgeRole::Admin);
        assert_eq!(who.workspace, None);
        assert_eq!(who.repos, vec!["*".to_string()]);
        assert_eq!(who.grants.len(), 1);

        let (status, body) = call_simple(
            &harness.router,
            Method::GET,
            "/api/whoami",
            None,
            &[("x-tandem-as", "readonly")],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let readonly: WhoAmIResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(readonly.identity, "local:readonly");
        assert_eq!(readonly.role, ForgeRole::ReadOnly);
    }

    #[tokio::test]
    async fn repo_catalog_create_list_delete_and_authz_statuses() {
        let harness = harness();
        let router = &harness.router;

        for actor in ["readonly", "workspace:agent-a"] {
            let (status, _) = call_simple(
                router,
                Method::POST,
                "/api/repos",
                Some(serde_json::json!({"name": "project"})),
                &[("x-tandem-as", actor)],
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "creating as {actor}");
        }

        let (status, _) = call_simple(
            router,
            Method::POST,
            "/api/repos",
            Some(serde_json::json!({"name": "Bad Name"})),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, _) = call_simple(
            router,
            Method::POST,
            "/api/repos",
            Some(serde_json::json!({"name": "project"})),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);

        let (status, _) = call_simple(
            router,
            Method::POST,
            "/api/repos",
            Some(serde_json::json!({"name": "project", "description": "again"})),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        let (status, body) = call_simple(
            router,
            Method::POST,
            "/api/repos",
            Some(serde_json::json!({"name": "documented", "description": "first"})),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let summary: RepoSummary = serde_json::from_slice(&body).unwrap();
        assert_eq!(summary.name, "documented");
        assert_eq!(summary.description.as_deref(), Some("first"));
        assert!(summary.created_at > 0);

        let (status, body) = call_simple(router, Method::GET, "/api/repos", None, &[]).await;
        assert_eq!(status, StatusCode::OK);
        let listed: ListReposResponse = serde_json::from_slice(&body).unwrap();
        let names: Vec<&str> = listed.repos.iter().map(|repo| repo.name.as_str()).collect();
        assert_eq!(names, vec!["documented", "project"]);

        for actor in ["readonly", "workspace:agent-a"] {
            let (status, _) = call_simple(
                router,
                Method::DELETE,
                "/api/repos/project",
                None,
                &[("x-tandem-as", actor)],
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "deleting as {actor}");
        }

        let (status, _) =
            call_simple(router, Method::DELETE, "/api/repos/Not-Valid", None, &[]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) =
            call_simple(router, Method::DELETE, "/api/repos/missing", None, &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, body) =
            call_simple(router, Method::DELETE, "/api/repos/project", None, &[]).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(body.is_empty());
        let (status, _) =
            call_simple(router, Method::DELETE, "/api/repos/project", None, &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, body) = call_simple(router, Method::GET, "/api/repos", None, &[]).await;
        assert_eq!(status, StatusCode::OK);
        let listed: ListReposResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(listed.repos.len(), 1);
        assert_eq!(listed.repos[0].name, "documented");
    }

    #[tokio::test]
    async fn import_local_git_and_forwarded_repository_reads_exact_file_bytes() {
        let harness = harness();
        let router = &harness.router;
        let (source, content, tip) = create_source_git(harness._dir.path());
        let source_text = source.to_string_lossy().to_string();

        let (status, body) = call_simple(
            router,
            Method::POST,
            "/api/repos/imported/import-local",
            Some(serde_json::json!({"path": source_text, "branch": "main"})),
            &[],
        )
        .await;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "body: {}",
            String::from_utf8_lossy(&body)
        );
        let imported: ImportLocalGitResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(imported.repo.name, "imported");
        assert!(imported.imported_bookmarks.contains(&"main".to_string()));
        assert_eq!(imported.head_commit_id.as_deref(), Some(tip.as_str()));

        let (status, _) = call_simple(
            router,
            Method::POST,
            "/api/repos/imported/import-local",
            Some(serde_json::json!({"path": source_text})),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        let (status, _) = call_simple(
            router,
            Method::POST,
            "/api/repos/Bad-Name/import-local",
            Some(serde_json::json!({"path": source_text})),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let missing_path = harness._dir.path().join("not-a-repo");
        let (status, _) = call_simple(
            router,
            Method::POST,
            "/api/repos/missing-source/import-local",
            Some(serde_json::json!({"path": missing_path.to_string_lossy()})),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, body) =
            call_simple(router, Method::GET, "/repos/imported/api/info", None, &[]).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let info: wire::RepoInfoBody = serde_json::from_slice(&body).unwrap();
        assert_eq!(info.backend_name, "tandem");

        let (status, body) =
            call_simple(router, Method::GET, "/repos/imported/api/heads", None, &[]).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let heads: wire::HeadsBody = serde_json::from_slice(&body).unwrap();
        let head = heads.heads.first().expect("imported head").clone();

        let (status, op_bytes) = call_simple(
            router,
            Method::GET,
            &format!("/repos/imported/api/ops/{head}"),
            None,
            &[],
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "get op body: {}",
            String::from_utf8_lossy(&op_bytes)
        );
        let operation = Operation::decode(op_bytes.as_ref()).unwrap();
        let view_hex = to_hex(&operation.view_id);

        let (status, view_bytes) = call_simple(
            router,
            Method::GET,
            &format!("/repos/imported/api/views/{view_hex}"),
            None,
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let view = View::decode(view_bytes.as_ref()).unwrap();
        let commit_id = view
            .wc_commit_ids
            .get("default")
            .or_else(|| view.wc_commit_ids.values().next())
            .expect("working-copy commit id");
        let commit_hex = to_hex(commit_id);

        let (status, commit_bytes) = call_simple(
            router,
            Method::GET,
            &format!("/repos/imported/api/objects/commit/{commit_hex}"),
            None,
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let commit = Commit::decode(commit_bytes.as_ref()).unwrap();
        let tree_id = commit.root_tree.first().expect("root tree id");
        let tree_hex = to_hex(tree_id);

        let (status, tree_bytes) = call_simple(
            router,
            Method::GET,
            &format!("/repos/imported/api/objects/tree/{tree_hex}"),
            None,
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let tree = Tree::decode(tree_bytes.as_ref()).unwrap();
        let hello = tree
            .entries
            .iter()
            .find(|entry| entry.name == "hello.txt")
            .expect("hello.txt in imported tree");
        let file_id = match hello
            .value
            .as_ref()
            .and_then(|value| value.value.as_ref())
            .expect("hello.txt value")
        {
            tree_value::Value::File(file) => file.id.clone(),
            other => panic!("unexpected tree entry value: {other:?}"),
        };
        let file_hex = to_hex(&file_id);

        let (status, file_bytes) = call_simple(
            router,
            Method::GET,
            &format!("/repos/imported/api/objects/file/{file_hex}"),
            None,
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(file_bytes.as_ref(), content.as_slice());

        let readonly_request = build_request(
            Method::GET,
            &format!("/repos/imported/api/objects/file/{file_hex}"),
            None,
            &[("x-tandem-as", "readonly")],
            None,
        );
        let (status, _, readonly_bytes) = call(router, readonly_request).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(readonly_bytes.as_ref(), content.as_slice());

        let denied_request = build_request(
            Method::POST,
            "/repos/imported/api/objects/file",
            Some(Body::from("denied")),
            &[("x-tandem-as", "readonly")],
            None,
        );
        let (status, _, _) = call(router, denied_request).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, _) = call_simple(
            router,
            Method::POST,
            "/api/repos/failed-import/import-local",
            Some(serde_json::json!({"path": source_text, "branch": "no-such-branch"})),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        let (_, body) = call_simple(router, Method::GET, "/api/repos", None, &[]).await;
        let listed: ListReposResponse = serde_json::from_slice(&body).unwrap();
        assert!(!listed.repos.iter().any(|repo| repo.name == "failed-import"));
        assert!(!harness.cache_root.join("repos/failed-import").exists());

        let (status, _) =
            call_simple(router, Method::GET, "/repos/no-such-repo/api/heads", None, &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _) =
            call_simple(router, Method::DELETE, "/api/repos/imported", None, &[]).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) =
            call_simple(router, Method::GET, "/repos/imported/api/heads", None, &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    struct MapResolver {
        peers: HashMap<IpAddr, TailscalePeer>,
    }

    impl PeerResolver for MapResolver {
        fn whois<'a>(
            &'a self,
            peer: SocketAddr,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<TailscalePeer>> + Send + 'a>> {
            let result = self
                .peers
                .get(&peer.ip())
                .cloned()
                .ok_or_else(|| format!("unknown peer {}", peer.ip()));
            Box::pin(async move { result.map_err(anyhow::Error::msg) })
        }
    }

    fn tailscale_peer(login: Option<&str>, node: &str, grants: Vec<ForgeGrant>) -> TailscalePeer {
        TailscalePeer {
            login_name: login.map(str::to_string),
            node_name: node.to_string(),
            tags: Vec::new(),
            grants,
        }
    }

    #[tokio::test]
    async fn tailscale_cap_map_controls_admin_workspace_readonly_and_repo_scope() {
        let mut peers = HashMap::new();
        peers.insert(
            IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)),
            tailscale_peer(
                Some("admin@example.com"),
                "admin-node",
                vec![grant(ForgeRole::Admin, &["*"], None)],
            ),
        );
        peers.insert(
            IpAddr::V4(Ipv4Addr::new(100, 64, 0, 2)),
            tailscale_peer(
                Some("agent@example.com"),
                "agent-node",
                vec![grant(ForgeRole::Workspace, &["project"], Some("$node"))],
            ),
        );
        peers.insert(
            IpAddr::V4(Ipv4Addr::new(100, 64, 0, 3)),
            tailscale_peer(
                None,
                "ci-node",
                vec![grant(ForgeRole::ReadOnly, &["*"], None)],
            ),
        );
        peers.insert(
            IpAddr::V4(Ipv4Addr::new(100, 64, 0, 4)),
            tailscale_peer(
                Some("scoped@example.com"),
                "scoped-node",
                vec![grant(ForgeRole::ReadOnly, &["other"], None)],
            ),
        );

        let dir = tempfile::tempdir().unwrap();
        let cache_root = dir.path().join("cache");
        let bucket = dir.path().join("bucket");
        let forge = ForgeServer::new(
            cache_root.clone(),
            bucket.to_string_lossy().to_string(),
            AuthMode::Tailscale {
                resolver: Arc::new(MapResolver { peers }),
                cap_key: DEFAULT_CAP_KEY.to_string(),
            },
        )
        .unwrap();
        let harness = harness_with_forge(forge, dir, cache_root);
        let router = &harness.router;

        let admin = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)), 4000);
        let workspace = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 2)), 4000);
        let readonly = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 3)), 4000);
        let scoped = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 4)), 4000);

        for name in ["project", "other"] {
            let (status, body) = call_with_peer(
                router,
                Method::POST,
                "/api/repos",
                Some(serde_json::json!({"name": name})),
                admin,
            )
            .await;
            assert_eq!(
                status,
                StatusCode::CREATED,
                "creating {name}: {}",
                String::from_utf8_lossy(&body)
            );
            let summary: RepoSummary = serde_json::from_slice(&body).unwrap();
            assert_eq!(summary.name, name);
        }

        let (status, body) =
            call_with_peer(router, Method::GET, "/api/whoami", None, admin).await;
        assert_eq!(status, StatusCode::OK);
        let who: WhoAmIResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(who.identity, "admin@example.com");
        assert_eq!(who.node_name.as_deref(), Some("admin-node"));
        assert_eq!(who.auth_mode, "tailscale");
        assert_eq!(who.role, ForgeRole::Admin);
        assert_eq!(who.workspace, None);
        assert_eq!(who.repos, vec!["*".to_string()]);

        let (status, body) =
            call_with_peer(router, Method::GET, "/api/whoami", None, workspace).await;
        assert_eq!(status, StatusCode::OK);
        let who: WhoAmIResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(who.identity, "agent@example.com");
        assert_eq!(who.node_name.as_deref(), Some("agent-node"));
        assert_eq!(who.role, ForgeRole::Workspace);
        assert_eq!(who.workspace.as_deref(), Some("agent-node"));
        assert_eq!(who.repos, vec!["project".to_string()]);
        assert_eq!(who.grants[0].workspace.as_deref(), Some("$node"));

        let (status, body) =
            call_with_peer(router, Method::GET, "/api/repos", None, workspace).await;
        assert_eq!(status, StatusCode::OK);
        let listed: ListReposResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            listed
                .repos
                .iter()
                .map(|repo| repo.name.as_str())
                .collect::<Vec<_>>(),
            vec!["project"]
        );
        let (status, _) = call_with_peer(
            router,
            Method::GET,
            "/repos/project/api/heads",
            None,
            workspace,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = call_with_peer(
            router,
            Method::GET,
            "/repos/other/api/heads",
            None,
            workspace,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, body) =
            call_with_peer(router, Method::GET, "/api/whoami", None, readonly).await;
        assert_eq!(status, StatusCode::OK);
        let who: WhoAmIResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(who.identity, "ci-node");
        assert_eq!(who.role, ForgeRole::ReadOnly);
        let (status, _) = call_with_peer(
            router,
            Method::GET,
            "/repos/project/api/heads",
            None,
            readonly,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = call_with_peer(
            router,
            Method::POST,
            "/repos/project/api/objects/file",
            Some(serde_json::json!({"payload": "denied"})),
            readonly,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = call_with_peer(
            router,
            Method::POST,
            "/api/repos",
            Some(serde_json::json!({"name": "denied"})),
            readonly,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, body) =
            call_with_peer(router, Method::GET, "/api/repos", None, scoped).await;
        assert_eq!(status, StatusCode::OK);
        let listed: ListReposResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            listed
                .repos
                .iter()
                .map(|repo| repo.name.as_str())
                .collect::<Vec<_>>(),
            vec!["other"]
        );
        let (status, _) = call_with_peer(
            router,
            Method::GET,
            "/repos/project/api/heads",
            None,
            scoped,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = call_with_peer(
            router,
            Method::GET,
            "/repos/other/api/heads",
            None,
            scoped,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[test]
    fn loading_slots_evict_idle_and_enforce_capacity() {
        let slots: LoadingSlots<usize> = LoadingSlots::new(2);
        let first = slots.load("first".into(), || Ok(Arc::new(1))).unwrap();
        let second = slots.load("second".into(), || Ok(Arc::new(2))).unwrap();
        assert_eq!(slots.len(), 2);
        assert_eq!(slots.evict_idle(), 0, "held engines are not idle");

        let error = slots
            .load("third".into(), || Ok(Arc::new(3)))
            .unwrap_err();
        assert!(LoadingSlots::<usize>::is_capacity_error(&error));

        drop(first);
        assert_eq!(slots.evict_idle(), 1);
        assert_eq!(slots.len(), 1);
        let third = slots.load("third".into(), || Ok(Arc::new(3))).unwrap();
        assert_eq!(*third, 3);
        assert_eq!(slots.len(), 2);

        let reused = slots
            .load("second".into(), || -> Result<Arc<usize>> {
                panic!("resident engine must be reused")
            })
            .unwrap();
        assert_eq!(*reused, 2);

        drop(second);
        drop(third);
        drop(reused);
        assert_eq!(slots.evict_idle(), 2);
        assert_eq!(slots.len(), 0);
    }

    #[tokio::test]
    async fn openapi_document_is_served_and_covers_control_and_repository_routes() {
        let harness = harness();
        let (status, body) = call_simple(
            &harness.router,
            Method::GET,
            "/api/openapi.json",
            None,
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let doc: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(doc["openapi"], "3.1.0");
        assert!(doc["info"]["title"].is_string());
        assert!(doc["info"]["version"].is_string());
        for path in [
            "/healthz",
            "/api/whoami",
            "/api/repos",
            "/api/repos/{name}",
            "/api/repos/{name}/import-local",
            "/api/openapi.json",
            "/api/land",
            "/api/checks",
            "/api/workspaces/{id}/snapshot",
            "/api/trees:prefetch",
            "/api/search",
        ] {
            assert!(
                doc["paths"].get(path).is_some(),
                "OpenAPI document is missing path {path}"
            );
        }
    }

    #[tokio::test]
    async fn auth_none_ci_identity_reports_checks_through_forge_router() {
        let harness = harness();
        let router = &harness.router;

        let (status, body) = call_simple(
            router,
            Method::POST,
            "/api/repos",
            Some(serde_json::json!({"name": "project"})),
            &[],
        )
        .await;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "create repo: {}",
            String::from_utf8_lossy(&body)
        );

        let (status, body) = call_simple(
            router,
            Method::POST,
            "/repos/project/api/workspaces/ws/snapshot",
            Some(serde_json::json!({
                "description": "seed",
                "changes": [{
                    "path": "hello.txt",
                    "action": "upsert",
                    "contentBase64": "aGVsbG8K"
                }]
            })),
            &[],
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "snapshot: {}",
            String::from_utf8_lossy(&body)
        );
        let snapshot: SnapshotResponse = serde_json::from_slice(&body).unwrap();

        let (status, body) = call_simple(
            router,
            Method::GET,
            "/api/whoami",
            None,
            &[("x-tandem-as", "ci")],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let who: WhoAmIResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(who.identity, "local:ci");
        assert_eq!(who.role, ForgeRole::ReadOnly);
        assert!(who.can_write_checks);
        assert_eq!(who.grants.len(), 1);
        assert!(who.grants[0].status_write);

        let (status, body) = call_simple(
            router,
            Method::POST,
            "/repos/project/api/checks",
            Some(serde_json::json!({
                "name": "lint",
                "changeId": snapshot.change_id,
                "commitId": snapshot.commit_id,
                "status": "passed"
            })),
            &[("x-tandem-as", "ci")],
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "report check: {}",
            String::from_utf8_lossy(&body)
        );
        let run: CheckRun = serde_json::from_slice(&body).unwrap();
        assert_eq!(run.name, "lint");
        assert_eq!(run.reporter, "local:ci");
        assert_eq!(run.status, CheckStatus::Passed);

        let (status, body) = call_simple(
            router,
            Method::GET,
            "/repos/project/api/checks?rev=workspace:ws",
            None,
            &[("x-tandem-as", "readonly")],
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "list checks: {}",
            String::from_utf8_lossy(&body)
        );
        let listed: ListChecksResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(listed.checks.len(), 1);
        assert_eq!(listed.checks[0].name, "lint");
        assert_eq!(listed.checks[0].reporter, "local:ci");
    }

    #[tokio::test]
    async fn tailscale_tag_ci_reports_checks_as_peer_identity() {
        let mut peers = HashMap::new();
        let admin = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 21)), 4000);
        let ci = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 22)), 4000);
        peers.insert(
            admin.ip(),
            tailscale_peer(
                Some("admin@example.com"),
                "admin-node",
                vec![grant(ForgeRole::Admin, &["*"], None)],
            ),
        );
        peers.insert(
            ci.ip(),
            TailscalePeer {
                login_name: None,
                node_name: "ci-node".to_string(),
                tags: vec!["tag:ci".to_string()],
                grants: Vec::new(),
            },
        );

        let dir = tempfile::tempdir().unwrap();
        let cache_root = dir.path().join("cache");
        let bucket = dir.path().join("bucket");
        let forge = ForgeServer::new(
            cache_root.clone(),
            bucket.to_string_lossy().to_string(),
            AuthMode::Tailscale {
                resolver: Arc::new(MapResolver { peers }),
                cap_key: DEFAULT_CAP_KEY.to_string(),
            },
        )
        .unwrap();
        let harness = harness_with_forge(forge, dir, cache_root);
        let router = &harness.router;

        let (status, body) = call_with_peer(
            router,
            Method::POST,
            "/api/repos",
            Some(serde_json::json!({"name": "project"})),
            admin,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "create repo: {}",
            String::from_utf8_lossy(&body)
        );

        let (status, body) = call_with_peer(
            router,
            Method::POST,
            "/repos/project/api/workspaces/ws/snapshot",
            Some(serde_json::json!({
                "description": "seed",
                "changes": [{
                    "path": "hello.txt",
                    "action": "upsert",
                    "contentBase64": "aGVsbG8K"
                }]
            })),
            admin,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "snapshot: {}",
            String::from_utf8_lossy(&body)
        );
        let snapshot: SnapshotResponse = serde_json::from_slice(&body).unwrap();

        let (status, body) =
            call_with_peer(router, Method::GET, "/api/whoami", None, ci).await;
        assert_eq!(status, StatusCode::OK);
        let who: WhoAmIResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(who.identity, "ci-node");
        assert_eq!(who.role, ForgeRole::ReadOnly);
        assert!(who.can_write_checks);
        assert_eq!(who.grants.len(), 1);
        assert!(who.grants[0].status_write);

        let (status, body) = call_with_peer(
            router,
            Method::POST,
            "/repos/project/api/checks",
            Some(serde_json::json!({
                "name": "lint",
                "changeId": snapshot.change_id,
                "commitId": snapshot.commit_id,
                "status": "passed",
                "summary": "all good"
            })),
            ci,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "report check: {}",
            String::from_utf8_lossy(&body)
        );
        let run: CheckRun = serde_json::from_slice(&body).unwrap();
        assert_eq!(run.name, "lint");
        assert_eq!(run.reporter, "ci-node");
        assert_eq!(run.status, CheckStatus::Passed);
        assert_eq!(run.change_id, snapshot.change_id);
        assert_eq!(run.commit_id, snapshot.commit_id);

        let (status, body) = call_with_peer(
            router,
            Method::GET,
            "/repos/project/api/checks?rev=workspace:ws",
            None,
            ci,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "list checks: {}",
            String::from_utf8_lossy(&body)
        );
        let listed: ListChecksResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(listed.checks.len(), 1);
        assert_eq!(listed.checks[0].name, "lint");
        assert_eq!(listed.checks[0].reporter, "ci-node");
    }

    #[tokio::test]
    async fn forge_evict_idle_drops_unused_resident_engines() {
        let harness = harness();
        let (status, _) = call_simple(
            &harness.router,
            Method::POST,
            "/api/repos",
            Some(serde_json::json!({"name": "idle-repo"})),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(
            harness.forge.max_resident_engines(),
            DEFAULT_MAX_RESIDENT_ENGINES
        );
        assert_eq!(harness.forge.evict_idle(), 1);
        assert_eq!(harness.forge.evict_idle(), 0);
    }

    #[tokio::test]
    async fn forge_import_bundle_export_purge_and_compact_due_repos() {
        let harness = harness();
        let temp = tempfile::TempDir::new().unwrap();
        let source = temp.path().join("src");
        std::fs::create_dir_all(&source).unwrap();
        for args in [
            vec!["init", "--quiet", "-b", "main"],
            vec!["config", "user.name", "Forge Bundle Test"],
            vec!["config", "user.email", "bundle@example.com"],
            vec!["config", "commit.gpgsign", "false"],
        ] {
            let status = Command::new("git").arg("-C").arg(&source).args(&args).status().unwrap();
            assert!(status.success());
        }
        std::fs::write(source.join("file.txt"), b"hello bundle\n").unwrap();
        assert!(Command::new("git").arg("-C").arg(&source).args(["add", "--all"]).status().unwrap().success());
        assert!(Command::new("git").arg("-C").arg(&source).args(["commit", "--quiet", "-m", "init"]).status().unwrap().success());
        let bundle_path = temp.path().join("src.bundle");
        assert!(Command::new("git")
            .arg("-C")
            .arg(&source)
            .args(["bundle", "create", bundle_path.to_str().unwrap(), "--branches"])
            .status()
            .unwrap()
            .success());
        let bundle_bytes = std::fs::read(&bundle_path).unwrap();

        let call_bytes = |method: Method, uri: &str, body: Body, as_id: Option<&str>| {
            let router = harness.router.clone();
            let as_id = as_id.map(str::to_string);
            let uri = uri.to_string();
            async move {
                let mut builder = HttpRequest::builder().method(method).uri(uri);
                if let Some(id) = as_id {
                    builder = builder.header("X-Tandem-As", id);
                }
                let response = router.oneshot(builder.body(body).unwrap()).await.unwrap();
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
                (status, bytes)
            }
        };

        // Readonly and workspace identities are refused.
        for as_id in ["readonly", "workspace:agent-a"] {
            let (status, _) = call_bytes(
                Method::POST,
                "/api/repos/bundle-app/import-bundle",
                Body::from(bundle_bytes.clone()),
                Some(as_id),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }

        // Corrupt bundle returns 400 and cleans up catalog entry.
        let (status, _) = call_bytes(
            Method::POST,
            "/api/repos/bundle-app/import-bundle",
            Body::from(&b"corrupt"[..]),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            !harness.forge.read_catalog().unwrap().0.repos.contains_key("bundle-app")
        );

        // Admin import succeeds, duplicate returns 409.
        let (status, body) = call_bytes(
            Method::POST,
            "/api/repos/bundle-app/import-bundle?branch=main",
            Body::from(bundle_bytes.clone()),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{}", String::from_utf8_lossy(&body));
        let (status, _) = call_bytes(
            Method::POST,
            "/api/repos/bundle-app/import-bundle",
            Body::from(bundle_bytes),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        // Readonly export works.
        let (status, exported) = call_bytes(
            Method::GET,
            "/repos/bundle-app/api/export/git-bundle?rev=main&branch=exported",
            Body::empty(),
            Some("readonly"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(exported.starts_with(b"# v2 git bundle"));

        // Background compaction compacts dirty repo once, then idles cleanly.
        assert_eq!(harness.forge.compact_due_repos().await, 1);
        assert_eq!(harness.forge.compact_due_repos().await, 0);

        // Soft delete keeps bucket objects; purge deletes every prefix object.
        let (status, _) = call_simple(
            &harness.router,
            Method::POST,
            "/api/repos",
            Some(serde_json::json!({"name": "soft-repo"})),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert!(
            !harness.forge.bucket.list_prefix("repos/soft-repo/").unwrap().is_empty()
        );
        let (status, _) =
            call_bytes(Method::DELETE, "/api/repos/soft-repo", Body::empty(), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(
            !harness.forge.bucket.list_prefix("repos/soft-repo/").unwrap().is_empty()
        );

        assert!(
            !harness.forge.bucket.list_prefix("repos/bundle-app/").unwrap().is_empty()
        );
        let (status, _) = call_bytes(
            Method::DELETE,
            "/api/repos/bundle-app?purge=true",
            Body::empty(),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(
            harness.forge.bucket.list_prefix("repos/bundle-app/").unwrap().is_empty()
        );
    }

    #[tokio::test]
    async fn sync_due_mirrors_skips_unconfigured_and_disabled_repos_without_loading_engines() {
        let dir = tempfile::tempdir().unwrap();
        let cache_root = dir.path().join("cache");
        let bucket = dir.path().join("bucket");
        let key_out = Command::new("openssl")
            .args([
                "genpkey",
                "-algorithm",
                "RSA",
                "-pkeyopt",
                "rsa_keygen_bits:2048",
            ])
            .output()
            .expect("spawn openssl");
        assert!(key_out.status.success());
        let github_app = Arc::new(
            crate::github_mirror::GitHubAppAuth::from_config(
                crate::github_mirror::GitHubAppConfig {
                    app_id: 1234,
                    private_key_pem: String::from_utf8(key_out.stdout).unwrap(),
                    default_installation_id: None,
                    api_base: "http://127.0.0.1:1".to_string(),
                    web_base: "http://127.0.0.1:1".to_string(),
                },
            )
            .unwrap(),
        );
        let forge = ForgeServer::new(
            cache_root.clone(),
            bucket.to_string_lossy().to_string(),
            AuthMode::None,
        )
        .unwrap()
        .with_github_app(Some(github_app));
        let harness = harness_with_forge(forge, dir, cache_root);

        for name in ["plain-repo", "disabled-repo"] {
            let (status, _) = call_simple(
                &harness.router,
                Method::POST,
                "/api/repos",
                Some(serde_json::json!({"name": name})),
                &[],
            )
            .await;
            assert_eq!(status, StatusCode::CREATED);
        }
        let (status, _) = call_simple(
            &harness.router,
            Method::PUT,
            "/repos/disabled-repo/api/mirror/github",
            Some(serde_json::json!({
                "owner": "acme",
                "repo": "disabled",
                "enabled": false
            })),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // Evict idle engines so neither repository is resident.
        harness.forge.evict_idle();
        assert_eq!(harness.forge.engines.len(), 0);

        // sync_due_mirrors must skip both without loading either engine.
        assert_eq!(harness.forge.sync_due_mirrors().await, 0);
        assert_eq!(harness.forge.engines.len(), 0);
    }
}
