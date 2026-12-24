//! Self-hosted multi-repository Forge control plane.
//!
//! Repositories live under one bucket prefix (`repos/<name>`) and a flat
//! catalog is kept in a single CAS object `_forge/catalog.json`. Local jj
//! repositories are disposable caches under `<cache_root>/repos/<name>`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Query, Request, State};
use axum::http::{header, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use jj_tandem_protocol::forge::{
    validate_github_owner, validate_github_repo, CreateRepoRequest, ForgeRole, ImportGitHubRequest,
    ImportGitHubResponse, ImportLocalGitRequest, ImportLocalGitResponse, ListReposResponse,
    MirrorSyncState, MirrorSyncStatus, RepoSummary, SetGitHubMirrorRequest,
};
use jj_tandem_protocol::names::RepositoryName;
use jj_tandem_protocol::wire;
use jj_tandem_repository::{
    is_mirror_enabled, Directory, HostBusy, HostResources, ImportLocalGitSummary, LostIndex,
    Repository, MIRROR_KEY,
};
use jj_tandem_storage::metrics::{ActorMetrics, HostSample, Metrics, RepositoriesBehind};
use jj_tandem_storage::{AccessFailure, BucketUnavailable, ObjectStore, UntrustedCache};
use serde::de::DeserializeOwned;
use serde::Deserialize;

use crate::auth::{self, AuthMode, PeerContext};
use crate::catalog::{CatalogRepo, CatalogStore, DeleteStart, RepoState, Reservation, Retained};
use crate::rebuild::{self, remove_dir_if_present, Caches};
use crate::writer::WriterRoles;
use crate::Server;

pub const DEFAULT_MAX_RESIDENT_ENGINES: usize = 64;

pub struct ForgeServer {
    cache_root: PathBuf,
    bucket_spec: String,
    bucket: Arc<dyn ObjectStore>,
    pub(crate) catalog: CatalogStore,
    repo_gates: Mutex<HashMap<String, Arc<RepoGate>>>,
    /// Creates that failed and whose record could not be removed yet.
    abandoned: Mutex<Vec<CatalogRepo>>,
    engines: LoadingSlots<Server>,
    auth_mode: AuthMode,
    body_admission: crate::BodyAdmission,
    stream_admission: crate::streaming::Admission,
    faults: Arc<jj_tandem_repository::FaultPoints>,
    resources: HostResources,
    public_url: String,
    max_resident_engines: usize,
    github_app: Arc<crate::github_mirror::GitHubAppSlot>,
    mirror_notify: Arc<tokio::sync::Notify>,
}

impl ForgeServer {
    pub fn new(
        cache_root: PathBuf,
        bucket_spec: impl Into<String>,
        auth_mode: AuthMode,
    ) -> Result<Self> {
        let resources = HostResources::new(Directory::Cache);
        Self::new_with_resources(cache_root, bucket_spec, auth_mode, resources)
    }

    /// The host may use the bucket only while the guard of `resources` is open.
    pub fn new_with_resources(
        cache_root: PathBuf,
        bucket_spec: impl Into<String>,
        auth_mode: AuthMode,
        resources: HostResources,
    ) -> Result<Self> {
        let bucket_spec = bucket_spec.into();
        let bucket = jj_tandem_storage::open(&bucket_spec, &resources.metrics, &resources.guard)
            .with_context(|| format!("open forge bucket {bucket_spec}"))?;
        let public_url = std::env::var("TANDEM_PUBLIC_URL")
            .unwrap_or_default()
            .trim_end_matches('/')
            .to_string();
        let max_resident_engines = DEFAULT_MAX_RESIDENT_ENGINES;
        let github_app = Arc::new(crate::github_mirror::GitHubAppSlot::empty(
            cache_root.join(".tandem-host"),
        ));
        Ok(Self {
            cache_root,
            bucket_spec,
            catalog: CatalogStore::new(Arc::clone(&bucket), resources.guard.clone()),
            bucket,
            repo_gates: Mutex::new(HashMap::new()),
            abandoned: Mutex::default(),
            engines: LoadingSlots::new(max_resident_engines),
            auth_mode,
            body_admission: crate::BodyAdmission::default(),
            stream_admission: crate::streaming::Admission::new(&resources.metrics),
            faults: jj_tandem_repository::FaultPoints::from_environment(),
            resources,
            public_url,
            max_resident_engines,
            github_app,
            mirror_notify: Arc::new(tokio::sync::Notify::new()),
        })
    }

    pub fn with_github_app(
        mut self,
        github_app: Option<Arc<crate::github_mirror::GitHubAppAuth>>,
    ) -> Self {
        self.github_app = match github_app {
            Some(auth) => Arc::new(crate::github_mirror::GitHubAppSlot::from_auth(auth)),
            None => Arc::new(crate::github_mirror::GitHubAppSlot::empty(
                self.cache_root.join(".tandem-host"),
            )),
        };
        self
    }

    pub fn with_github_app_slot(
        mut self,
        github_app: Arc<crate::github_mirror::GitHubAppSlot>,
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

    pub(crate) fn metrics(&self) -> &Metrics {
        &self.resources.metrics
    }

    pub(crate) fn sample(&self, ready: bool) -> HostSample {
        let mut repositories_behind = RepositoriesBehind::default();
        let (mut uncompacted_entries, mut uncompacted_bytes) = (0, 0);
        self.engines.for_each_ready(|_, engine| {
            crate::count_lag(&mut repositories_behind, engine.repository.lag());
            let tail = engine.repository.compaction_tail();
            uncompacted_entries = tail.entries.max(uncompacted_entries);
            uncompacted_bytes = tail.bytes.max(uncompacted_bytes);
        });
        HostSample {
            ready,
            lease_left: None,
            resident_engines: self.engines.len(),
            resident_engines_limit: self.max_resident_engines,
            staged_bytes: self.resources.staging_budget.used(),
            staged_bytes_limit: self.resources.staging_budget.limit(),
            cache_used_bytes: self
                .engines
                .sum_ready(|engine| engine.repository.cache_used_bytes()),
            damaged_caches: self.damaged_caches(),
            disk: crate::disk_space(&self.cache_root),
            repositories_behind,
            uncompacted_entries,
            uncompacted_bytes,
        }
    }

    pub(crate) fn check_bucket_access(&self) -> std::result::Result<(), AccessFailure> {
        jj_tandem_storage::check_access(self.bucket.as_ref())
    }

    /// The open repositories with their names, to look at but not to write: only
    /// a user of the engine keeps it open.
    pub(crate) fn open_repositories(&self) -> Vec<(String, Arc<Repository>)> {
        let mut open = Vec::new();
        self.engines.for_each_ready(|name, engine| {
            open.push((name.to_string(), Arc::clone(&engine.repository)));
        });
        open
    }

    /// Evict resident engines that no active request is using.
    pub fn evict_idle(&self) -> usize {
        self.engines.evict_idle()
    }

    /// Both take the storage name of a repository, see `CatalogRepo::storage`.
    /// So a new repository never meets the caches of an old one with its name.
    fn caches(&self, storage: &str) -> Caches {
        Caches::of(storage, &self.cache_root)
    }

    fn repo_cache_dir(&self, storage: &str) -> PathBuf {
        self.caches(storage).current
    }

    fn damaged_caches(&self) -> usize {
        rebuild::entries(&self.cache_root.join("damaged"))
            .map(|repository| rebuild::entries(&repository.path()).count())
            .sum()
    }

    fn repo_gate(&self, name: &str) -> Arc<RepoGate> {
        let mut gates = self
            .repo_gates
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        Arc::clone(
            gates
                .entry(name.to_string())
                .or_insert_with(|| Arc::new(RepoGate::default())),
        )
    }

    /// Forget the writer claims that ran out, and the gates that nobody needs:
    /// a server can see many names, and each would stay until the server ends.
    pub(crate) fn prune_gates(&self) {
        let mut gates = self
            .repo_gates
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        gates.retain(|_, gate| {
            // Others get a gate, or its table, only from this map. So look first
            // who has them: a user can add a claim until it drops them, and the
            // table is read after that.
            let is_in_use = Arc::strong_count(gate) > 1 || Arc::strong_count(&gate.writers) > 1;
            gate.writers.prune() || is_in_use
        });
    }

    fn load_ready_engine(&self, name: &str) -> Result<Option<EngineLease>> {
        let Some(guard) = self.repo_gate(name).try_enter_user() else {
            return Ok(None);
        };
        let catalog = self.catalog.read()?;
        let Some(record) = catalog.ready(name) else {
            return Ok(None);
        };
        if self.engines.at_capacity() {
            self.engines.evict_idle();
        }
        let engine = self
            .engines
            .load(name.to_string(), || self.open_engine(record, false))?;
        Ok(Some(EngineLease { engine, guard }))
    }

    /// Bring an open repository back in step with the bucket. It is a user like
    /// a request: until it ends, nobody can delete the cache, or open a second
    /// engine that writes to the same files.
    pub(crate) fn catch_up(&self, name: &str) -> Result<()> {
        let Some(_guard) = self.repo_gate(name).try_enter_user() else {
            return Ok(());
        };
        let engine = self.engines.ready(name);
        engine.map_or(Ok(()), |engine| engine.repository.catch_up())
    }

    /// Finish each create and delete that a previous process did not complete.
    pub fn recover_interrupted_catalog_states(&self) -> Result<usize> {
        let mut recovered = 0;
        for record in self.catalog.read()?.repos.values() {
            if record.state == RepoState::Ready || !self.discard(record)? {
                continue;
            }
            recovered += 1;
            tracing::warn!(
                repository = %record.name,
                state = ?record.state,
                "removed an unfinished repository during startup recovery"
            );
        }
        Ok(recovered)
    }

    fn discard(&self, record: &CatalogRepo) -> Result<bool> {
        let _exclusive_guard = self.repo_gate(&record.name).enter_exclusive_blocking();
        self.discard_exclusive(record)
    }

    /// Remove an unfinished repository. The name stays reserved until all else
    /// is gone. The caller has the repository for itself.
    fn discard_exclusive(&self, record: &CatalogRepo) -> Result<bool> {
        let catalog = self.catalog.read()?;
        // A catalog write that failed may still have made this one ready. The
        // stored record is the one that knows the directory.
        let present = catalog.repos.get(&record.name);
        let Some(record) = present.filter(|present| present.is_same_step(record)) else {
            return Ok(false);
        };
        self.engines.remove(&record.name);
        self.repo_gate(&record.name).writers.clear();
        // Data that stays in the bucket can need the cache too: that can have
        // the only copy of an object that v0.5.0 did not publish.
        if catalog.purges(record) {
            self.remove_caches(record.storage())?;
            let prefix = record.bucket_prefix();
            self.bucket
                .delete_all(&self.bucket.list_prefix(&prefix)?)
                .with_context(|| format!("purge bucket objects of {prefix}"))?;
        }
        self.catalog.update(|catalog| catalog.remove(record))
    }

    fn engine(&self, name: &str, repository: Repository) -> Arc<Server> {
        Arc::new(
            Server::from_repository_with_admission(
                repository,
                name,
                self.auth_mode.clone(),
                self.body_admission.clone(),
            )
            .with_stream_admission(self.stream_admission.clone())
            .with_writer_roles(Arc::clone(&self.repo_gate(name).writers))
            .with_github_app_slot(Arc::clone(&self.github_app))
            .with_mirror_notify(Arc::clone(&self.mirror_notify)),
        )
    }

    pub(crate) fn open_engine(
        &self,
        record: &CatalogRepo,
        initialize: bool,
    ) -> Result<Arc<Server>> {
        let settings = crate::user_settings()?;
        let storage = record.storage();
        let cache = self.repo_cache_dir(storage);
        let bucket_spec = repository_bucket_spec(&self.bucket_spec, storage);

        let open = || -> Result<Arc<Server>> {
            let repository = Repository::new_with_faults_and_budget(
                &settings,
                cache.clone(),
                Some(&bucket_spec),
                self.faults.clone(),
                self.resources.clone(),
            )?;
            let server = self.engine(&record.name, repository);
            if initialize {
                server.durably_initialize()?;
            }
            Ok(server)
        };

        let cache_existed = cache.exists();
        let failures = self.resources.metrics.bucket_failures();
        let error = match open() {
            Ok(server) => return Ok(self.opened(storage, server)),
            Err(error) => error,
        };
        // The cache can have the only copy of an object that an old release did
        // not publish. So it is replaced only if it is the cause of the error,
        // and it is never deleted. A failed call to the bucket, also one for
        // another repository, says nothing about the cache.
        // Neither does a lost index, and the repository has counted that one.
        let is_damage = |error: &anyhow::Error| {
            !initialize
                && !error.is::<LostIndex>()
                && self.resources.metrics.bucket_failures() == failures
                && !error.is::<BucketUnavailable>()
                && !error.is::<HostBusy>()
                && proves_damage(error)
        };
        let is_rebuilt = cache_existed && is_damage(&error) || error.is::<UntrustedCache>();
        let result = match is_rebuilt {
            true => self.caches(storage).rebuild(storage, error, open),
            false => Err(error),
        };
        match result {
            Ok(server) => Ok(self.opened(storage, server)),
            Err(error) => {
                // The bucket alone was not sufficient.
                if is_damage(&error) {
                    self.resources.metrics.object_lost();
                }
                Err(error)
            }
        }
    }

    /// With a good cache, the one before it is of no use.
    fn opened(&self, storage: &str, server: Arc<Server>) -> Arc<Server> {
        if let Err(error) = self.caches(storage).delete_replaced() {
            tracing::warn!(
                error = format!("{error:#}"),
                repository = storage,
                "cannot delete an old cache"
            );
        }
        server
    }

    fn import_engine(
        &self,
        record: &CatalogRepo,
        source: &Path,
        branch: Option<&str>,
    ) -> Result<(Arc<Server>, ImportLocalGitSummary)> {
        let settings = crate::user_settings()?;
        let cache = self.repo_cache_dir(record.storage());
        let bucket_spec = repository_bucket_spec(&self.bucket_spec, record.storage());
        let (repository, summary) = Repository::import_local_git_with_faults_and_budget(
            &settings,
            cache,
            Some(&bucket_spec),
            source,
            branch,
            self.faults.clone(),
            self.resources.clone(),
        )?;
        let server = self.engine(&record.name, repository);
        Ok((server, summary))
    }

    fn import_bundle_engine(
        &self,
        record: &CatalogRepo,
        bundle_bytes: &[u8],
        branch: Option<&str>,
    ) -> Result<(Arc<Server>, ImportLocalGitSummary)> {
        let settings = crate::user_settings()?;
        let cache = self.repo_cache_dir(record.storage());
        let bucket_spec = repository_bucket_spec(&self.bucket_spec, record.storage());
        let (repository, summary) = Repository::import_git_bundle_with_faults_and_budget(
            &settings,
            cache,
            Some(&bucket_spec),
            bundle_bytes,
            branch,
            self.faults.clone(),
            self.resources.clone(),
        )?;
        let server = self.engine(&record.name, repository);
        Ok((server, summary))
    }

    pub(crate) fn compaction_due(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.resources.compaction_due)
    }

    /// Compact the open repositories that asked for it. The timer finds the
    /// others with [`Self::compact_due_repos`].
    pub async fn compact_long_tails(self: &Arc<Self>, actor: &ActorMetrics) -> usize {
        let mut names = Vec::new();
        self.engines.for_each_ready(|name, engine| {
            if engine.repository.is_compaction_due() {
                names.push(name.to_string());
            }
        });
        self.compact_repos(names, actor).await
    }

    /// `actor` is the one compaction handle of this host.
    pub async fn compact_due_repos(self: &Arc<Self>, actor: &ActorMetrics) -> usize {
        let repositories = match blocking(Arc::clone(self), |server| server.ready_repositories())
            .await
        {
            Ok(repositories) => repositories,
            Err(error) => {
                tracing::warn!(%error, "could not read forge catalog for background compaction");
                actor.failed();
                return 0;
            }
        };
        let names = repositories.into_iter().map(|record| record.name);
        self.compact_repos(names.collect(), actor).await
    }

    /// An open repository that asked for a turn must be able to ask again.
    fn give_up_turn(&self, name: &str) {
        self.engines.for_each_ready(|open, engine| {
            if open == name {
                if let Err(error) = engine.repository.give_up_turn() {
                    tracing::warn!(repository = %name, %error, "could not end a compaction turn");
                }
            }
        });
    }

    async fn compact_repos(
        self: &Arc<Self>,
        repo_names: Vec<String>,
        actor: &ActorMetrics,
    ) -> usize {
        let queue = actor.queue();
        let mut compacted = 0usize;
        let total = repo_names.len();
        for (index, name) in repo_names.into_iter().enumerate() {
            queue.waiting(total - index - 1);
            let loaded = blocking(Arc::clone(self), {
                let name = name.clone();
                move |server| server.load_ready_engine(&name)
            })
            .await;
            if !matches!(loaded, Ok(Some(_))) {
                self.give_up_turn(&name);
            }
            let lease = match loaded {
                Ok(Some(lease)) => lease,
                Ok(None) => continue,
                Err(error) => {
                    tracing::warn!(repository = %name, %error, "could not open repository for background compaction");
                    actor.failed();
                    continue;
                }
            };
            match lease.engine.compact_if_due(actor).await {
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
        if self.github_app.current().is_none() {
            return 0;
        }
        let repositories = match blocking(Arc::clone(self), |server| server.ready_repositories())
            .await
        {
            Ok(repositories) => repositories,
            Err(error) => {
                tracing::warn!(%error, "could not read forge catalog for background GitHub mirror sync");
                return 0;
            }
        };

        let mut synced = 0usize;
        for record in repositories {
            let name = record.name.clone();
            let mirror_enabled = blocking(Arc::clone(self), move |server| {
                let key = format!("{}{MIRROR_KEY}", record.bucket_prefix());
                let stored = server.bucket.get(&key)?;
                stored.map_or(Ok(false), |bytes| is_mirror_enabled(&bytes))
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
                move |server| server.load_ready_engine(&name)
            })
            .await;
            let lease = match loaded {
                Ok(Some(lease)) => lease,
                Ok(None) => continue,
                Err(error) => {
                    tracing::warn!(repository = %name, %error, "could not open repository for GitHub mirror sync");
                    continue;
                }
            };

            match lease.engine.sync_github_mirror(false, false).await {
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

    fn ready_repositories(&self) -> Result<Vec<CatalogRepo>> {
        let catalog = self.catalog.read()?;
        let ready = |record: &&CatalogRepo| record.state == RepoState::Ready;
        Ok(catalog.repos.values().filter(ready).cloned().collect())
    }

    /// Reserve `name`, `build` its repository, and make it ready. A failure
    /// removes what this attempt made, but never data from an earlier delete.
    fn provision<T>(
        &self,
        name: &RepositoryName,
        description: Option<String>,
        retained: Retained,
        build: impl FnOnce(&CatalogRepo) -> Result<(Arc<Server>, T)>,
    ) -> ForgeResult<(RepoSummary, T)> {
        self.retry_abandoned(name.as_str());
        let id = crate::random_id().map_err(ForgeError::internal)?;
        let new = CatalogRepo::reserve(name.as_str(), description, unix_now(), id.clone());
        let reserved = self
            .catalog
            .update(|catalog| catalog.insert_provisioning(&new, retained));
        let record = match reserved {
            Ok(Reservation::Reserved(record)) => record,
            Ok(refused) => return Err(refuse_name(name, &refused)),
            Err(error) => {
                // The bucket can have the reservation all the same.
                self.abandon(new);
                return Err(ForgeError::internal(error));
            }
        };
        let result = build(&record)
            .map_err(ForgeError::from_error)
            .and_then(|(engine, built)| {
                match self.finalize_provisioning(name.as_str(), &id, engine) {
                    Ok(true) => Ok((repo_summary(&record), built)),
                    Ok(false) => Err(ForgeError::new(
                        axum::http::StatusCode::CONFLICT,
                        format!("repository {name} disappeared from the catalog"),
                    )),
                    Err(error) => Err(ForgeError::internal(error)),
                }
            });
        if result.is_err() {
            self.abandon(record);
        }
        result
    }

    /// Remove what is there of a create that failed. If that fails too, the next
    /// create with this name does it.
    fn abandon(&self, record: CatalogRepo) {
        if let Err(error) = self.discard(&record) {
            tracing::warn!(
                error = format!("{error:#}"),
                repository = %record.name,
                "could not remove a repository that failed to provision"
            );
            self.abandoned().push(record);
        }
    }

    fn retry_abandoned(&self, name: &str) {
        let again: Vec<_> = {
            let mut abandoned = self.abandoned();
            abandoned
                .extract_if(.., |record| record.name == name)
                .collect()
        };
        again.into_iter().for_each(|record| self.abandon(record));
    }

    fn abandoned(&self) -> MutexGuard<'_, Vec<CatalogRepo>> {
        self.abandoned
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn install_engine(&self, name: &str, engine: Arc<Server>) {
        if !self.engines.insert_ready(name.to_string(), engine) {
            tracing::debug!(
                repository = name,
                max_resident_engines = self.max_resident_engines,
                "engine not cached because resident capacity is full"
            );
        }
    }

    fn finalize_provisioning(
        &self,
        name: &str,
        provisioning_id: &str,
        engine: Arc<Server>,
    ) -> Result<bool> {
        let _exclusive_guard = self.repo_gate(name).enter_exclusive_blocking();
        if !self
            .catalog
            .update(|catalog| catalog.mark_ready(name, provisioning_id))?
        {
            return Ok(false);
        }
        self.install_engine(name, engine);
        Ok(true)
    }

    fn remove_cache_dir(&self, storage: &str) -> Result<()> {
        self.caches(storage).delete_current()
    }

    /// Remove all that this host has of a deleted repository.
    fn remove_caches(&self, storage: &str) -> Result<()> {
        self.remove_cache_dir(storage)?;
        remove_dir_if_present(&self.caches(storage).damaged)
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
    Loading {
        waiters: usize,
    },
    Ready(Arc<T>),
    Failed {
        message: String,
        is_bucket_away: bool,
    },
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

    fn sum_ready(&self, value: impl Fn(&T) -> u64) -> u64 {
        let mut sum = 0;
        self.for_each_ready(|_, engine| sum += value(engine));
        sum
    }

    /// Visit the loaded engines in place: a clone of one looks like a user to
    /// `evict_idle`. All requests wait for this, so `visit` must do no I/O.
    fn for_each_ready(&self, mut visit: impl FnMut(&str, &Arc<T>)) {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for (name, slot) in entries.iter() {
            let state = slot.state.lock().unwrap_or_else(|error| error.into_inner());
            if let LoadState::Ready(engine) = &*state {
                visit(name, engine);
            }
        }
    }

    fn ready(&self, name: &str) -> Option<Arc<T>> {
        let mut found = None;
        self.for_each_ready(|open, engine| {
            if open == name {
                found = Some(Arc::clone(engine));
            }
        });
        found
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
                    {
                        *slot
                            .state
                            .lock()
                            .map_err(|error| anyhow::anyhow!("engine load slot lock: {error}"))? =
                            LoadState::Failed {
                                message: error.to_string(),
                                is_bucket_away: error.is::<BucketUnavailable>(),
                            };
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
                    LoadState::Failed {
                        message,
                        is_bucket_away,
                    } => {
                        let error = anyhow::anyhow!(message.clone());
                        return Err(match is_bucket_away {
                            true => error.context(BucketUnavailable),
                            false => error,
                        });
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
            // Who loads an engine has the slot before it has the engine.
            .filter(|(_, slot)| Arc::strong_count(slot) == 1)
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

/// Whether an error of a local cache comes from its contents. An error of the
/// operating system, such as too many open files, a full disk or a missing
/// permission, can be gone at the next attempt; only a file that is not there,
/// or is no file, is damage. Many layers give such an error on as text, so this
/// looks for the number that the standard library adds to it.
fn proves_damage(error: &anyhow::Error) -> bool {
    const NOT_FOUND: &str = "2)";
    const NOT_A_DIRECTORY: &str = "20)";
    const IS_A_DIRECTORY: &str = "21)";
    let text = format!("{error:#}");
    let mut codes = text.split("(os error ").skip(1);
    codes.all(|rest| {
        [NOT_FOUND, NOT_A_DIRECTORY, IS_A_DIRECTORY]
            .iter()
            .any(|code| rest.starts_with(code))
    })
}

fn repository_bucket_spec(root: &str, storage: &str) -> String {
    let suffix = format!("repos/{storage}");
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
        .route("/healthz", get(crate::ops::health))
        .route("/", get(homepage))
        .route("/architecture", get(architecture))
        .route("/docs", get(docs_index))
        .route("/docs/", get(docs_index))
        .route("/docs/{slug}", get(docs_page))
        .route("/site.css", get(site_css))
        .route("/install.sh", get(install_sh))
        .route("/fonts/{name}", get(site_font))
        .route("/api/whoami", get(whoami))
        .route("/api/openapi.json", get(openapi_json))
        .route(
            "/api/github/app",
            get(get_github_app).delete(delete_github_app),
        )
        .route("/api/github/setup", get(github_setup))
        .route("/api/github/callback", get(github_callback))
        .route("/api/github/installed", get(github_installed))
        .route("/api/repos", get(list_repos).post(create_repo))
        .route("/api/repos/{name}", delete(delete_repo))
        .route("/api/repos/{name}/import-local", post(import_local_repo))
        .route("/api/repos/{name}/import-bundle", post(import_bundle_repo))
        .route("/api/repos/{name}/import-github", post(import_github_repo))
        .route_layer(axum::middleware::from_fn(crate::ops::tag_route))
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

    fn from_error(error: anyhow::Error) -> Self {
        if let Some(status) = crate::http::publish_refusal(&error) {
            return Self::new(status, format!("{error:#}"));
        }
        if error
            .downcast_ref::<crate::github_mirror::ManifestConflictError>()
            .is_some()
        {
            return Self::new(axum::http::StatusCode::CONFLICT, format!("{error:#}"));
        }
        if error
            .downcast_ref::<crate::github_mirror::MirrorPushError>()
            .is_some()
        {
            return Self::new(axum::http::StatusCode::BAD_GATEWAY, format!("{error:#}"));
        }
        if error
            .downcast_ref::<jj_tandem_repository::NotFound>()
            .is_some()
        {
            return Self::new(axum::http::StatusCode::NOT_FOUND, format!("{error:#}"));
        }
        Self::internal(error)
    }

    fn internal(error: impl Into<anyhow::Error>) -> Self {
        let error = error.into();
        tracing::error!(error = format!("{error:#}"), "forge request failed");
        Self::new(crate::http::failure_status(&error), error.to_string())
    }
}

impl IntoResponse for ForgeError {
    fn into_response(self) -> Response {
        crate::http::error_response(self.status, self.message)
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
    (
        auth::peer_addr(request.extensions()),
        request.headers().clone(),
    )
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

/// Admin of `repo`, or of every repository for `None`.
pub(crate) fn is_admin(context: &PeerContext, repo: Option<&str>) -> bool {
    // The highest role reported by whoami may only apply to some repositories.
    context.grants.iter().any(|grant| {
        grant.role == ForgeRole::Admin
            && match repo {
                Some(name) => grant.matches_repo(name),
                None => grant.repos.iter().any(|pattern| pattern == "*"),
            }
    })
}

fn require_admin(context: &PeerContext, repo: Option<&str>) -> ForgeResult<()> {
    if is_admin(context, repo) {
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

// ─── Site assets ─────────────────────────────────────────────────────────────

fn resolve_display_url(server: &ForgeServer, headers: &axum::http::HeaderMap) -> String {
    if !server.public_url.is_empty() {
        server.public_url.clone()
    } else if first_header_value(headers, "x-forwarded-host").is_some()
        || first_header_value(headers, "host").is_some()
    {
        derive_request_origin(server, headers)
    } else {
        crate::site::DEFAULT_DISPLAY_URL.to_string()
    }
}

async fn homepage(State(server): State<Arc<ForgeServer>>, request: Request) -> Response {
    let display_url = resolve_display_url(&server, request.headers());
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        crate::site::render_homepage(&display_url),
    )
        .into_response()
}

async fn architecture(State(server): State<Arc<ForgeServer>>, request: Request) -> Response {
    render_doc_route(&server, request.headers(), "/architecture")
}

async fn docs_index(State(server): State<Arc<ForgeServer>>, request: Request) -> Response {
    render_doc_route(&server, request.headers(), "/docs")
}

async fn docs_page(
    State(server): State<Arc<ForgeServer>>,
    axum::extract::Path(slug): axum::extract::Path<String>,
    request: Request,
) -> Response {
    let route = format!("/docs/{slug}");
    render_doc_route(&server, request.headers(), &route)
}

fn render_doc_route(
    server: &ForgeServer,
    headers: &axum::http::HeaderMap,
    route: &str,
) -> Response {
    let Some(page) = crate::site::find_doc_page(route) else {
        return (axum::http::StatusCode::NOT_FOUND, "not found").into_response();
    };
    let display_url = resolve_display_url(server, headers);
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        crate::site::render_doc_page(page, &display_url),
    )
        .into_response()
}

async fn site_css() -> Response {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        crate::site::SITE_CSS,
    )
        .into_response()
}

async fn install_sh() -> Response {
    (
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        crate::site::INSTALL_SH,
    )
        .into_response()
}

async fn site_font(axum::extract::Path(name): axum::extract::Path<String>) -> Response {
    let bytes: &'static [u8] = match name.as_str() {
        "ibm-plex-mono-400.woff2" => crate::site::FONT_IBM_PLEX_MONO_400,
        "ibm-plex-mono-500.woff2" => crate::site::FONT_IBM_PLEX_MONO_500,
        "ibm-plex-mono-600.woff2" => crate::site::FONT_IBM_PLEX_MONO_600,
        _ => return (axum::http::StatusCode::NOT_FOUND, "not found").into_response(),
    };
    (
        [
            (header::CONTENT_TYPE, "font/woff2"),
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        bytes,
    )
        .into_response()
}

fn escape_html(value: &str) -> String {
    crate::site::escape_html(value)
}

fn first_header_value<'a>(headers: &'a axum::http::HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .and_then(|raw| raw.split(',').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn derive_request_origin(server: &ForgeServer, headers: &axum::http::HeaderMap) -> String {
    if !server.public_url.is_empty() {
        return server.public_url.clone();
    }
    let host = first_header_value(headers, "x-forwarded-host")
        .or_else(|| first_header_value(headers, "host"))
        .unwrap_or("127.0.0.1");
    let host_without_port = host
        .rsplit_once(':')
        .and_then(|(h, p)| p.bytes().all(|b| b.is_ascii_digit()).then_some(h))
        .unwrap_or(host);
    let proto = first_header_value(headers, "x-forwarded-proto")
        .filter(|value| matches!(*value, "http" | "https"))
        .unwrap_or_else(|| {
            if host_without_port.ends_with(".ts.net") {
                "https"
            } else {
                "http"
            }
        });
    format!("{proto}://{host}")
}

// ─── GitHub App manifest setup handlers ──────────────────────────────────────

#[derive(Deserialize, Default)]
struct GitHubSetupQuery {
    #[serde(default)]
    org: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Deserialize, Default)]
struct GitHubCallbackQuery {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    state: Option<String>,
}

#[derive(Deserialize, Default)]
struct GitHubInstalledQuery {
    #[serde(default)]
    installation_id: Option<u64>,
    #[serde(default)]
    setup_action: Option<String>,
}

async fn get_github_app(
    State(server): State<Arc<ForgeServer>>,
    request: Request,
) -> ForgeResult<Response> {
    let (connect_info, headers) = auth_inputs(&request);
    let _context = authenticate(&server, connect_info, &headers, None).await?;
    let origin = derive_request_origin(&server, &headers);
    let status = server
        .github_app
        .status(Some(format!("{origin}/api/github/setup")));
    Ok(Json(status).into_response())
}

async fn delete_github_app(
    State(server): State<Arc<ForgeServer>>,
    request: Request,
) -> ForgeResult<Response> {
    let (connect_info, headers) = auth_inputs(&request);
    let context = authenticate(&server, connect_info, &headers, None).await?;
    require_admin(&context, None)?;
    let removed = server
        .github_app
        .disconnect()
        .map_err(ForgeError::from_error)?;
    if removed {
        Ok(axum::http::StatusCode::NO_CONTENT.into_response())
    } else {
        Err(ForgeError::new(
            axum::http::StatusCode::NOT_FOUND,
            "GitHub App is not configured",
        ))
    }
}

async fn github_setup(
    State(server): State<Arc<ForgeServer>>,
    Query(query): Query<GitHubSetupQuery>,
    request: Request,
) -> ForgeResult<Response> {
    let (connect_info, headers) = auth_inputs(&request);
    let context = authenticate(&server, connect_info, &headers, None).await?;
    require_admin(&context, None)?;
    let origin = derive_request_origin(&server, &headers);
    let (action_url, manifest) = server
        .github_app
        .begin_manifest(&origin, query.org.as_deref(), query.name.as_deref())
        .map_err(ForgeError::from_error)?;
    let manifest_json = serde_json::to_string(&manifest).map_err(ForgeError::internal)?;
    let escaped_action = escape_html(&action_url);
    let escaped_manifest = escape_html(&manifest_json);
    let html = format!(
        "<!doctype html>\n\
<html lang=\"en\">\n\
<head>\n\
  <meta charset=\"utf-8\">\n\
  <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
  <title>Connect GitHub App — Tandem</title>\n\
  <link rel=\"stylesheet\" href=\"/site.css\">\n\
</head>\n\
<body>\n\
  <main class=\"card\">\n\
    <h1>Connect GitHub App</h1>\n\
    <p>Redirecting to GitHub to create your private Tandem App&hellip;</p>\n\
    <form id=\"manifest-form\" method=\"post\" action=\"{escaped_action}\">\n\
      <input type=\"hidden\" name=\"manifest\" value=\"{escaped_manifest}\">\n\
      <button type=\"submit\">Create GitHub App</button>\n\
    </form>\n\
  </main>\n\
  <script>document.getElementById(\"manifest-form\").submit();</script>\n\
</body>\n\
</html>\n"
    );
    Ok((
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        html,
    )
        .into_response())
}

async fn github_callback(
    State(server): State<Arc<ForgeServer>>,
    Query(query): Query<GitHubCallbackQuery>,
    request: Request,
) -> ForgeResult<Response> {
    let (connect_info, headers) = auth_inputs(&request);
    let context = authenticate(&server, connect_info, &headers, None).await?;
    require_admin(&context, None)?;
    let code = query
        .code
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ForgeError::bad_request("missing required query parameter 'code'"))?;
    let state = query
        .state
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ForgeError::bad_request("missing required query parameter 'state'"))?;
    let status = server
        .github_app
        .complete_manifest_callback(code, state)
        .await
        .map_err(ForgeError::from_error)?;
    server.mirror_notify.notify_one();
    if let Some(install_url) = status.install_url {
        let mut response = axum::http::StatusCode::SEE_OTHER.into_response();
        let location =
            axum::http::HeaderValue::from_str(&install_url).map_err(ForgeError::internal)?;
        response.headers_mut().insert(header::LOCATION, location);
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-store"),
        );
        return Ok(response);
    }
    let app_name = escape_html(
        status
            .name
            .as_deref()
            .or(status.slug.as_deref())
            .unwrap_or("GitHub App"),
    );
    let app_id = status.app_id.unwrap_or(0);
    let html = format!(
        "<!doctype html>\n\
<html lang=\"en\">\n\
<head>\n\
  <meta charset=\"utf-8\">\n\
  <title>GitHub App Connected — Tandem</title>\n\
  <link rel=\"stylesheet\" href=\"/site.css\">\n\
</head>\n\
<body>\n\
  <main class=\"card\">\n\
    <h1>GitHub App Connected</h1>\n\
    <p>Connected <strong>{app_name}</strong> (App ID <code>{app_id}</code>).</p>\n\
    <p>Install the App on the GitHub repositories you want Tandem to import or mirror.</p>\n\
  </main>\n\
</body>\n\
</html>\n"
    );
    Ok((
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        html,
    )
        .into_response())
}

async fn github_installed(
    State(server): State<Arc<ForgeServer>>,
    Query(query): Query<GitHubInstalledQuery>,
    request: Request,
) -> ForgeResult<Response> {
    let (connect_info, headers) = auth_inputs(&request);
    let context = authenticate(&server, connect_info, &headers, None).await?;
    require_admin(&context, None)?;
    let installation_id = query.installation_id.ok_or_else(|| {
        ForgeError::bad_request("missing required query parameter 'installation_id'")
    })?;
    let status = server
        .github_app
        .record_installation(installation_id)
        .await
        .map_err(ForgeError::from_error)?;
    server.mirror_notify.notify_one();
    let origin = derive_request_origin(&server, &headers);
    let escaped_origin = escape_html(&origin);
    let app_name = escape_html(
        status
            .name
            .as_deref()
            .or(status.slug.as_deref())
            .unwrap_or("GitHub App"),
    );
    let app_id = status.app_id.unwrap_or(0);
    let action_note = query
        .setup_action
        .as_deref()
        .filter(|value| !value.is_empty())
        .map(|action| {
            format!(
                "<p>Setup action: <code>{}</code></p>\n",
                escape_html(action)
            )
        })
        .unwrap_or_default();
    let import_cmd = escape_html(&format!(
        "td repo import --server {origin} github:<owner>/<repo> --mirror"
    ));
    let mirror_cmd = escape_html(&format!(
        "td repo mirror set --server {origin} --name <name> <owner>/<repo>"
    ));
    let html = format!(
        "<!doctype html>\n\
<html lang=\"en\">\n\
<head>\n\
  <meta charset=\"utf-8\">\n\
  <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
  <title>GitHub App Installed — Tandem</title>\n\
  <link rel=\"stylesheet\" href=\"/site.css\">\n\
</head>\n\
<body>\n\
  <main class=\"card\">\n\
    <h1>GitHub App Installed</h1>\n\
    <p><strong>{app_name}</strong> is ready on <code>{escaped_origin}</code>.</p>\n\
    <p>App ID: <code>{app_id}</code> &middot; Installation ID: <code>{installation_id}</code></p>\n\
    {action_note}\
    <h2>Next steps</h2>\n\
    <pre><code>{import_cmd}\n{mirror_cmd}</code></pre>\n\
  </main>\n\
</body>\n\
</html>\n"
    );
    Ok((
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        html,
    )
        .into_response())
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
    let ready = blocking(Arc::clone(&server), |server| server.ready_repositories())
        .await
        .map_err(ForgeError::internal)?;
    let repos = ready
        .iter()
        .filter(|record| {
            context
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
    let body = request_body(request).await?;
    let request: CreateRepoRequest = parse_json(&body)?;
    require_admin(&context, Some(&request.name))?;
    let name = RepositoryName::parse(&request.name)
        .map_err(|error| ForgeError::bad_request(error.to_string()))?;
    let (repo, ()) = provision(
        server,
        &name,
        request.description,
        Retained::Reopen,
        |server, record| Ok((server.open_engine(record, true)?, ())),
    )
    .await?;
    Ok((axum::http::StatusCode::CREATED, Json(repo)).into_response())
}

/// Not in the handler, because a client that goes away must not leave a
/// half-made repository.
async fn provision<T: Send + 'static>(
    server: Arc<ForgeServer>,
    name: &RepositoryName,
    description: Option<String>,
    retained: Retained,
    build: impl FnOnce(&ForgeServer, &CatalogRepo) -> Result<(Arc<Server>, T)> + Send + 'static,
) -> ForgeResult<(RepoSummary, T)> {
    let name = name.clone();
    blocking(server, move |server| {
        Ok(server.provision(&name, description, retained, |record| build(server, record)))
    })
    .await
    .map_err(ForgeError::internal)?
}

fn refuse_name(name: &RepositoryName, refused: &Reservation) -> ForgeError {
    let reason = match refused {
        Reservation::Retained => "has retained bucket data; import under a different name",
        _ => "already exists",
    };
    ForgeError::new(
        axum::http::StatusCode::CONFLICT,
        format!("repository {name} {reason}"),
    )
}

/// Refuse early, before an import does its expensive work.
async fn require_free_name(server: &Arc<ForgeServer>, name: &RepositoryName) -> ForgeResult<()> {
    let key = name.as_str().to_string();
    let exists = blocking(Arc::clone(server), move |server| {
        server.retry_abandoned(&key);
        Ok(server.catalog.read()?.repos.contains_key(&key))
    })
    .await
    .map_err(ForgeError::internal)?;
    if exists {
        return Err(refuse_name(name, &Reservation::AlreadyExists));
    }
    Ok(())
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

#[derive(Default)]
struct RepoGate {
    state: Mutex<RepoGateState>,
    changed: Condvar,
    /// Here and not in the engine: a claim must outlive an idle engine.
    writers: Arc<WriterRoles>,
}

#[derive(Default)]
struct RepoGateState {
    active_users: usize,
    exclusive: bool,
}

struct RepoUserGuard {
    gate: Arc<RepoGate>,
}

impl Drop for RepoUserGuard {
    fn drop(&mut self) {
        let mut state = self
            .gate
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.active_users -= 1;
        if state.active_users == 0 {
            self.gate.changed.notify_all();
        }
    }
}

struct RepoExclusiveGuard {
    gate: Arc<RepoGate>,
}

impl Drop for RepoExclusiveGuard {
    fn drop(&mut self) {
        let mut state = self
            .gate
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.exclusive = false;
        self.gate.changed.notify_all();
    }
}

struct EngineLease {
    engine: Arc<Server>,
    guard: Arc<RepoUserGuard>,
}

impl RepoGate {
    fn try_enter_user(self: &Arc<Self>) -> Option<Arc<RepoUserGuard>> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.exclusive {
            return None;
        }
        state.active_users += 1;
        Some(Arc::new(RepoUserGuard {
            gate: Arc::clone(self),
        }))
    }

    fn try_enter_exclusive(self: &Arc<Self>) -> Option<RepoExclusiveGuard> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.exclusive {
            return None;
        }
        state.exclusive = true;
        Some(RepoExclusiveGuard {
            gate: Arc::clone(self),
        })
    }

    fn wait_for_active_users_zero(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        while state.active_users > 0 {
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(|error| error.into_inner());
        }
    }

    fn enter_exclusive_blocking(self: &Arc<Self>) -> RepoExclusiveGuard {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        while state.exclusive || state.active_users > 0 {
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(|error| error.into_inner());
        }
        state.exclusive = true;
        RepoExclusiveGuard {
            gate: Arc::clone(self),
        }
    }
}

enum DeleteOutcome {
    Deleted,
    NotFound,
    Provisioning,
}

async fn delete_repo(
    State(server): State<Arc<ForgeServer>>,
    AxumPath(name): AxumPath<String>,
    Query(query): Query<DeleteRepoQuery>,
    request: Request,
) -> ForgeResult<Response> {
    let (connect_info, headers) = auth_inputs(&request);
    let context = authenticate(&server, connect_info, &headers, None).await?;
    require_admin(&context, Some(&name))?;
    let name =
        RepositoryName::parse(&name).map_err(|error| ForgeError::bad_request(error.to_string()))?;
    let gate = server.repo_gate(name.as_str());
    let Some(exclusive_guard) = gate.try_enter_exclusive() else {
        return Err(ForgeError::new(
            axum::http::StatusCode::CONFLICT,
            format!("repository {name} is already being deleted or finalized"),
        ));
    };
    let cleanup_name = name.as_str().to_string();
    let purge = query.purge;
    // Acquired synchronously before spawning blocking work so duplicate DELETEs
    // fail fast with zero bucket I/O and can never queue behind an active
    // deletion to purge a later replacement. Drain every in-flight engine
    // lease before removing the engine, cache directory, or bucket objects.
    let outcome = blocking(Arc::clone(&server), move |server| {
        let _exclusive_guard = exclusive_guard;
        let delete_id = crate::random_id()?;
        let start = server
            .catalog
            .update(|catalog| catalog.start_deleting(&cleanup_name, purge, &delete_id))?;
        let record = match start {
            DeleteStart::Started(record) => record,
            DeleteStart::NotFound => return Ok(DeleteOutcome::NotFound),
            DeleteStart::Provisioning => return Ok(DeleteOutcome::Provisioning),
        };
        gate.wait_for_active_users_zero();
        server.discard_exclusive(&record)?;
        Ok(DeleteOutcome::Deleted)
    })
    .await
    .map_err(ForgeError::internal)?;
    match outcome {
        DeleteOutcome::Deleted => Ok(axum::http::StatusCode::NO_CONTENT.into_response()),
        DeleteOutcome::NotFound => Err(ForgeError::new(
            axum::http::StatusCode::NOT_FOUND,
            format!("repository {name} was not found"),
        )),
        DeleteOutcome::Provisioning => Err(ForgeError::new(
            axum::http::StatusCode::CONFLICT,
            format!("repository {name} is still being provisioned"),
        )),
    }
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
    require_admin(&context, None)?;
    let name =
        RepositoryName::parse(&name).map_err(|error| ForgeError::bad_request(error.to_string()))?;
    let body = request_body(request).await?;
    let request: ImportLocalGitRequest = parse_json(&body)?;

    require_free_name(&server, &name).await?;

    let source = PathBuf::from(&request.path);
    if !is_local_git_repository(&source) {
        return Err(ForgeError::bad_request(format!(
            "source path {} is not a local Git repository",
            request.path
        )));
    }

    let (repo, summary) = provision(
        server,
        &name,
        None,
        Retained::Refuse,
        move |server, record| server.import_engine(record, &source, request.branch.as_deref()),
    )
    .await?;
    let response = ImportLocalGitResponse {
        repo,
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
    require_admin(&context, Some(&name))?;
    let name =
        RepositoryName::parse(&name).map_err(|error| ForgeError::bad_request(error.to_string()))?;
    let bundle_bytes = request_body(request).await?;
    if bundle_bytes.is_empty() {
        return Err(ForgeError::bad_request("Git bundle payload is empty"));
    }

    require_free_name(&server, &name).await?;

    let (repo, summary) = provision(
        server,
        &name,
        None,
        Retained::Refuse,
        move |server, record| {
            server.import_bundle_engine(record, &bundle_bytes, query.branch.as_deref())
        },
    )
    .await?;
    let response = ImportLocalGitResponse {
        repo,
        imported_bookmarks: summary.imported_bookmarks,
        head_commit_id: summary.head_commit_id,
    };
    Ok((axum::http::StatusCode::CREATED, Json(response)).into_response())
}

fn select_import_mirror_bookmarks(
    explicit: Option<Vec<String>>,
    branch: Option<&str>,
    imported_bookmarks: &[String],
) -> Vec<String> {
    if let Some(list) = explicit.filter(|list| !list.is_empty()) {
        return list;
    }
    if let Some(branch) = branch {
        return vec![branch.to_string()];
    }
    if imported_bookmarks.iter().any(|b| b == "main") {
        return vec!["main".to_string()];
    }
    if imported_bookmarks.iter().any(|b| b == "master") {
        return vec!["master".to_string()];
    }
    if let Some(first) = imported_bookmarks.first() {
        return vec![first.clone()];
    }
    vec!["main".to_string()]
}

struct TempCloneDir(PathBuf);

impl TempCloneDir {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(format!(
            "tandem-github-import-{}-{}",
            std::process::id(),
            crate::random_id()?
        ));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        builder
            .create(&path)
            .with_context(|| format!("create temporary clone directory {}", path.display()))?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempCloneDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn import_github_repo(
    State(server): State<Arc<ForgeServer>>,
    AxumPath(name): AxumPath<String>,
    request: Request,
) -> ForgeResult<Response> {
    let (connect_info, headers) = auth_inputs(&request);
    let context = authenticate(&server, connect_info, &headers, None).await?;
    require_admin(&context, None)?;
    let name =
        RepositoryName::parse(&name).map_err(|error| ForgeError::bad_request(error.to_string()))?;
    let body = request_body(request).await?;
    let req: ImportGitHubRequest = parse_json(&body)?;
    validate_github_owner(&req.owner).map_err(ForgeError::bad_request)?;
    validate_github_repo(&req.repo).map_err(ForgeError::bad_request)?;

    require_free_name(&server, &name).await?;

    let Some(github_app) = server.github_app.current() else {
        return Err(ForgeError::bad_request(
            "GitHub App is not configured; run `td github setup` or set TANDEM_GITHUB_APP_ID",
        ));
    };

    let installation_id = github_app
        .resolve_installation_id(&req.owner, &req.repo, req.installation_id)
        .await
        .map_err(ForgeError::from_error)?;
    let token = github_app
        .installation_token(&req.owner, &req.repo, installation_id)
        .await
        .map_err(ForgeError::from_error)?;

    let temp_dir = TempCloneDir::new().map_err(ForgeError::internal)?;
    let bare_dir = temp_dir.path().join("source.git");
    let app_for_clone = Arc::clone(&github_app);
    let owner_for_clone = req.owner.clone();
    let repo_for_clone = req.repo.clone();
    let bare_dir_for_clone = bare_dir.clone();
    let guard = server.resources.guard.clone();
    tokio::task::spawn_blocking(move || {
        let remote = crate::github_mirror::GitRemote {
            owner: &owner_for_clone,
            repo: &repo_for_clone,
            token: &token,
            guard: &guard,
        };
        app_for_clone.clone_bare_sync(&remote, &bare_dir_for_clone)
    })
    .await
    .map_err(|error| ForgeError::internal(anyhow::anyhow!("git clone task failed: {error}")))?
    .map_err(ForgeError::from_error)?;

    let (repo, (summary, mirror)) = provision(
        Arc::clone(&server),
        &name,
        None,
        Retained::Refuse,
        move |server, record| {
            let (engine, summary) =
                server.import_engine(record, &bare_dir, req.branch.as_deref())?;
            drop(temp_dir);
            if !req.mirror {
                return Ok((engine, (summary, None)));
            }
            let bookmarks = select_import_mirror_bookmarks(
                req.bookmarks,
                req.branch.as_deref(),
                &summary.imported_bookmarks,
            );
            let config = engine
                .set_github_mirror_sync(SetGitHubMirrorRequest {
                    owner: req.owner,
                    repo: req.repo,
                    installation_id: Some(installation_id),
                    bookmarks: Some(bookmarks),
                    force: req.force,
                    enabled: Some(true),
                })?
                .config
                .context("mirror configuration missing after save")?;
            let repository = &engine.repository;
            let now = crate::github_mirror::now_unix_secs();
            let status = MirrorSyncStatus {
                state: MirrorSyncState::Synced,
                last_attempt_at: Some(now),
                last_success_at: Some(now),
                last_error: None,
                pushed_refs: repository.resolve_mirror_bookmarks_sync(&config.bookmarks)?,
            };
            repository.record_github_mirror_status_sync(&config, &status)?;
            Ok((engine, (summary, Some(config))))
        },
    )
    .await?;
    server.mirror_notify.notify_one();

    let response = ImportGitHubResponse {
        repo,
        imported_bookmarks: summary.imported_bookmarks,
        head_commit_id: summary.head_commit_id,
        mirror,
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
        move |server| Ok(server.catalog.read()?.ready(&name).is_some())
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
        move |server| server.load_ready_engine(&name)
    })
    .await;
    let lease = match loaded {
        Ok(Some(lease)) => lease,
        Ok(None) => {
            return Err(ForgeError::new(
                axum::http::StatusCode::NOT_FOUND,
                format!("repository {name} was not found"),
            ));
        }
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
    // Keep the user lease wrapped so `http.rs` holds it inside its detached
    // task even if an extractor consumes `Request` or the client cancels.
    request.extensions_mut().insert(crate::http::RepoLeaseGuard(
        Arc::clone(&lease.guard) as Arc<dyn std::any::Any + Send + Sync>
    ));
    use tower::ServiceExt as _;
    let response = crate::http::router(Arc::clone(&lease.engine))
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
    use std::time::Duration;

    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{HeaderMap, Method, Request as HttpRequest, StatusCode};
    use jj_tandem_protocol::forge::{
        CheckRun, CheckStatus, ForgeGrant, ForgeRole, ListChecksResponse, SnapshotResponse,
        WhoAmIResponse,
    };
    use jj_tandem_protocol::hex::to_hex;
    use jj_tandem_repository::protos::simple_op_store::{Operation, View};
    use jj_tandem_repository::protos::simple_store::{tree_value, Commit, Tree};
    use jj_tandem_repository::{Directory, HostResources};
    use jj_tandem_storage::guard::Guard;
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

    async fn call(router: &Router, request: HttpRequest<Body>) -> (StatusCode, HeaderMap, Bytes) {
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
        assert!(html.contains("data-copy="));
        assert!(html.contains("Quickstart"));
        assert!(html.contains("arch-diagram"));

        // An embedder can use this router without the monitoring endpoints.
        let (status, _, body) = call(
            &harness.router,
            build_request(Method::GET, "/healthz", None, &[], None),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(&body[..], b"ok\n");

        let dir_no_public = tempfile::tempdir().unwrap();
        let cache_no_public = dir_no_public.path().join("cache");
        let bucket_no_public = dir_no_public.path().join("bucket");
        let forge_no_public = ForgeServer::new(
            cache_no_public.clone(),
            bucket_no_public.to_string_lossy().to_string(),
            AuthMode::None,
        )
        .unwrap()
        .with_public_url("");
        let harness_no_public = harness_with_forge(forge_no_public, dir_no_public, cache_no_public);

        let (status, _, body) = call(
            &harness_no_public.router,
            build_request(
                Method::GET,
                "/",
                None,
                &[("host", "forge.mink-bonito.ts.net")],
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let host_html = String::from_utf8(body.to_vec()).unwrap();
        assert!(host_html.contains("https://forge.mink-bonito.ts.net"));
        assert!(!host_html.contains("@@TANDEM_PUBLIC_URL@@"));

        let (status, _, body) = call(
            &harness_no_public.router,
            build_request(Method::GET, "/", None, &[], None),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let fallback_html = String::from_utf8(body.to_vec()).unwrap();
        assert!(fallback_html.contains("https://forge.tailnet.ts.net"));
        assert!(!fallback_html.contains("@@TANDEM_PUBLIC_URL@@"));

        let (status, _, body) = call(
            &harness.router,
            build_request(Method::GET, "/architecture", None, &[], None),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let arch_html = String::from_utf8(body.to_vec()).unwrap();
        assert!(arch_html.contains("Architecture"));
        assert!(arch_html.contains("arch-diagram"));
        assert!(!arch_html.contains("owner credential"));
        assert!(!arch_html.contains("signing secret"));

        for (route, needle) in [
            ("/docs", "Tandem documentation"),
            ("/docs/", "Tandem documentation"),
            ("/docs/self-hosting", "ssh exe.dev new"),
            ("/docs/ci", "Sparse checkouts"),
            ("/docs/operations", "Deployment and recovery"),
            ("/docs/agent-images", "Prepare an agent container"),
            ("/docs/sdk", "@tandem/sdk"),
        ] {
            let (status, headers, body) = call(
                &harness.router,
                build_request(Method::GET, route, None, &[], None),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "route {route}");
            assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
            let doc_html = String::from_utf8(body.to_vec()).unwrap();
            assert!(doc_html.contains(needle), "route {route} missing {needle}");
            assert!(doc_html.contains("class=\"sidebar\""), "route {route}");
        }

        let (status, _, _) = call(
            &harness.router,
            build_request(Method::GET, "/docs/nonexistent", None, &[], None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, headers, body) = call(
            &harness.router,
            build_request(
                Method::GET,
                "/fonts/ibm-plex-mono-400.woff2",
                None,
                &[],
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "font/woff2");
        assert!(!body.is_empty());

        let (status, headers, body) = call(
            &harness.router,
            build_request(Method::GET, "/site.css", None, &[], None),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "text/css; charset=utf-8");
        assert!(!body.is_empty());

        let (status, headers, body) = call(
            &harness.router,
            build_request(Method::GET, "/install.sh", None, &[], None),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "text/plain; charset=utf-8");
        assert!(String::from_utf8(body.to_vec())
            .unwrap()
            .starts_with("#!/bin/sh"));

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
    async fn a_warm_request_does_not_read_the_bucket() {
        let resources = HostResources {
            guard: Guard::closed(),
            ..HostResources::new(Directory::Cache)
        };
        resources.guard.set(Some(Duration::MAX));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&calls);
        resources.guard.pause_before_calls(move |operation, key| {
            seen.lock().unwrap().push(format!("{operation} {key}"));
        });
        let dir = tempfile::tempdir().unwrap();
        let (cache, bucket) = (dir.path().join("cache"), dir.path().join("bucket"));
        std::fs::create_dir(&bucket).unwrap();
        let start = || {
            let bucket = bucket.to_str().unwrap();
            let resources = resources.clone();
            ForgeServer::new_with_resources(cache.clone(), bucket, AuthMode::None, resources)
                .map(|forge| router(Arc::new(forge)))
                .unwrap()
        };
        let body = Some(serde_json::json!({"name": "app"}));
        let created = call_simple(&start(), Method::POST, "/api/repos", body, &[]).await;
        assert_eq!(created.0, StatusCode::CREATED);

        let router = start();
        for expected in ["cold", "warm"] {
            calls.lock().unwrap().clear();
            for path in ["/repos/app/api/heads", "/repos/app/api/info", "/api/repos"] {
                let (status, _) = call_simple(&router, Method::GET, path, None, &[]).await;
                assert_eq!(status, StatusCode::OK, "{path}");
            }
            let calls = calls.lock().unwrap();
            assert_eq!(
                calls.is_empty(),
                expected == "warm",
                "{expected}: {calls:?}"
            );
        }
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
        let caches = std::fs::read_dir(harness.cache_root.join("repos")).unwrap();
        assert_eq!(caches.count(), 1);

        let (status, _) = call_simple(
            router,
            Method::GET,
            "/repos/no-such-repo/api/heads",
            None,
            &[],
        )
        .await;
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

    fn reserve_repo(server: &ForgeServer, name: &str) -> CatalogRepo {
        let id = crate::random_id().unwrap();
        let record = CatalogRepo::reserve(name, None, unix_now(), id);
        let reserved = server
            .catalog
            .update(|catalog| catalog.insert_provisioning(&record, Retained::Reopen))
            .unwrap();
        assert_eq!(reserved, Reservation::Reserved(record.clone()));
        record
    }

    fn record(server: &ForgeServer, name: &str) -> Option<CatalogRepo> {
        server.catalog.read().unwrap().repos.get(name).cloned()
    }

    /// The directory of a repository, in the bucket and in the local cache.
    fn storage(server: &ForgeServer, name: &str) -> String {
        record(server, name).unwrap().storage().to_string()
    }

    async fn create(router: &Router, name: &str) {
        let body = serde_json::json!({"name": name});
        let (status, body) = call_simple(router, Method::POST, "/api/repos", Some(body), &[]).await;
        assert_eq!(status, StatusCode::CREATED, "{body:?}");
    }

    #[tokio::test]
    async fn delete_refuses_provisioning_repository() {
        let harness = harness();
        let record = reserve_repo(&harness.forge, "pending");
        let (status, _) = call_simple(
            &harness.router,
            Method::DELETE,
            "/api/repos/pending?purge=true",
            None,
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(self::record(&harness.forge, "pending"), Some(record));
    }

    /// The bucket applies a reservation, but its answer is lost.
    #[test]
    fn a_name_is_free_again_after_a_lost_reservation_reply() {
        let dir = tempfile::tempdir().unwrap();
        let bucket = dir.path().join("bucket");
        let cache = dir.path().join("cache");
        let mut server = ForgeServer::new(cache, bucket.to_string_lossy(), AuthMode::None).unwrap();
        let (_catalog_dir, catalog, bucket) = crate::catalog::tests::a_slow_catalog();
        server.catalog = catalog;
        let name = RepositoryName::parse("app").unwrap();
        let fail = || {
            let retained = Retained::Reopen;
            let failed = server.provision::<()>(&name, None, retained, |_| anyhow::bail!("broken"));
            assert!(failed.is_err());
        };

        // Data of an earlier repository stays in its directory.
        server.catalog.read().unwrap();
        let old = CatalogRepo::reserve("app", None, 1, "1".into());
        let delete_old = |catalog: &mut crate::catalog::Catalog| {
            catalog.insert_provisioning(&old, Retained::Reopen);
            catalog.mark_ready("app", "1");
            catalog.start_deleting("app", false, "2");
            let deleting = catalog.repos["app"].clone();
            assert!(catalog.remove(&deleting));
        };
        server.catalog.update(delete_old).unwrap();

        bucket.lose_replies(1);
        fail();
        assert_eq!(record(&server, "app"), None, "nobody builds this one");

        // The bucket also fails when the server cleans up.
        bucket.lose_replies(2);
        fail();
        assert_eq!(server.abandoned().len(), 1);
        assert!(record(&server, "app").is_some());
        fail();
        assert_eq!(record(&server, "app"), None);
        assert!(server.abandoned().is_empty());
        let retained = server.catalog.read().unwrap().retained.clone();
        assert_eq!(retained["app"], old.storage());
    }

    #[test]
    fn a_failed_import_does_not_touch_its_replacement() {
        let harness = harness();
        let server = &harness.forge;
        let old = reserve_repo(server, "pending");
        assert!(server.discard(&old).unwrap());
        let replacement = reserve_repo(server, "pending");
        let cache = server.repo_cache_dir(replacement.storage());
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("marker"), b"new cache").unwrap();
        let key = format!("{}marker", replacement.bucket_prefix());
        server.bucket.put_immutable(&key, b"new data").unwrap();

        assert!(!server.discard(&old).unwrap());
        assert_eq!(std::fs::read(cache.join("marker")).unwrap(), b"new cache");
        assert_eq!(server.bucket.get(&key).unwrap().unwrap(), b"new data");
        assert_eq!(record(server, "pending"), Some(replacement));
    }

    #[test]
    fn one_of_several_concurrent_reservations_wins() {
        let harness = harness();
        let server = &harness.forge;
        let barrier = std::sync::Barrier::new(8);
        let reserve = || {
            let id = crate::random_id().unwrap();
            let record = CatalogRepo::reserve("raced", None, unix_now(), id);
            barrier.wait();
            let answer = server
                .catalog
                .update(|catalog| catalog.insert_provisioning(&record, Retained::Reopen));
            matches!(answer.unwrap(), Reservation::Reserved(_))
        };
        let winners = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..8).map(|_| scope.spawn(reserve)).collect();
            let won = threads.into_iter().map(|thread| thread.join().unwrap());
            won.filter(|won| *won).count()
        });
        assert_eq!(winners, 1);
    }

    /// The old directory can still get writes and deletes that are on their way
    /// when the purge is complete.
    #[tokio::test]
    async fn a_repository_that_comes_back_after_a_purge_shares_nothing_with_the_old_one() {
        let harness = harness();
        let server = &harness.forge;
        create(&harness.router, "app").await;
        let old = record(server, "app").unwrap();
        let late: Vec<String> = server.bucket.list_prefix(&old.bucket_prefix()).unwrap();
        assert!(!late.is_empty());
        let (status, _) = call_simple(
            &harness.router,
            Method::DELETE,
            "/api/repos/app?purge=true",
            None,
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        create(&harness.router, "app").await;
        let new = record(server, "app").unwrap();
        let list = || server.bucket.list_prefix(&new.bucket_prefix()).unwrap();
        let before = list();

        for key in &late {
            server.bucket.delete(key).unwrap();
        }
        assert!(!before.is_empty());
        assert_eq!(list(), before);
        for key in &late {
            server.bucket.put_immutable(key, b"late").unwrap();
        }
        assert_eq!(list(), before);
        // Also a cache that another host kept is not the cache of the new one.
        assert_ne!(old.storage(), new.storage());
    }

    #[tokio::test]
    async fn a_deleted_repository_that_kept_its_data_comes_back_with_it() {
        let harness = harness();
        let server = &harness.forge;
        create(&harness.router, "app").await;
        let old = record(server, "app").unwrap();
        let delete = "/api/repos/app";
        for _ in 0..2 {
            let (status, _) = call_simple(&harness.router, Method::DELETE, delete, None, &[]).await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            // A failed attempt must not take the old data away.
            assert!(server.discard(&reopen(server, "app")).unwrap());
            create(&harness.router, "app").await;
            assert_eq!(storage(server, "app"), old.storage());
        }
        assert!(server.catalog.read().unwrap().retained.is_empty());
    }

    fn reopen(server: &ForgeServer, name: &str) -> CatalogRepo {
        let new = CatalogRepo::reserve(name, None, 0, crate::random_id().unwrap());
        let edit = |catalog: &mut crate::catalog::Catalog| {
            catalog.insert_provisioning(&new, Retained::Reopen)
        };
        match server.catalog.update(edit).unwrap() {
            Reservation::Reserved(record) => record,
            refused => panic!("{refused:?}"),
        }
    }

    #[tokio::test]
    async fn delete_keeps_repository_reserved_until_cleanup_finishes() {
        let harness = harness();
        let server = &harness.forge;
        let (status, _) = call_simple(
            &harness.router,
            Method::POST,
            "/api/repos",
            Some(serde_json::json!({"name": "ephemeral"})),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);

        let exclusive = server.repo_gate("ephemeral").try_enter_exclusive().unwrap();
        let first = start_deleting(server, "ephemeral", true);
        assert!(first.delete_purge);

        let (status, body) =
            call_simple(&harness.router, Method::GET, "/api/repos", None, &[]).await;
        assert_eq!(status, StatusCode::OK);
        let list: ListReposResponse = serde_json::from_slice(&body).unwrap();
        assert!(list.repos.is_empty());

        let (status, _) = call_simple(
            &harness.router,
            Method::POST,
            "/api/repos",
            Some(serde_json::json!({"name": "ephemeral"})),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        let (status, _) = call_simple(
            &harness.router,
            Method::DELETE,
            "/api/repos/ephemeral",
            None,
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        // Simulate the active delete handler dropping after a transient error;
        // a retry can take over the Deleting reservation and finish cleanup.
        drop(exclusive);
        let (status, _) = call_simple(
            &harness.router,
            Method::DELETE,
            "/api/repos/ephemeral",
            None,
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(!server.discard(&first).unwrap());

        let (status, _) = call_simple(
            &harness.router,
            Method::POST,
            "/api/repos",
            Some(serde_json::json!({"name": "ephemeral"})),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
    }

    fn start_deleting(server: &ForgeServer, name: &str, purge: bool) -> CatalogRepo {
        let id = crate::random_id().unwrap();
        let edit = |catalog: &mut crate::catalog::Catalog| catalog.start_deleting(name, purge, &id);
        match server.catalog.update(edit).unwrap() {
            DeleteStart::Started(record) => record,
            refused => panic!("{refused:?}"),
        }
    }

    #[tokio::test]
    async fn startup_recovery_finishes_each_unfinished_step() {
        let harness = harness();
        let server = &harness.forge;
        for name in ["purged", "kept", "ready"] {
            create(&harness.router, name).await;
        }
        let unfinished = [
            (reserve_repo(server, "new"), false),
            (start_deleting(server, "purged", true), false),
            (start_deleting(server, "kept", false), true),
        ];
        for (record, _) in &unfinished {
            let cache = server.repo_cache_dir(record.storage());
            std::fs::create_dir_all(&cache).unwrap();
            let key = format!("{}marker", record.bucket_prefix());
            server.bucket.put_immutable(&key, b"bucket").unwrap();
        }

        assert_eq!(server.recover_interrupted_catalog_states().unwrap(), 3);
        let catalog = server.catalog.read().unwrap();
        assert_eq!(catalog.repos.keys().collect::<Vec<_>>(), ["ready"]);
        for (record, has_data) in &unfinished {
            let has_cache = server.repo_cache_dir(record.storage()).exists();
            assert_eq!(has_cache, *has_data, "{}", record.name);
            let keys = server.bucket.list_prefix(&record.bucket_prefix()).unwrap();
            assert_eq!(!keys.is_empty(), *has_data, "{}", record.name);
        }
        assert_eq!(server.recover_interrupted_catalog_states().unwrap(), 0);
    }

    #[tokio::test]
    async fn delete_cancellation_keeps_reservation_and_completes_atomically() {
        let harness = harness();
        let server = &harness.forge;
        let (status, _) = call_simple(
            &harness.router,
            Method::POST,
            "/api/repos",
            Some(serde_json::json!({"name": "cancel-me"})),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);

        let storage = storage(server, "cancel-me");
        let gate = server.repo_gate("cancel-me");
        let user_guard = gate.try_enter_user().unwrap();
        let request = Request::builder()
            .method(Method::DELETE)
            .uri("/api/repos/cancel-me?purge=true")
            .body(axum::body::Body::empty())
            .unwrap();
        let mut fut = Box::pin(tower::ServiceExt::oneshot(harness.router.clone(), request));
        // Poll until the blocking task has acquired exclusive deletion and
        // reserved the catalog entry, then drop the HTTP future.
        let waker = futures::task::noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        let started_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            assert!(fut.as_mut().poll(&mut cx).is_pending());
            if record(server, "cancel-me").is_some_and(|record| record.state == RepoState::Deleting)
            {
                break;
            }
            assert!(
                std::time::Instant::now() < started_deadline,
                "delete task did not enter Deleting state"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        drop(fut);
        drop(user_guard);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            // The task frees the gate after its last write to the catalog.
            if record(server, "cancel-me").is_none() && !gate.state.lock().unwrap().exclusive {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "detached delete task did not finish after HTTP cancellation"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(gate.state.lock().unwrap().active_users, 0);
        assert!(!server.repo_cache_dir(&storage).exists());
    }

    #[tokio::test]
    async fn load_ready_engine_waits_for_delete_and_does_not_recreate_cache() {
        let harness = harness();
        let server = Arc::clone(&harness.forge);
        let (status, _) = call_simple(
            &harness.router,
            Method::POST,
            "/api/repos",
            Some(serde_json::json!({"name": "race"})),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);

        let exclusive = server.repo_gate("race").try_enter_exclusive().unwrap();
        let storage = start_deleting(&server, "race", true).storage().to_string();
        server.engines.remove("race");
        server.remove_cache_dir(&storage).unwrap();
        assert!(server.load_ready_engine("race").unwrap().is_none());
        drop(exclusive);
        assert!(!server.repo_cache_dir(&storage).exists());
    }

    #[tokio::test]
    async fn finalize_provisioning_rejects_stale_reservation_without_overwriting_engine() {
        let harness = harness();
        let server = Arc::clone(&harness.forge);
        let (status, _) = call_simple(
            &harness.router,
            Method::POST,
            "/api/repos",
            Some(serde_json::json!({"name": "reused"})),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let original = server.load_ready_engine("reused").unwrap().unwrap();
        let original_engine = Arc::clone(&original.engine);
        drop(original);
        let stale_dir = tempfile::tempdir().unwrap();
        let stale_engine =
            Arc::new(Server::new(stale_dir.path().to_path_buf(), None, AuthMode::None).unwrap());
        let stale_id = crate::random_id().unwrap();
        assert!(!server
            .finalize_provisioning("reused", &stale_id, stale_engine)
            .unwrap());
        let current = server.load_ready_engine("reused").unwrap().unwrap();
        assert!(Arc::ptr_eq(&original_engine, &current.engine));
    }

    #[tokio::test]
    async fn delete_drains_in_flight_engine_user_before_purging() {
        let harness = harness();
        let server = Arc::clone(&harness.forge);
        let (status, _) = call_simple(
            &harness.router,
            Method::POST,
            "/api/repos",
            Some(serde_json::json!({"name": "drain"})),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);

        let old = record(&server, "drain").unwrap();
        let lease = server.load_ready_engine("drain").unwrap().unwrap();
        let router = harness.router.clone();
        let delete_task = tokio::spawn(async move {
            call_simple(
                &router,
                Method::DELETE,
                "/api/repos/drain?purge=true",
                None,
                &[],
            )
            .await
        });

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if record(&server, "drain").is_some_and(|record| record.state == RepoState::Deleting) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "delete task did not mark drain as Deleting"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(server.load_ready_engine("drain").unwrap().is_none());
        assert!(server.repo_cache_dir(old.storage()).exists());
        server
            .bucket
            .put_immutable(&format!("{}late-write", old.bucket_prefix()), b"in-flight")
            .unwrap();
        drop(lease);

        let (status, _) = delete_task.await.unwrap();
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(!server.repo_cache_dir(old.storage()).exists());
        assert!(server
            .bucket
            .list_prefix(&old.bucket_prefix())
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn duplicate_delete_rejects_immediately_and_cannot_delete_replacement() {
        let harness = harness();
        let server = Arc::clone(&harness.forge);
        let (status, _) = call_simple(
            &harness.router,
            Method::POST,
            "/api/repos",
            Some(serde_json::json!({"name": "dup"})),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);

        let lease = server.load_ready_engine("dup").unwrap().unwrap();
        let router = harness.router.clone();
        let first_delete = tokio::spawn(async move {
            call_simple(
                &router,
                Method::DELETE,
                "/api/repos/dup?purge=true",
                None,
                &[],
            )
            .await
        });

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if record(&server, "dup").is_some_and(|record| record.state == RepoState::Deleting) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "first delete did not mark dup as Deleting"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        let (dup_status, _) = call_simple(
            &harness.router,
            Method::DELETE,
            "/api/repos/dup?purge=true",
            None,
            &[],
        )
        .await;
        assert_eq!(dup_status, StatusCode::CONFLICT);

        drop(lease);
        let (first_status, _) = first_delete.await.unwrap();
        assert_eq!(first_status, StatusCode::NO_CONTENT);

        let (recreate_status, _) = call_simple(
            &harness.router,
            Method::POST,
            "/api/repos",
            Some(serde_json::json!({"name": "dup"})),
            &[],
        )
        .await;
        assert_eq!(recreate_status, StatusCode::CREATED);
        assert_eq!(record(&server, "dup").unwrap().state, RepoState::Ready);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn only_a_gate_that_is_in_use_stays() {
        let harness = harness();
        let forge = &harness.forge;
        let names = || {
            forge.prune_gates();
            let gates = forge.repo_gates.lock().unwrap();
            let mut names: Vec<_> = gates.keys().cloned().collect();
            names.sort();
            names
        };
        create(&harness.router, "open").await;
        let _ = forge.repo_gate("unknown");
        let user = forge.repo_gate("user").try_enter_user();
        let claim = |ttl| {
            let gate = forge.repo_gate("claimed");
            gate.writers.claim("agent", "daemon", ttl).unwrap();
        };
        claim(std::time::Duration::from_secs(60));
        assert_eq!(names(), ["claimed", "open", "user"]);
        drop(user);
        claim(std::time::Duration::ZERO);
        assert_eq!(names(), ["open"]);
        forge.evict_idle();
        assert_eq!(names(), [""; 0]);
    }

    /// A request has the table of its engine when the sweep starts. It claims
    /// and ends while the sweep looks at the gate, and the engine goes too.
    #[test]
    fn the_sweep_keeps_a_claim_that_arrives_while_it_looks() {
        let harness = harness();
        let forge = &harness.forge;
        let minute = std::time::Duration::from_secs(60);
        let writers = Arc::clone(&forge.repo_gate("project").writers);
        let request = Arc::clone(&writers);
        writers.after_prune(move || {
            request.claim("agent", "first", minute).unwrap();
        });
        drop(writers);
        forge.prune_gates();
        let claim = |holder| {
            let gate = forge.repo_gate("project");
            gate.writers.claim("agent", holder, minute)
        };
        assert_eq!(claim("second").unwrap_err().holder, "first");
        // Nobody but the claim holds the gate now.
        forge.prune_gates();
        assert_eq!(claim("second").unwrap_err().holder, "first");
    }

    #[tokio::test]
    async fn delete_retains_reservation_when_cache_removal_fails() {
        use std::os::unix::fs::PermissionsExt as _;
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let harness = harness();
        let server = &harness.forge;
        let (status, _) = call_simple(
            &harness.router,
            Method::POST,
            "/api/repos",
            Some(serde_json::json!({"name": "stuck"})),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);

        let storage = storage(server, "stuck");
        let repos_dir = server.cache_root.join("repos");
        let orig_mode = std::fs::metadata(&repos_dir).unwrap().permissions().mode();
        std::fs::set_permissions(&repos_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

        let (status, _) = call_simple(
            &harness.router,
            Method::DELETE,
            "/api/repos/stuck?purge=true",
            None,
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(record(server, "stuck").unwrap().state, RepoState::Deleting);
        let (status, _) = call_simple(
            &harness.router,
            Method::POST,
            "/api/repos",
            Some(serde_json::json!({"name": "stuck"})),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        std::fs::set_permissions(&repos_dir, std::fs::Permissions::from_mode(orig_mode)).unwrap();
        let (status, _) = call_simple(
            &harness.router,
            Method::DELETE,
            "/api/repos/stuck?purge=true",
            None,
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(record(server, "stuck").is_none());
        assert!(!server.repo_cache_dir(&storage).exists());
    }

    /// The write that makes a repository ready can fail for the client but
    /// still arrive.
    #[tokio::test]
    async fn a_failed_import_does_not_touch_a_ready_repository() {
        let harness = harness();
        let server = &harness.forge;
        let reserved = reserve_repo(server, "app");
        let id = reserved.provisioning_id.clone().unwrap();
        let key = format!("{}marker", reserved.bucket_prefix());
        server.bucket.put_immutable(&key, b"ready").unwrap();
        for _ in 0..2 {
            let edit = |catalog: &mut crate::catalog::Catalog| catalog.mark_ready("app", &id);
            assert!(server.catalog.update(edit).unwrap());
        }
        assert!(!server.discard(&reserved).unwrap());
        assert_eq!(server.bucket.get(&key).unwrap().unwrap(), b"ready");
        assert_eq!(record(server, "app").unwrap().state, RepoState::Ready);
    }

    #[tokio::test]
    async fn shared_imports_and_mirror_mutations_require_forge_admin() {
        let addr: SocketAddr = "100.64.0.5:4000".parse().unwrap();
        for scope in ["team-*", "*"] {
            let peer = tailscale_peer(
                None,
                "operator",
                vec![grant(ForgeRole::Admin, &[scope], None)],
            );
            let harness = harness_with_auth(AuthMode::Tailscale {
                resolver: Arc::new(MapResolver {
                    peers: HashMap::from([(addr.ip(), peer)]),
                }),
                cap_key: DEFAULT_CAP_KEY.to_string(),
            });
            let router = &harness.router;
            let (status, _) = call_with_peer(
                router,
                Method::POST,
                "/api/repos",
                Some(serde_json::json!({"name": "team-app"})),
                addr,
            )
            .await;
            assert_eq!(status, StatusCode::CREATED);
            let github = serde_json::json!({"owner": "acme", "repo": "demo"});
            // Authorized imports see the existing name, and sync sees the missing App.
            for (method, path, body, authorized) in [
                (
                    Method::POST,
                    "/api/repos/team-app/import-local",
                    Some(serde_json::json!({"path": "/unused"})),
                    StatusCode::CONFLICT,
                ),
                (
                    Method::POST,
                    "/api/repos/team-app/import-github",
                    Some(github.clone()),
                    StatusCode::CONFLICT,
                ),
                (
                    Method::PUT,
                    "/repos/team-app/api/mirror/github",
                    Some(github),
                    StatusCode::OK,
                ),
                (
                    Method::POST,
                    "/repos/team-app/api/mirror/github/sync",
                    None,
                    StatusCode::BAD_REQUEST,
                ),
                (
                    Method::DELETE,
                    "/repos/team-app/api/mirror/github",
                    None,
                    StatusCode::NO_CONTENT,
                ),
            ] {
                let (status, _) = call_with_peer(router, method, path, body, addr).await;
                let expected = if scope == "*" {
                    authorized
                } else {
                    StatusCode::FORBIDDEN
                };
                assert_eq!(status, expected, "{scope} {path}");
            }
            let (status, _) = call_with_peer(
                router,
                Method::POST,
                "/repos/team-app/api/compact",
                Some(serde_json::json!({"gc": false})),
                addr,
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let (status, _) = call_with_peer(
                router,
                Method::DELETE,
                "/api/repos/team-app?purge=true",
                None,
                addr,
            )
            .await;
            assert_eq!(status, StatusCode::NO_CONTENT);
            let (source, _, _) = create_source_git(harness._dir.path());
            run_git(&source, &["bundle", "create", "app.bundle", "--all"]);
            let bundle = std::fs::read(source.join("app.bundle")).unwrap();
            let request = build_request(
                Method::POST,
                "/api/repos/team-app/import-bundle",
                Some(Body::from(bundle)),
                &[],
                Some(addr),
            );
            let (status, _, _) = call(router, request).await;
            assert_eq!(status, StatusCode::CREATED, "{scope}");
        }
    }

    #[tokio::test]
    async fn scoped_admin_cannot_manage_other_repositories_or_the_forge() {
        let addr: SocketAddr = "100.64.0.5:4000".parse().unwrap();
        let scoped = tailscale_peer(
            None,
            "operator",
            vec![
                grant(ForgeRole::Admin, &["team-*"], None),
                grant(ForgeRole::ReadOnly, &["shared"], None),
            ],
        );
        let harness = harness_with_auth(AuthMode::Tailscale {
            resolver: Arc::new(MapResolver {
                peers: HashMap::from([(addr.ip(), scoped)]),
            }),
            cap_key: DEFAULT_CAP_KEY.to_string(),
        });
        let router = &harness.router;
        for (name, expected) in [
            ("team-one", StatusCode::CREATED),
            ("shared", StatusCode::FORBIDDEN),
            ("other", StatusCode::FORBIDDEN),
        ] {
            let (status, _) = call_with_peer(
                router,
                Method::POST,
                "/api/repos",
                Some(serde_json::json!({"name": name})),
                addr,
            )
            .await;
            assert_eq!(status, expected, "{name}");
        }
        let (status, _) =
            call_with_peer(router, Method::DELETE, "/api/repos/shared", None, addr).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) =
            call_with_peer(router, Method::GET, "/api/github/setup", None, addr).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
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

        let scoped_admin: SocketAddr = "100.64.0.5:4000".parse().unwrap();
        peers.insert(
            scoped_admin.ip(),
            tailscale_peer(
                None,
                "operator",
                vec![grant(ForgeRole::Admin, &["project"], None)],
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
            call_with_peer(router, Method::GET, "/api/repos", None, scoped_admin).await;
        assert_eq!(status, StatusCode::OK);
        let listed: ListReposResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(listed.repos.len(), 1);
        assert_eq!(listed.repos[0].name, "project");

        let (status, body) = call_with_peer(router, Method::GET, "/api/whoami", None, admin).await;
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

        for (peer, name, expected) in [
            (readonly, "project", StatusCode::OK),
            (scoped, "project", StatusCode::FORBIDDEN),
            (scoped, "other", StatusCode::OK),
        ] {
            let path = format!("/repos/{name}/api/ops:stream");
            let body = jj_tandem_protocol::history_stream::HistoryRequest::default().encode();
            let request =
                build_request(Method::POST, &path, Some(Body::from(body)), &[], Some(peer));
            let (status, _, _) = call(router, request).await;
            assert_eq!(status, expected, "{path}");
        }

        let (status, body) = call_with_peer(router, Method::GET, "/api/repos", None, scoped).await;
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
        let (status, _) =
            call_with_peer(router, Method::GET, "/repos/other/api/heads", None, scoped).await;
        assert_eq!(status, StatusCode::OK);
    }

    /// All who wait for a cold open get the cause that the first one gets.
    #[test]
    fn who_waits_for_an_engine_learns_that_the_bucket_is_away() {
        for is_away in [true, false] {
            let slots: LoadingSlots<usize> = LoadingSlots::new(1);
            let waits = || {
                let entries = slots.entries.lock().unwrap();
                let state = entries["project"].state.lock().unwrap();
                matches!(*state, LoadState::Loading { waiters: 1 })
            };
            let fails = || {
                while !waits() {
                    std::thread::yield_now();
                }
                let error = anyhow::anyhow!("no route");
                Err(match is_away {
                    true => error.context(BucketUnavailable),
                    false => error,
                })
            };
            let (started, starts) = std::sync::mpsc::channel();
            std::thread::scope(|scope| {
                let first = scope.spawn(|| {
                    slots.load("project".into(), || {
                        started.send(()).unwrap();
                        fails()
                    })
                });
                starts.recv().unwrap();
                let second = slots.load("project".into(), || unreachable!());
                for error in [first.join().unwrap(), second].map(Result::unwrap_err) {
                    assert_eq!(error.is::<BucketUnavailable>(), is_away, "{error:#}");
                }
            });
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_purge_without_the_bucket_can_be_repeated() {
        use std::os::unix::fs::PermissionsExt as _;
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let harness = harness();
        create(&harness.router, "project").await;
        let bucket = harness._dir.path().join("bucket/repos");
        let data = bucket.join(storage(&harness.forge, "project"));
        let set_mode = |mode| {
            std::fs::set_permissions(&data, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let purge = || {
            let uri = "/api/repos/project?purge=true";
            call_simple(&harness.router, Method::DELETE, uri, None, &[])
        };
        set_mode(0o000);
        assert_eq!(purge().await.0, StatusCode::SERVICE_UNAVAILABLE);
        set_mode(0o755);
        assert_eq!(purge().await.0, StatusCode::NO_CONTENT);
        assert!(record(&harness.forge, "project").is_none());
    }

    #[test]
    fn loading_slots_evict_idle_and_enforce_capacity() {
        let slots: LoadingSlots<usize> = LoadingSlots::new(2);
        let first = slots.load("first".into(), || Ok(Arc::new(1))).unwrap();
        let second = slots.load("second".into(), || Ok(Arc::new(2))).unwrap();
        assert_eq!(slots.len(), 2);
        assert_eq!(slots.evict_idle(), 0, "held engines are not idle");
        assert_eq!(slots.sum_ready(|value| *value as u64 * 10), 30);
        assert_eq!(slots.ready("second").as_deref(), Some(&2));
        assert_eq!(slots.ready("third"), None);

        let error = slots.load("third".into(), || Ok(Arc::new(3))).unwrap_err();
        assert!(LoadingSlots::<usize>::is_capacity_error(&error));

        drop(first);
        // A request that is about to take the engine out of its slot.
        let slot = Arc::clone(&slots.entries.lock().unwrap()["first"]);
        assert_eq!(slots.evict_idle(), 0);
        drop(slot);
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
        let (status, body) =
            call_simple(&harness.router, Method::GET, "/api/openapi.json", None, &[]).await;
        assert_eq!(status, StatusCode::OK);
        let doc: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(doc["openapi"], "3.1.0");
        assert!(doc["info"]["title"].is_string());
        assert!(doc["info"]["version"].is_string());
        for path in [
            "/healthz",
            "/readyz",
            "/metrics",
            "/api/whoami",
            "/api/github/app",
            "/api/github/setup",
            "/api/github/callback",
            "/api/github/installed",
            "/api/repos",
            "/api/repos/{name}",
            "/api/repos/{name}/import-local",
            "/api/repos/{name}/import-github",
            "/api/openapi.json",
            "/api/land",
            "/api/checks",
            "/api/workspaces/{id}/snapshot",
            "/api/objects:stream",
            "/api/ops:stream",
            "/api/search",
        ] {
            assert!(
                doc["paths"].get(path).is_some(),
                "OpenAPI document is missing path {path}"
            );
        }
        for schema in [
            "GitHubAppSource",
            "GitHubAppStatusResponse",
            "ImportGitHubRequest",
            "ImportGitHubResponse",
        ] {
            assert!(
                doc["components"]["schemas"].get(schema).is_some(),
                "OpenAPI document is missing schema {schema}"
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

        let (status, body) = call_with_peer(router, Method::GET, "/api/whoami", None, ci).await;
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

    /// `{"holder": holder}` asks to be the writer of the workspace `w`.
    async fn claim(router: &Router, holder: &str) -> StatusCode {
        let body = serde_json::json!({"holder": holder, "ttlSeconds": 30});
        let path = "/repos/app/api/workspaces/w/writer";
        call_simple(router, Method::POST, path, Some(body), &[])
            .await
            .0
    }

    #[tokio::test]
    async fn a_writer_claim_lives_as_long_as_its_repository() {
        let harness = harness();
        let router = &harness.router;
        create(router, "app").await;
        assert_eq!(claim(router, "a").await, StatusCode::OK);
        // This closes the idle engine.
        create(router, "other").await;
        assert_eq!(claim(router, "b").await, StatusCode::CONFLICT);
        assert_eq!(claim(router, "a").await, StatusCode::OK);
        let (status, _) = call_simple(router, Method::DELETE, "/api/repos/app", None, &[]).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        create(router, "app").await;
        assert_eq!(claim(router, "b").await, StatusCode::OK);
    }

    /// Two reads could give the target of one version with the status of another.
    #[test]
    fn a_mirror_answer_comes_from_one_read() {
        let resources = HostResources {
            guard: Guard::closed(),
            ..HostResources::new(Directory::Cache)
        };
        resources.guard.set(Some(Duration::MAX));
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("bucket")).unwrap();
        let repository = Repository::new_with_faults_and_budget(
            &crate::user_settings().unwrap(),
            dir.path().join("cache"),
            dir.path().join("bucket").to_str(),
            Arc::default(),
            resources.clone(),
        );
        let server = Server::from_repository(repository.unwrap(), AuthMode::None);
        let (called, calls) = std::sync::mpsc::channel();
        resources.guard.pause_before_calls(move |_, key| {
            let _ = called.send(key.to_string());
        });
        server.get_github_mirror_sync().unwrap();
        assert_eq!(
            calls.try_iter().collect::<Vec<_>>(),
            [jj_tandem_repository::MIRROR_KEY]
        );
    }

    /// A repair that waits for the bucket works on the files of the cache. A new
    /// engine on the same files would get an old version from it.
    #[tokio::test]
    async fn a_repair_keeps_its_repository_open() {
        let resources = HostResources {
            guard: Guard::closed(),
            ..HostResources::new(Directory::Cache)
        };
        resources.guard.set(Some(Duration::MAX));
        let dir = tempfile::tempdir().unwrap();
        let bucket = dir.path().join("bucket");
        std::fs::create_dir(&bucket).unwrap();
        let forge = ForgeServer::new_with_resources(
            dir.path().join("cache"),
            bucket.to_string_lossy(),
            AuthMode::None,
            resources.clone(),
        );
        let forge = Arc::new(forge.unwrap());
        let router = router(forge.clone());
        create(&router, "app").await;
        let post = |path: &'static str, body: serde_json::Value| {
            call_simple(&router, Method::POST, path, Some(body), &[])
        };
        let change = serde_json::json!({"path": "a", "action": "upsert", "contentBase64": "YQ=="});
        let save = serde_json::json!({"changes": [change]});
        let saved = post("/repos/app/api/workspaces/w/snapshot", save).await;
        assert_eq!(saved.0, StatusCode::OK);
        let window = jj_tandem_repository::CrashWindow::AfterIndexWrite;
        forge.faults.fail_at(Some(window));
        let land = serde_json::json!({"source": "workspace:w", "targetBookmark": "main"});
        assert_ne!(post("/repos/app/api/land", land).await.0, StatusCode::OK);

        let (entered, waiting) = std::sync::mpsc::channel();
        let (resume, paused) = std::sync::mpsc::channel::<()>();
        let paused = Mutex::new(paused);
        resources.guard.pause_before_calls(move |operation, key| {
            if operation == "get" && key.contains("wal/") {
                let _ = entered.send(());
                let _ = paused.lock().unwrap().recv();
            }
        });
        let repair = std::thread::spawn({
            let forge = forge.clone();
            move || forge.catch_up("app")
        });
        waiting.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(forge.evict_idle(), 0);
        drop(resume);
        repair.join().unwrap().unwrap();
        assert_eq!(forge.evict_idle(), 1);
    }

    #[tokio::test]
    async fn only_an_open_repository_that_nobody_deletes_catches_up() {
        let harness = harness();
        let forge = &harness.forge;
        create(&harness.router, "app").await;
        forge.catch_up("app").unwrap();
        assert_eq!(forge.evict_idle(), 1);
        forge.catch_up("app").unwrap();
        assert_eq!(forge.engines.len(), 0, "a repair opens no engine");
        // Now it is behind an index that it cannot read.
        let post = |path: &'static str, body| {
            call_simple(&harness.router, Method::POST, path, Some(body), &[])
        };
        let save = serde_json::json!({"changes": [
            {"path": "a", "action": "upsert", "contentBase64": "YQ=="}
        ]});
        let saved = post("/repos/app/api/workspaces/w/snapshot", save).await;
        assert_eq!(saved.0, StatusCode::OK);
        let prefix = record(forge, "app").unwrap().bucket_prefix();
        let index = format!("{prefix}index/heads.json");
        forge.bucket.put_overwrite(&index, b"damaged").unwrap();
        let land = serde_json::json!({"source": "workspace:w", "targetBookmark": "main"});
        let landed = post("/repos/app/api/land", land).await;
        assert_ne!(landed.0, StatusCode::OK);
        assert!(forge.catch_up("app").is_err());
        let deletion = forge.repo_gate("app").try_enter_exclusive().unwrap();
        forge.catch_up("app").unwrap();
        drop(deletion);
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

    async fn upload(router: &Router, path: &str, id_header: &str, data: Vec<u8>) -> Vec<u8> {
        let request = build_request(Method::POST, path, Some(Body::from(data)), &[], None);
        let (status, headers, body) = call(router, request).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body:?}");
        let id = headers[id_header].to_str().unwrap();
        jj_tandem_protocol::hex::from_hex(id).unwrap()
    }

    /// Creating or importing a repository evicts the idle engines, also
    /// between the uploads of a client and its publish.
    #[tokio::test]
    async fn an_upload_waits_for_its_publish_across_an_eviction() {
        use jj_tandem_protocol::hex::to_hex;
        use jj_tandem_repository::protos::{simple_op_store, simple_store};
        use prost::Message as _;

        let harness = harness();
        let router = &harness.router;
        let create = serde_json::json!({"name": "evicted"});
        let (status, _) = call_simple(router, Method::POST, "/api/repos", Some(create), &[]).await;
        assert_eq!(status, StatusCode::CREATED);
        let api = "/repos/evicted/api";
        let content = b"uploaded before the eviction\x00\xff".to_vec();

        // Upload as a client does. Without the disk the publish is refused, and
        // the second attempt uploads again.
        for lose_disk in [true, false] {
            let object = |kind: &str| format!("{api}/objects/{kind}");
            let file = upload(
                router,
                &object("file"),
                wire::HEADER_OBJECT_ID,
                content.clone(),
            )
            .await;
            let value = simple_store::tree_value::Value::File(simple_store::tree_value::File {
                id: file.clone(),
                ..Default::default()
            });
            let tree = simple_store::Tree {
                entries: vec![simple_store::tree::Entry {
                    name: "note".to_string(),
                    value: Some(simple_store::TreeValue { value: Some(value) }),
                }],
            };
            let tree = tree.encode_to_vec();
            let tree = upload(router, &object("tree"), wire::HEADER_OBJECT_ID, tree).await;
            let commit = simple_store::Commit {
                parents: vec![vec![0; 20]],
                root_tree: vec![tree],
                change_id: vec![1; 16],
                ..Default::default()
            };
            let commit = commit.encode_to_vec();
            let commit = upload(router, &object("commit"), wire::HEADER_OBJECT_ID, commit).await;
            let view = simple_op_store::View {
                head_ids: vec![commit.clone()],
                ..Default::default()
            };
            let path = format!("{api}/views");
            let view = upload(router, &path, wire::HEADER_VIEW_ID, view.encode_to_vec()).await;
            let request = build_request(Method::GET, &format!("{api}/heads"), None, &[], None);
            let (_, headers, heads) = call(router, request).await;
            let heads: serde_json::Value = serde_json::from_slice(&heads).unwrap();
            let old = heads["heads"][0].as_str().unwrap();
            let operation = simple_op_store::Operation {
                view_id: view,
                parents: vec![jj_tandem_protocol::hex::from_hex(old).unwrap()],
                ..Default::default()
            };
            let path = format!("{api}/ops");
            let operation = operation.encode_to_vec();
            let operation = upload(router, &path, wire::HEADER_OPERATION_ID, operation).await;

            assert_eq!(harness.forge.evict_idle(), 1);
            if lose_disk {
                std::fs::remove_dir_all(
                    harness
                        .forge
                        .repo_cache_dir(&storage(&harness.forge, "evicted")),
                )
                .unwrap();
            }

            let etag = headers[header::ETAG].to_str().unwrap();
            let publish = build_request(
                Method::POST,
                &format!("{api}/heads"),
                Some(json_body(serde_json::json!({
                    "oldIds": [old], "newId": to_hex(&operation), "workspaceId": ""
                }))),
                &[("if-match", etag)],
                None,
            );
            let (status, _, body) = call(router, publish).await;
            let body = String::from_utf8_lossy(&body);
            if lose_disk {
                assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
                assert!(body.contains(&to_hex(&operation)), "{body}");
                continue;
            }
            assert_eq!(status, StatusCode::OK, "{body}");

            assert_eq!(harness.forge.evict_idle(), 1);
            std::fs::remove_dir_all(
                harness
                    .forge
                    .repo_cache_dir(&storage(&harness.forge, "evicted")),
            )
            .unwrap();
            let path = format!("{api}/files/note?rev={}", to_hex(&commit));
            let (status, body) = call_simple(router, Method::GET, &path, None, &[]).await;
            assert_eq!((status, &body[..]), (StatusCode::OK, &content[..]));
        }
    }

    /// A repository with one saved file that only the disk has, as a release up
    /// to v0.5.0 could leave it, and the path that reads this file.
    async fn repository_with_a_gap(harness: &Harness) -> String {
        let router = &harness.router;
        let (status, _) = call_simple(
            router,
            Method::POST,
            "/api/repos",
            Some(serde_json::json!({"name": "gap"})),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let change = serde_json::json!({
            "path": "note", "action": "upsert", "contentBase64": "b25seSBoZXJlAP8="
        });
        let (status, body) = call_simple(
            router,
            Method::POST,
            "/repos/gap/api/workspaces/w/snapshot",
            Some(serde_json::json!({"changes": [change]})),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let saved: SnapshotResponse = serde_json::from_slice(&body).unwrap();
        let prefix = record(&harness.forge, "gap").unwrap().bucket_prefix();
        let shard = format!("{prefix}shards/{}", saved.commit_id);
        assert!(harness.forge.bucket.exists(&shard).unwrap());
        harness.forge.bucket.delete(&shard).unwrap();
        assert_eq!(harness.forge.evict_idle(), 1);
        format!("/repos/gap/api/files/note?rev={}", saved.commit_id)
    }

    async fn read_the_gap(harness: &Harness, path: &str) -> (StatusCode, Vec<u8>) {
        let (status, body) = call_simple(&harness.router, Method::GET, path, None, &[]).await;
        (status, body.to_vec())
    }

    const ONLY_HERE: &[u8] = b"only here\x00\xff";

    #[tokio::test]
    async fn a_failed_reopen_keeps_the_only_copy_of_an_old_file() {
        let harness = harness();
        let path = repository_with_a_gap(&harness).await;
        let (status, _) =
            call_simple(&harness.router, Method::DELETE, "/api/repos/gap", None, &[]).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let reservation = reopen(&harness.forge, "gap");
        assert!(harness.forge.discard(&reservation).unwrap());
        create(&harness.router, "gap").await;
        assert_eq!(
            read_the_gap(&harness, &path).await,
            (StatusCode::OK, ONLY_HERE.to_vec())
        );
    }

    #[tokio::test]
    async fn a_deleted_repository_keeps_the_only_copy_of_an_old_file() {
        let harness = harness();
        let path = repository_with_a_gap(&harness).await;
        let router = &harness.router;
        let delete = |uri: &'static str| call_simple(router, Method::DELETE, uri, None, &[]);
        assert_eq!(delete("/api/repos/gap").await.0, StatusCode::NO_CONTENT);
        // An import cannot use the name, and does not touch the cache.
        let empty = harness._dir.path().join("empty.git");
        let made = std::process::Command::new("git")
            .args(["init", "--quiet", "--bare"])
            .arg(&empty)
            .status();
        assert!(made.unwrap().success());
        let import = serde_json::json!({"path": empty});
        let uri = "/api/repos/gap/import-local";
        let (status, _) = call_simple(router, Method::POST, uri, Some(import), &[]).await;
        assert_eq!(status, StatusCode::CONFLICT);
        create(router, "gap").await;
        let read = read_the_gap(&harness, &path).await;
        assert_eq!(read, (StatusCode::OK, ONLY_HERE.to_vec()));

        let cache = harness
            .forge
            .repo_cache_dir(&storage(&harness.forge, "gap"));
        assert!(cache.exists());
        let purged = delete("/api/repos/gap?purge=true").await.0;
        assert_eq!(purged, StatusCode::NO_CONTENT);
        assert!(!cache.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_bucket_error_leaves_the_cache_in_place() {
        use std::os::unix::fs::PermissionsExt as _;
        let harness = harness();
        let path = repository_with_a_gap(&harness).await;
        let index = harness
            ._dir
            .path()
            .join("bucket/repos")
            .join(storage(&harness.forge, "gap"))
            .join("index/heads.json");
        let set_mode = |mode| {
            std::fs::set_permissions(&index, std::fs::Permissions::from_mode(mode)).unwrap();
        };

        set_mode(0o000);
        let (status, _) = read_the_gap(&harness, &path).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        set_mode(0o644);
        // It did not move for a moment either.
        assert!(!harness
            .forge
            .caches(&storage(&harness.forge, "gap"))
            .damaged
            .exists());

        let answer = read_the_gap(&harness, &path).await;
        assert_eq!(answer, (StatusCode::OK, ONLY_HERE.to_vec()));
        assert_eq!(harness.forge.sample(true).damaged_caches, 0);

        // The cache is not the cause, also if the error looks like damage.
        assert_eq!(harness.forge.evict_idle(), 1);
        let bytes = std::fs::read(&index).unwrap();
        std::fs::remove_file(&index).unwrap();
        std::fs::create_dir(&index).unwrap();
        let (status, _) = read_the_gap(&harness, &path).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(!harness
            .forge
            .caches(&storage(&harness.forge, "gap"))
            .damaged
            .exists());
        std::fs::remove_dir(&index).unwrap();
        std::fs::write(&index, bytes).unwrap();
        let answer = read_the_gap(&harness, &path).await;
        assert_eq!(answer, (StatusCode::OK, ONLY_HERE.to_vec()));

        // Without a cache there is nothing to move.
        assert_eq!(harness.forge.evict_idle(), 1);
        std::fs::remove_dir_all(
            harness
                .forge
                .repo_cache_dir(&storage(&harness.forge, "gap")),
        )
        .unwrap();
        std::fs::write(&index, b"damaged").unwrap();
        let (status, _) = read_the_gap(&harness, &path).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!harness
            .forge
            .caches(&storage(&harness.forge, "gap"))
            .damaged
            .exists());
    }

    /// The error has no number of the system, but it says nothing about the cache.
    #[tokio::test]
    async fn a_bucket_that_is_gone_leaves_the_cache_in_place() {
        use jj_tandem_storage::guard::Guard;
        let dir = tempfile::tempdir().unwrap();
        let (cache, bucket) = (dir.path().join("cache"), dir.path().join("bucket"));
        std::fs::create_dir(&bucket).unwrap();
        let guard = Guard::closed();
        guard.set(Some(std::time::Duration::MAX));
        let resources = HostResources {
            guard,
            ..HostResources::new(Directory::Cache)
        };
        let spec = bucket.to_string_lossy();
        let forge = ForgeServer::new_with_resources(cache.clone(), spec, AuthMode::None, resources);
        let harness = harness_with_forge(forge.unwrap(), dir, cache);
        let forge = &harness.forge;
        create(&harness.router, "project").await;
        let record = record(forge, "project").unwrap();
        assert_eq!(forge.evict_idle(), 1);

        let away = bucket.with_file_name("away");
        std::fs::rename(&bucket, &away).unwrap();
        let error = forge.open_engine(&record, false).err().unwrap();
        assert!(error.is::<BucketUnavailable>(), "{error:#}");
        assert!(!bucket.exists());
        assert!(forge.repo_cache_dir(record.storage()).exists());
        // It did not move for a moment either.
        assert!(!forge.caches(record.storage()).damaged.exists());
        std::fs::rename(&away, &bucket).unwrap();
        forge.open_engine(&record, false).unwrap();
    }

    fn damage_cache(harness: &Harness) -> (PathBuf, Vec<u8>) {
        let file = Path::new(".jj/repo/store/type");
        let path = harness
            .forge
            .repo_cache_dir(&storage(&harness.forge, "gap"))
            .join(file);
        let good = std::fs::read(&path).unwrap();
        std::fs::write(&path, b"damaged").unwrap();
        (file.to_path_buf(), good)
    }

    #[tokio::test]
    async fn a_damaged_cache_is_moved_aside_and_not_deleted() {
        let harness = harness();
        let path = repository_with_a_gap(&harness).await;
        let forge = &harness.forge;

        // Twice, because the second one must not replace the first.
        for count in 1..=2 {
            let (file, good) = damage_cache(&harness);
            let (status, _) = call_simple(
                &harness.router,
                Method::GET,
                "/repos/gap/api/heads",
                None,
                &[],
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(forge.sample(true).damaged_caches, count);
            assert_eq!(forge.evict_idle(), 1);
            let aside = forge
                .caches(&storage(&harness.forge, "gap"))
                .damaged
                .join(count.to_string());
            assert_eq!(std::fs::read(aside.join(&file)).unwrap(), b"damaged");
            std::fs::write(aside.join(&file), good).unwrap();
        }
        assert_ne!(read_the_gap(&harness, &path).await.0, StatusCode::OK);
        assert_eq!(forge.evict_idle(), 1);

        // The operator can bring the lost file back from the first one.
        let cache = forge.repo_cache_dir(&storage(&harness.forge, "gap"));
        std::fs::remove_dir_all(&cache).unwrap();
        std::fs::rename(
            forge
                .caches(&storage(&harness.forge, "gap"))
                .damaged
                .join("1"),
            &cache,
        )
        .unwrap();
        let answer = read_the_gap(&harness, &path).await;
        assert_eq!(answer, (StatusCode::OK, ONLY_HERE.to_vec()));

        let (status, _) = call_simple(
            &harness.router,
            Method::DELETE,
            "/api/repos/gap?purge=true",
            None,
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(forge.sample(true).damaged_caches, 0);
    }

    /// The disk of a v0.5.0 host has no mark, and it can have the only copy of
    /// an object. No start of this release, also after a power loss, can lose it.
    #[tokio::test]
    async fn a_v0_5_0_cache_is_opened_and_never_deleted() {
        let harness = harness();
        let path = repository_with_a_gap(&harness).await;
        let forge = &harness.forge;
        let storage = storage(forge, "gap");
        let cache = forge.repo_cache_dir(&storage);
        let mark = cache.join(jj_tandem_storage::CACHE_MARK);
        let aside = forge.caches(&storage).damaged.join("1");
        std::fs::remove_file(&mark).unwrap();

        // The first start, and one after a clean stop.
        for clean_stop in [false, true] {
            if clean_stop {
                let written = std::fs::read_to_string(&mark).unwrap();
                let mut written: serde_json::Value = serde_json::from_str(&written).unwrap();
                assert_eq!(written["inherited"], true);
                written["writer"] = serde_json::Value::Null;
                std::fs::write(&mark, written.to_string()).unwrap();
            }
            let answer = read_the_gap(&harness, &path).await;
            assert_eq!(answer, (StatusCode::OK, ONLY_HERE.to_vec()));
            assert_eq!(forge.evict_idle(), 1);
            assert!(!aside.exists());
        }

        // After a power loss. The bucket never had the object.
        let written = std::fs::read_to_string(&mark).unwrap();
        let mut written: serde_json::Value = serde_json::from_str(&written).unwrap();
        written["writer"]["boot"] = "earlier".into();
        written["writer"]["session"] = "earlier".into();
        std::fs::write(&mark, written.to_string()).unwrap();
        assert_ne!(read_the_gap(&harness, &path).await.0, StatusCode::OK);
        assert_eq!(forge.sample(true).damaged_caches, 1);
        assert_eq!(forge.evict_idle(), 1);

        // The operator brings the old cache back.
        std::fs::remove_dir_all(&cache).unwrap();
        std::fs::rename(&aside, &cache).unwrap();
        std::fs::remove_file(&mark).unwrap();
        let answer = read_the_gap(&harness, &path).await;
        assert_eq!(answer, (StatusCode::OK, ONLY_HERE.to_vec()));
        assert_eq!(forge.sample(true).damaged_caches, 0);
    }

    #[test]
    fn only_a_lasting_error_proves_damage() {
        use anyhow::{anyhow, Context as _};
        let system = |code| std::io::Error::from_raw_os_error(code);
        let result = |code| Err::<(), _>(system(code)).context("open the store");
        for code in [
            libc::EMFILE,
            libc::ENOSPC,
            libc::EACCES,
            libc::EINTR,
            libc::EIO,
        ] {
            assert!(!proves_damage(&result(code).unwrap_err()), "{code}");
            assert!(!proves_damage(&anyhow!("read a: {}", system(code))));
        }
        for code in [libc::ENOENT, libc::ENOTDIR, libc::EISDIR] {
            assert!(proves_damage(&result(code).unwrap_err()), "{code}");
        }
        assert!(proves_damage(&anyhow!("unexpected end of file")));
    }

    /// Nothing is wrong with this cache. It has the only copy of an object.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_cache_that_cannot_be_read_for_a_moment_stays() {
        use std::os::unix::fs::PermissionsExt as _;
        let harness = harness();
        let path = repository_with_a_gap(&harness).await;
        let store = harness
            .forge
            .repo_cache_dir(&storage(&harness.forge, "gap"))
            .join(".jj/repo/store");
        let set_mode = |mode| {
            std::fs::set_permissions(&store, std::fs::Permissions::from_mode(mode)).unwrap();
        };

        set_mode(0o000);
        let (status, _) = read_the_gap(&harness, &path).await;
        set_mode(0o755);
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!harness
            .forge
            .caches(&storage(&harness.forge, "gap"))
            .damaged
            .exists());

        let answer = read_the_gap(&harness, &path).await;
        assert_eq!(answer, (StatusCode::OK, ONLY_HERE.to_vec()));
    }

    /// The bucket cannot replace the cache, so the cache must be there when
    /// somebody has repaired the bucket.
    #[tokio::test]
    async fn a_cache_that_cannot_be_built_again_stays() {
        let harness = harness();
        let path = repository_with_a_gap(&harness).await;
        let prefix = record(&harness.forge, "gap").unwrap().bucket_prefix();
        let key = &format!("{prefix}index/heads.json");
        let index = harness.forge.bucket.get(key).unwrap().unwrap();
        let page = || harness.forge.metrics().render(harness.forge.sample(true));
        let has_lost_objects =
            |n: u32| page().contains(&format!("\ntandem_lost_objects_total {n}\n"));
        assert!(has_lost_objects(0), "{}", page());
        harness.forge.bucket.put_overwrite(key, b"damaged").unwrap();

        let (status, _) = read_the_gap(&harness, &path).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        let sample = harness.forge.sample(true);
        assert_eq!(sample.damaged_caches, 0);
        assert_ne!(sample.disk.total, 0);
        assert!(has_lost_objects(1), "{}", page());
        harness.forge.bucket.put_overwrite(key, &index).unwrap();

        let answer = read_the_gap(&harness, &path).await;
        assert_eq!(answer, (StatusCode::OK, ONLY_HERE.to_vec()));
    }

    /// The heads are only in the index, so neither the cache nor an empty
    /// history may take its place. The other repositories do not notice.
    #[tokio::test]
    async fn a_repository_that_lost_its_index_is_refused_alone() {
        let harness = harness();
        let forge = &harness.forge;
        for name in ["other", "app"] {
            create(&harness.router, name).await;
        }
        let save = |name: &'static str, bytes: &'static str| {
            let change = serde_json::json!({
                "path": "note", "action": "upsert", "contentBase64": bytes
            });
            let uri = format!("/repos/{name}/api/workspaces/w/snapshot");
            let router = &harness.router;
            async move {
                let body = serde_json::json!({"changes": [change]});
                let (status, body) = call_simple(router, Method::POST, &uri, Some(body), &[]).await;
                assert_eq!(status, StatusCode::OK, "{body:?}");
                let saved: SnapshotResponse = serde_json::from_slice(&body).unwrap();
                format!("/repos/{name}/api/files/note?rev={}", saved.commit_id)
            }
        };
        let other = save("other", "b3RoZXIA/w==").await;
        save("app", "b25l").await;
        let record = record(forge, "app").unwrap();
        let cache = forge.repo_cache_dir(record.storage());
        let old_cache = harness.cache_root.join("old");
        let copied = std::process::Command::new("cp")
            .arg("-a")
            .args([&cache, &old_cache])
            .status()
            .unwrap();
        assert!(copied.success());
        let newer = save("app", "bmV3ZXIA/w==").await;
        // A save moves only the pointer of its workspace, and a land the heads.
        let land = serde_json::json!({"source": "workspace:w", "targetBookmark": "main"});
        let uri = "/repos/app/api/land";
        let landed = call_simple(&harness.router, Method::POST, uri, Some(land), &[]).await;
        assert_eq!(landed.0, StatusCode::OK, "{:?}", landed.1);
        forge.evict_idle();

        let key = &format!("{}index/heads.json", record.bucket_prefix());
        let index = forge.bucket.get(key).unwrap().unwrap();
        forge.bucket.delete(key).unwrap();
        // First with a cache that does not have the last save, then with none.
        std::fs::remove_dir_all(&cache).unwrap();
        std::fs::rename(&old_cache, &cache).unwrap();
        for lost in 1..=2 {
            let error = forge.open_engine(&record, false).err().unwrap();
            assert!(error.is::<LostIndex>(), "{error:#}");
            let message = format!("{error:#}");
            assert!(message.contains(record.storage()), "{message}");
            assert!(message.contains("index/heads.json"), "{message}");
            assert!(!forge.bucket.exists(key).unwrap());
            let sample = forge.sample(true);
            assert_eq!(sample.damaged_caches, 0);
            let page = forge.metrics().render(sample);
            let count = format!("\ntandem_lost_objects_total {lost}\n");
            assert!(page.contains(&count), "{page}");
            let _ = std::fs::remove_dir_all(&cache);
        }
        let (status, _) = read_the_gap(&harness, &newer).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!forge.bucket.exists(key).unwrap());
        assert_eq!(
            read_the_gap(&harness, &other).await,
            (StatusCode::OK, b"other\x00\xff".to_vec())
        );

        forge.bucket.put_overwrite(key, &index).unwrap();
        assert_eq!(
            read_the_gap(&harness, &newer).await,
            (StatusCode::OK, b"newer\x00\xff".to_vec())
        );
    }

    #[test]
    fn a_refused_publish_tells_the_client_why() {
        for (error, status) in [
            (
                anyhow::Error::new(jj_tandem_repository::MissingObject {
                    kind: "file",
                    id: "ab".to_string(),
                }),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                anyhow::Error::new(jj_tandem_repository::HostBusy::QueueFull),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                anyhow::anyhow!("no route").context(jj_tandem_storage::BucketUnavailable),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
        ] {
            let error = error.context("write WAL entries");
            assert_eq!(crate::http::publish_refusal(&error), Some(status));
            assert_eq!(ForgeError::from_error(error).status, status);
        }
        // To come again does not help, so it is no 503.
        let closed = anyhow::Error::new(jj_tandem_repository::HostBusy::Closed);
        let closed = closed.context("nothing was published");
        assert_eq!(crate::http::publish_refusal(&closed), None);
        let status = ForgeError::from_error(closed).status;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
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
            let status = Command::new("git")
                .arg("-C")
                .arg(&source)
                .args(&args)
                .status()
                .unwrap();
            assert!(status.success());
        }
        std::fs::write(source.join("file.txt"), b"hello bundle\n").unwrap();
        assert!(Command::new("git")
            .arg("-C")
            .arg(&source)
            .args(["add", "--all"])
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .arg("-C")
            .arg(&source)
            .args(["commit", "--quiet", "-m", "init"])
            .status()
            .unwrap()
            .success());
        let bundle_path = temp.path().join("src.bundle");
        assert!(Command::new("git")
            .arg("-C")
            .arg(&source)
            .args([
                "bundle",
                "create",
                bundle_path.to_str().unwrap(),
                "--branches"
            ])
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
                let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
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
        assert_eq!(record(&harness.forge, "bundle-app"), None);

        // Admin import succeeds, duplicate returns 409.
        let (status, body) = call_bytes(
            Method::POST,
            "/api/repos/bundle-app/import-bundle?branch=main",
            Body::from(bundle_bytes.clone()),
            None,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "{}",
            String::from_utf8_lossy(&body)
        );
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
        let actor = crate::compaction_actor(harness.forge.metrics());
        assert_eq!(harness.forge.compact_due_repos(&actor).await, 1);
        assert_eq!(harness.forge.compact_due_repos(&actor).await, 0);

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
        assert!(!harness
            .forge
            .bucket
            .list_prefix("repos/soft-repo@")
            .unwrap()
            .is_empty());
        let (status, _) =
            call_bytes(Method::DELETE, "/api/repos/soft-repo", Body::empty(), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(!harness
            .forge
            .bucket
            .list_prefix("repos/soft-repo@")
            .unwrap()
            .is_empty());

        assert!(!harness
            .forge
            .bucket
            .list_prefix("repos/bundle-app@")
            .unwrap()
            .is_empty());
        let (status, _) = call_bytes(
            Method::DELETE,
            "/api/repos/bundle-app?purge=true",
            Body::empty(),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(harness
            .forge
            .bucket
            .list_prefix("repos/bundle-app@")
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn the_compaction_queue_has_only_waiting_work_and_ends_with_the_pass() {
        let harness = harness();
        for name in ["a", "b", "c"] {
            let body = serde_json::json!({ "name": name });
            let (status, _) =
                call_simple(&harness.router, Method::POST, "/api/repos", Some(body), &[]).await;
            assert_eq!(status, StatusCode::CREATED);
        }
        let depth = |expected: usize| {
            harness
                .forge
                .metrics()
                .render(HostSample::default())
                .contains(&format!(
                    "tandem_actor_queue_depth{{actor=\"compaction\"}} {expected}\n"
                ))
        };
        // The pass stops at the first repository.
        harness.forge.faults.hold_next_compaction();
        let pass = tokio::spawn({
            let forge = Arc::clone(&harness.forge);
            async move {
                let actor = crate::compaction_actor(forge.metrics());
                forge.compact_due_repos(&actor).await
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !depth(2) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("one repository is in progress, and two wait");
        pass.abort();
        assert!(pass.await.unwrap_err().is_cancelled());
        assert!(depth(0), "an aborted pass leaves no queue");
        harness.forge.faults.release_compaction();
    }

    async fn set_bookmark(harness: &Harness, repo: &str, name: &str) {
        let (status, body) = call_simple(
            &harness.router,
            Method::POST,
            &format!("/repos/{repo}/api/bookmarks/{name}"),
            Some(serde_json::json!({"rev": "root()"})),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
    }

    #[tokio::test]
    async fn a_long_tail_is_compacted_without_the_timer_and_without_a_stop_of_publishes() {
        let harness = harness();
        for name in ["long", "short"] {
            let body = serde_json::json!({ "name": name });
            let (status, _) =
                call_simple(&harness.router, Method::POST, "/api/repos", Some(body), &[]).await;
            assert_eq!(status, StatusCode::CREATED);
            set_bookmark(&harness, name, "first").await;
        }
        let actor = crate::compaction_actor(harness.forge.metrics());
        assert_eq!(harness.forge.compact_long_tails(&actor).await, 0);

        let due = harness.forge.compaction_due();
        for number in 0..128 {
            set_bookmark(&harness, "long", &format!("mark-{number}")).await;
        }
        tokio::time::timeout(std::time::Duration::from_secs(10), due.notified())
            .await
            .expect("the repository asks for a compaction");
        let sample = harness.forge.sample(true);
        assert!(sample.uncompacted_entries >= 128 && sample.uncompacted_bytes > 0);

        harness.forge.faults.hold_next_compaction();
        let pass = tokio::spawn({
            let forge = Arc::clone(&harness.forge);
            async move { forge.compact_long_tails(&actor).await }
        });
        let faults = Arc::clone(&harness.forge.faults);
        tokio::task::spawn_blocking(move || faults.wait_for_held_compaction())
            .await
            .unwrap();
        set_bookmark(&harness, "long", "during").await;
        harness.forge.faults.release_compaction();
        assert_eq!(pass.await.unwrap(), 1, "only the long one");
        // Each has the one publish that no checkpoint covers, or two.
        assert!(harness.forge.sample(true).uncompacted_entries <= 2);
    }

    /// The turn of a repository that the pass cannot use must not stay open.
    #[tokio::test]
    async fn a_repository_that_missed_its_turn_asks_again() {
        let harness = harness();
        let body = serde_json::json!({ "name": "long" });
        let (status, _) =
            call_simple(&harness.router, Method::POST, "/api/repos", Some(body), &[]).await;
        assert_eq!(status, StatusCode::CREATED);
        let actor = crate::compaction_actor(harness.forge.metrics());
        let due = harness.forge.compaction_due();
        for turn in 0..2 {
            for number in 0..128 {
                set_bookmark(&harness, "long", &format!("mark-{turn}-{number}")).await;
            }
            tokio::time::timeout(std::time::Duration::from_secs(10), due.notified())
                .await
                .expect("the repository asks for a compaction");
            let gate = harness.forge.repo_gate("long");
            let in_use = (turn == 0).then(|| gate.try_enter_exclusive().unwrap());
            let compacted = harness.forge.compact_long_tails(&actor).await;
            assert_eq!(compacted, usize::from(in_use.is_none()));
        }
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

    fn unescape_html_attr(value: &str) -> String {
        value
            .replace("&quot;", "\"")
            .replace("&#39;", "'")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&")
    }

    fn generate_test_rsa_pem() -> String {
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
        String::from_utf8(key_out.stdout).unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn github_manifest_routes_enforce_admin_and_complete_setup_flow() {
        use axum::routing::post as axum_post;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let pem = generate_test_rsa_pem();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let conversion_hits = Arc::new(AtomicUsize::new(0));
        let install_hits = Arc::new(AtomicUsize::new(0));
        let conversion_hits_clone = Arc::clone(&conversion_hits);
        let install_hits_clone = Arc::clone(&install_hits);
        let base_for_mock = base_url.clone();
        let mock_router = Router::new()
            .route(
                "/app-manifests/{code}/conversions",
                axum_post(move |AxumPath(code): AxumPath<String>| {
                    let pem = pem.clone();
                    let base = base_for_mock.clone();
                    let hits = Arc::clone(&conversion_hits_clone);
                    async move {
                        assert_eq!(code, "cb-code-1");
                        hits.fetch_add(1, Ordering::AcqRel);
                        Json(serde_json::json!({
                            "id": 6060,
                            "slug": "tandem-test",
                            "name": "Tandem Test",
                            "html_url": format!("{base}/apps/tandem-test"),
                            "pem": pem,
                            "client_secret": "DISCARD_CLIENT_SECRET",
                            "webhook_secret": "DISCARD_WEBHOOK_SECRET",
                        }))
                    }
                }),
            )
            .route(
                "/app/installations/{installation_id}",
                get(move |AxumPath(id): AxumPath<u64>, headers: HeaderMap| {
                    let hits = Arc::clone(&install_hits_clone);
                    async move {
                        assert!(headers
                            .get(header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .is_some_and(|v| v.starts_with("Bearer ")));
                        hits.fetch_add(1, Ordering::AcqRel);
                        Json(serde_json::json!({ "id": id }))
                    }
                }),
            );
        let mock_server = tokio::spawn(async move {
            axum::serve(listener, mock_router).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let cache_root = dir.path().join("cache");
        let bucket = dir.path().join("bucket");
        let state_dir = dir.path().join("state");
        let forge = ForgeServer::new(
            cache_root.clone(),
            bucket.to_string_lossy().to_string(),
            AuthMode::None,
        )
        .unwrap()
        .with_github_app_slot(Arc::new(crate::github_mirror::GitHubAppSlot::for_test(
            state_dir.clone(),
            base_url.clone(),
            base_url.clone(),
        )));
        let harness = harness_with_forge(forge, dir, cache_root);
        let router = &harness.router;

        // Readers can inspect status; origin derives https for .ts.net hosts.
        for actor in ["readonly", "workspace:agent-a", "admin"] {
            let (status, body) = call_simple(
                router,
                Method::GET,
                "/api/github/app",
                None,
                &[("x-tandem-as", actor), ("host", "my-forge.ts.net")],
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let app: jj_tandem_protocol::forge::GitHubAppStatusResponse =
                serde_json::from_slice(&body).unwrap();
            assert!(!app.configured);
            assert_eq!(app.source, jj_tandem_protocol::forge::GitHubAppSource::None);
            assert_eq!(
                app.setup_url.as_deref(),
                Some("https://my-forge.ts.net/api/github/setup")
            );
        }

        // Non-admin callers are forbidden on all mutating/setup GitHub App routes.
        for actor in ["readonly", "workspace:agent-a"] {
            for (method, uri, body) in [
                (Method::GET, "/api/github/setup", None),
                (Method::GET, "/api/github/callback?code=abc&state=xyz", None),
                (
                    Method::GET,
                    "/api/github/installed?installation_id=777",
                    None,
                ),
                (Method::DELETE, "/api/github/app", None),
                (
                    Method::POST,
                    "/api/repos/demo/import-github",
                    Some(serde_json::json!({ "owner": "acme", "repo": "demo" })),
                ),
            ] {
                let (status, _) =
                    call_simple(router, method.clone(), uri, body, &[("x-tandem-as", actor)]).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri} as {actor}");
            }
        }

        // Admin starts manifest flow; form contains escaped action URL and manifest JSON.
        let (status, headers, body) = call(
            router,
            build_request(
                Method::GET,
                "/api/github/setup?org=acme&name=My!Forge",
                None,
                &[
                    ("x-forwarded-host", "forge.example.test, proxy.internal"),
                    ("x-forwarded-proto", "https"),
                ],
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
        let html = String::from_utf8(body.to_vec()).unwrap();
        let action_start = html.find("action=\"").unwrap() + 8;
        let action_end = html[action_start..].find('"').unwrap() + action_start;
        let action_url = unescape_html_attr(&html[action_start..action_end]);
        assert!(action_url.starts_with(&format!(
            "{base_url}/organizations/acme/settings/apps/new?state="
        )));
        let state = action_url.split("state=").nth(1).unwrap().to_string();
        let manifest_start = html.find("name=\"manifest\" value=\"").unwrap() + 23;
        let manifest_end = html[manifest_start..].find('"').unwrap() + manifest_start;
        let manifest: serde_json::Value =
            serde_json::from_str(&unescape_html_attr(&html[manifest_start..manifest_end])).unwrap();
        assert_eq!(manifest["name"], "MyForge");
        assert_eq!(manifest["url"], "https://forge.example.test");

        // Callback exchanges code and redirects 303 to install_url.
        let (status, headers, _) = call(
            router,
            build_request(
                Method::GET,
                &format!("/api/github/callback?code=cb-code-1&state={state}"),
                None,
                &[],
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(
            headers[header::LOCATION],
            format!("{base_url}/apps/tandem-test/installations/new")
        );
        assert_eq!(conversion_hits.load(Ordering::Acquire), 1);

        // Reused state is rejected with 400.
        let (status, _) = call_simple(
            router,
            Method::GET,
            &format!("/api/github/callback?code=cb-code-1&state={state}"),
            None,
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Installed callback verifies installation and renders commands.
        let (status, headers, body) = call(
            router,
            build_request(
                Method::GET,
                "/api/github/installed?installation_id=777&setup_action=install",
                None,
                &[("host", "my-forge.ts.net")],
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
        let installed_html = String::from_utf8(body.to_vec()).unwrap();
        assert!(installed_html.contains("Tandem Test"));
        assert!(installed_html.contains("6060"));
        assert!(installed_html.contains("777"));
        assert!(installed_html.contains("td repo import --server https://my-forge.ts.net github:&lt;owner&gt;/&lt;repo&gt; --mirror"));
        assert!(installed_html.contains("td repo mirror set --server https://my-forge.ts.net --name &lt;name&gt; &lt;owner&gt;/&lt;repo&gt;"));
        assert_eq!(install_hits.load(Ordering::Acquire), 1);

        let (status, body) = call_simple(router, Method::GET, "/api/github/app", None, &[]).await;
        assert_eq!(status, StatusCode::OK);
        let app: jj_tandem_protocol::forge::GitHubAppStatusResponse =
            serde_json::from_slice(&body).unwrap();
        assert!(app.configured);
        assert_eq!(
            app.source,
            jj_tandem_protocol::forge::GitHubAppSource::Manifest
        );
        assert_eq!(app.app_id, Some(6060));
        assert_eq!(app.default_installation_id, Some(777));

        // Disconnect returns 204, then 404.
        let (status, _) = call_simple(router, Method::DELETE, "/api/github/app", None, &[]).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = call_simple(router, Method::DELETE, "/api/github/app", None, &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Env-managed slot returns 409 Conflict on setup, callback, and disconnect.
        let env_dir = tempfile::tempdir().unwrap();
        let env_auth = Arc::new(
            crate::github_mirror::GitHubAppAuth::from_config(
                crate::github_mirror::GitHubAppConfig {
                    app_id: 9090,
                    private_key_pem: generate_test_rsa_pem(),
                    default_installation_id: None,
                    api_base: base_url.clone(),
                    web_base: base_url,
                },
            )
            .unwrap(),
        );
        let env_forge = ForgeServer::new(
            env_dir.path().join("cache"),
            env_dir.path().join("bucket").to_string_lossy().to_string(),
            AuthMode::None,
        )
        .unwrap()
        .with_github_app(Some(env_auth));
        let env_router = super::router(Arc::new(env_forge));
        for (method, uri) in [
            (Method::GET, "/api/github/setup"),
            (Method::GET, "/api/github/callback?code=c&state=s"),
            (Method::DELETE, "/api/github/app"),
        ] {
            let (status, _) = call_simple(&env_router, method.clone(), uri, None, &[]).await;
            assert_eq!(status, StatusCode::CONFLICT, "{method} {uri}");
        }

        mock_server.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn import_github_with_mirror_imports_exact_bytes_and_seeds_synced_status() {
        use axum::routing::post as axum_post;
        use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
        use base64::Engine as _;
        use std::process::Stdio;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let temp = tempfile::tempdir().unwrap();
        let (work_repo, expected_bytes, tip) = create_source_git(temp.path());
        let bare_repo = temp.path().join("acme-demo.git");
        let clone_out = Command::new("git")
            .args(["clone", "--bare", "-q"])
            .arg(&work_repo)
            .arg(&bare_repo)
            .output()
            .expect("create bare source repo");
        assert!(clone_out.status.success());

        let pem = generate_test_rsa_pem();
        let token = "ghs_import_mirror_secret_token_42".to_string();
        let expected_b64 = BASE64_STANDARD.encode(format!("x-access-token:{token}"));
        let push_hits = Arc::new(AtomicUsize::new(0));

        #[derive(Clone)]
        struct SmartGitMock {
            bare_repo: PathBuf,
            token: String,
            expected_b64: String,
            push_hits: Arc<AtomicUsize>,
        }

        #[derive(Deserialize)]
        struct GitServiceQuery {
            service: Option<String>,
        }

        fn check_auth(headers: &HeaderMap, expected_b64: &str) -> Result<(), Response> {
            let auth = headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if auth != format!("basic {expected_b64}") {
                return Err((StatusCode::UNAUTHORIZED, "bad auth").into_response());
            }
            Ok(())
        }

        let mock_state = SmartGitMock {
            bare_repo,
            token: token.clone(),
            expected_b64: expected_b64.clone(),
            push_hits: Arc::clone(&push_hits),
        };
        let mock_router = Router::new()
            .route(
                "/repos/{owner}/{repo}/installation",
                get(|AxumPath((owner, repo)): AxumPath<(String, String)>| async move {
                    assert_eq!(owner, "acme");
                    assert_eq!(repo, "demo");
                    Json(serde_json::json!({ "id": 4242 }))
                }),
            )
            .route(
                "/app/installations/{id}/access_tokens",
                axum_post(
                    |State(state): State<SmartGitMock>, AxumPath(id): AxumPath<u64>| async move {
                        assert_eq!(id, 4242);
                        let expires_at =
                            (jiff::Timestamp::now() + jiff::SignedDuration::from_secs(3600))
                                .to_string();
                        (
                            StatusCode::CREATED,
                            Json(serde_json::json!({
                                "token": state.token,
                                "expires_at": expires_at,
                            })),
                        )
                    },
                ),
            )
            .route(
                "/{owner}/{repo_git}/info/refs",
                get(
                    |State(state): State<SmartGitMock>,
                     Query(query): Query<GitServiceQuery>,
                     headers: HeaderMap| async move {
                        if let Err(resp) = check_auth(&headers, &state.expected_b64) {
                            return resp;
                        }
                        let service = query.service.expect("service query param");
                        let subcmd = service.strip_prefix("git-").expect("git- prefix");
                        let output = Command::new("git")
                            .arg(subcmd)
                            .arg("--stateless-rpc")
                            .arg("--advertise-refs")
                            .arg(&state.bare_repo)
                            .output()
                            .expect("git advertise-refs");
                        assert!(output.status.success());
                        let announce = format!("# service={service}\n");
                        let mut payload = format!("{:04x}", announce.len() + 4).into_bytes();
                        payload.extend_from_slice(announce.as_bytes());
                        payload.extend_from_slice(b"0000");
                        payload.extend_from_slice(&output.stdout);
                        (
                            [(
                                header::CONTENT_TYPE,
                                format!("application/x-{service}-advertisement"),
                            )],
                            payload,
                        )
                            .into_response()
                    },
                ),
            )
            .route(
                "/{owner}/{repo_git}/git-upload-pack",
                axum_post(
                    |State(state): State<SmartGitMock>, headers: HeaderMap, body: Bytes| async move {
                        if let Err(resp) = check_auth(&headers, &state.expected_b64) {
                            return resp;
                        }
                        let mut child = Command::new("git")
                            .args(["upload-pack", "--stateless-rpc"])
                            .arg(&state.bare_repo)
                            .stdin(Stdio::piped())
                            .stdout(Stdio::piped())
                            .stderr(Stdio::piped())
                            .spawn()
                            .expect("spawn git upload-pack");
                        {
                            use std::io::Write as _;
                            child.stdin.take().unwrap().write_all(&body).unwrap();
                        }
                        let output = child.wait_with_output().unwrap();
                        assert!(output.status.success());
                        (
                            [(header::CONTENT_TYPE, "application/x-git-upload-pack-result")],
                            output.stdout,
                        )
                            .into_response()
                    },
                ),
            )
            .route(
                "/{owner}/{repo_git}/git-receive-pack",
                axum_post(
                    |State(state): State<SmartGitMock>, headers: HeaderMap, body: Bytes| async move {
                        if let Err(resp) = check_auth(&headers, &state.expected_b64) {
                            return resp;
                        }
                        state.push_hits.fetch_add(1, Ordering::AcqRel);
                        let mut child = Command::new("git")
                            .args(["receive-pack", "--stateless-rpc"])
                            .arg(&state.bare_repo)
                            .stdin(Stdio::piped())
                            .stdout(Stdio::piped())
                            .stderr(Stdio::piped())
                            .spawn()
                            .expect("spawn git receive-pack");
                        {
                            use std::io::Write as _;
                            child.stdin.take().unwrap().write_all(&body).unwrap();
                        }
                        let output = child.wait_with_output().unwrap();
                        assert!(output.status.success());
                        (
                            [(header::CONTENT_TYPE, "application/x-git-receive-pack-result")],
                            output.stdout,
                        )
                            .into_response()
                    },
                ),
            )
            .with_state(mock_state);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let mock_server = tokio::spawn(async move {
            axum::serve(listener, mock_router).await.unwrap();
        });

        // Unconfigured forge returns 400 naming setup command / env var.
        let unconfigured = harness();
        let (status, body) = call_simple(
            &unconfigured.router,
            Method::POST,
            "/api/repos/gh-demo/import-github",
            Some(serde_json::json!({ "owner": "acme", "repo": "demo" })),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let err_text = String::from_utf8_lossy(&body);
        assert!(err_text.contains("td github setup") || err_text.contains("TANDEM_GITHUB_APP_ID"));

        // Configured forge imports repo with mirror enabled.
        let dir = tempfile::tempdir().unwrap();
        let cache_root = dir.path().join("cache");
        let bucket = dir.path().join("bucket");
        let auth = Arc::new(
            crate::github_mirror::GitHubAppAuth::from_config(
                crate::github_mirror::GitHubAppConfig {
                    app_id: 7171,
                    private_key_pem: pem,
                    default_installation_id: None,
                    api_base: base_url.clone(),
                    web_base: base_url,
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
        .with_github_app(Some(auth));
        let harness = harness_with_forge(forge, dir, cache_root);
        let router = &harness.router;

        // A soft-deleted repository still owns its bucket objects.
        let key = "repos/retained/wal/entry";
        let retained = b"retained data\0\xff";
        harness.forge.bucket.put_immutable(key, retained).unwrap();
        let (status, _) = call_simple(
            router,
            Method::POST,
            "/api/repos/retained/import-github",
            Some(serde_json::json!({"owner": "acme", "repo": "demo", "branch": "missing"})),
            &[],
        )
        .await;
        assert_eq!(
            harness.forge.bucket.get(key).unwrap().as_deref(),
            Some(retained.as_slice())
        );
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(record(&harness.forge, "retained"), None);

        // Invalid owner / repo return 400.
        for payload in [
            serde_json::json!({ "owner": "bad--owner", "repo": "demo" }),
            serde_json::json!({ "owner": "acme", "repo": "demo.git" }),
        ] {
            let (status, _) = call_simple(
                router,
                Method::POST,
                "/api/repos/gh-demo/import-github",
                Some(payload),
                &[],
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }

        let (status, body) = call_simple(
            router,
            Method::POST,
            "/api/repos/gh-demo/import-github",
            Some(serde_json::json!({
                "owner": "acme",
                "repo": "demo",
                "mirror": true,
            })),
            &[],
        )
        .await;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "import-github body: {}",
            String::from_utf8_lossy(&body)
        );
        let imported: ImportGitHubResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(imported.repo.name, "gh-demo");
        assert!(imported.imported_bookmarks.contains(&"main".to_string()));
        assert_eq!(imported.head_commit_id.as_deref(), Some(tip.as_str()));
        let mirror_cfg = imported.mirror.expect("auto-configured mirror");
        assert_eq!(mirror_cfg.owner, "acme");
        assert_eq!(mirror_cfg.repo, "demo");
        assert_eq!(mirror_cfg.installation_id, Some(4242));
        assert_eq!(mirror_cfg.bookmarks, vec!["main".to_string()]);
        assert!(mirror_cfg.enabled);

        // Duplicate import returns 409 Conflict.
        let (status, _) = call_simple(
            router,
            Method::POST,
            "/api/repos/gh-demo/import-github",
            Some(serde_json::json!({ "owner": "acme", "repo": "demo" })),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        // Exact file bytes match the imported Git commit.
        let (status, file_bytes) = call_simple(
            router,
            Method::GET,
            "/repos/gh-demo/api/files/hello.txt?rev=main",
            None,
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(file_bytes.as_ref(), expected_bytes.as_slice());

        // Mirror status starts synced with main == head commit ID.
        let (status, mirror_body) = call_simple(
            router,
            Method::GET,
            "/repos/gh-demo/api/mirror/github",
            None,
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let mirror_resp: jj_tandem_protocol::forge::GitHubMirrorResponse =
            serde_json::from_slice(&mirror_body).unwrap();
        assert!(mirror_resp.app_configured);
        let mirror_status = mirror_resp.status.expect("seeded mirror status");
        assert_eq!(mirror_status.state, MirrorSyncState::Synced);
        assert_eq!(
            mirror_status.pushed_refs.get("main").map(String::as_str),
            Some(tip.as_str())
        );

        // Background sync skips immediately without pushing because initial status is synced.
        assert_eq!(harness.forge.sync_due_mirrors().await, 0);
        assert_eq!(push_hits.load(Ordering::Acquire), 0);

        // Verify zero secrets in bucket JSON files.
        let prefix = record(&harness.forge, "gh-demo").unwrap().bucket_prefix();
        for key in ["_forge/catalog.json", &format!("{prefix}{MIRROR_KEY}")] {
            let bytes = harness.forge.bucket.get(key).unwrap().expect(key);
            let text = String::from_utf8_lossy(&bytes);
            assert!(!text.contains(&token), "{key} leaked token");
            assert!(!text.contains(&expected_b64), "{key} leaked auth header");
            assert!(!text.contains("PRIVATE KEY"), "{key} leaked private key");
        }

        mock_server.abort();
    }
}
