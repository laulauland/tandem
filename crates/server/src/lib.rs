//! Network host around the headless Tandem repository authority.

pub mod auth;
mod compat_v0_5;
pub mod control;
pub mod forge;
pub mod github_mirror;
mod history_stream;
mod http;
mod logging;
mod object_stream;
pub mod openapi;
mod ops;
mod process;
pub mod readiness;
pub mod site;
mod streaming;
pub mod tailscale;
mod writer;

pub use auth::{AuthConfig, AuthMode, Authority};
pub use http::router;
pub use process::{resolve_control_socket, start_background, stop_background, StartedServer};

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use jj_tandem_protocol::forge::{
    CheckRun, DescribeRequest, DiffResponse, GitHubMirrorResponse, LandRequest, LandResponse,
    ListBookmarksResponse, ListChecksResponse, ListWorkspacesResponse, LogResponse,
    MirrorSyncResponse, MirrorSyncState, MirrorSyncStatus, NewCommitRequest, RebaseRequest,
    ReportCheckRequest, SearchResponse, SetGitHubMirrorRequest, SnapshotRequest, SnapshotResponse,
    SquashRequest, TreeListResponse, WorkspaceSummary,
};
use jj_tandem_protocol::wire;
use jj_tandem_repository::{
    Lag, MalformedId, NotFound, PublishAuthority, Repository, ScopeDenied, UpdateResult,
};
use jj_tandem_storage::metrics::{
    ActorMetrics, GaugeGuard, HostSample, Metrics, PublishMetrics, RepositoriesBehind,
};
use tokio::sync::broadcast;

pub struct Server {
    repository: Arc<Repository>,
    auth_mode: AuthMode,
    writer_roles: writer::WriterRoles,
    body_admission: Arc<tokio::sync::Semaphore>,
    control_body_admission: Arc<tokio::sync::Semaphore>,
    publish_admission: PublishAdmission,
    stream_admission: streaming::Admission,
    pub(crate) github_app: Arc<github_mirror::GitHubAppSlot>,
    pub(crate) mirror_notify: Arc<tokio::sync::Notify>,
    mirror_sync_lock: Arc<tokio::sync::Mutex<()>>,
}

pub(crate) fn count_lag(counts: &mut RepositoriesBehind, lag: Option<Lag>) {
    match lag {
        None => {}
        Some(Lag::Behind) => counts.behind += 1,
        Some(Lag::Blocked) => counts.blocked += 1,
        Some(Lag::Poisoned) => counts.poisoned += 1,
    }
}

/// The repository label of a host that serves one unnamed repository.
const SINGLE_REPOSITORY: &str = "single";
const MAX_DECODED_BODIES: usize = 4;
const MAX_ACTIVE_PUBLISHES: usize = 4;
const MAX_QUEUED_PUBLISHES_PER_REPOSITORY: usize = 8;

/// Default host body admission shared by all repository engines in a forge.
pub(crate) const FORGE_BODY_ADMISSION: usize = MAX_DECODED_BODIES - 1;
pub(crate) const FORGE_CONTROL_BODY_ADMISSION: usize = 1;
pub(crate) const FORGE_PUBLISH_ADMISSION: usize = MAX_ACTIVE_PUBLISHES;

struct PublishAdmission {
    repository: Arc<tokio::sync::Semaphore>,
    host: Arc<tokio::sync::Semaphore>,
    queued: AtomicUsize,
    metrics: PublishMetrics,
}

#[derive(Debug)]
struct PublishPermit {
    _repository: tokio::sync::OwnedSemaphorePermit,
    _host: tokio::sync::OwnedSemaphorePermit,
    _active: GaugeGuard,
    metrics: PublishMetrics,
    admitted: std::time::Instant,
    wait_ms: u64,
    queue_depth: usize,
}

impl Drop for PublishPermit {
    fn drop(&mut self) {
        self.metrics.held(self.admitted.elapsed());
    }
}

struct PublishPermitCell(std::sync::Mutex<Option<PublishPermit>>);

struct QueueReservation<'a>(&'a AtomicUsize);

#[derive(Debug)]
struct PublishQueueFull;

impl std::fmt::Display for PublishQueueFull {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "repository publish queue is full")
    }
}

impl std::error::Error for PublishQueueFull {}

impl Drop for QueueReservation<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl PublishAdmission {
    fn new(host: Arc<tokio::sync::Semaphore>, metrics: PublishMetrics) -> Self {
        Self {
            repository: Arc::new(tokio::sync::Semaphore::new(1)),
            host,
            queued: AtomicUsize::new(0),
            metrics,
        }
    }

    async fn acquire(&self) -> Result<PublishPermit> {
        let started = std::time::Instant::now();
        let waiting = self.metrics.queued();
        let (repository, queue_depth) = match self.repository.clone().try_acquire_owned() {
            Ok(permit) => (permit, 0),
            Err(_) => {
                let previous = self
                    .queued
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |queued| {
                        (queued < MAX_QUEUED_PUBLISHES_PER_REPOSITORY).then_some(queued + 1)
                    })
                    .map_err(|_| anyhow::Error::new(PublishQueueFull))?;
                let reservation = QueueReservation(&self.queued);
                let permit = self
                    .repository
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(|_| anyhow::anyhow!("repository publish admission closed"));
                drop(reservation);
                (permit?, previous + 1)
            }
        };
        let host = self
            .host
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| anyhow::anyhow!("host publish admission closed"))?;
        drop(waiting);
        let waited = started.elapsed();
        Ok(PublishPermit {
            _repository: repository,
            _host: host,
            _active: self.metrics.admitted(waited),
            metrics: self.metrics.clone(),
            admitted: std::time::Instant::now(),
            wait_ms: waited.as_millis() as u64,
            queue_depth,
        })
    }
}

impl Server {
    async fn acquire_body(&self, control: bool) -> Result<tokio::sync::OwnedSemaphorePermit> {
        (if control {
            &self.control_body_admission
        } else {
            &self.body_admission
        })
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| anyhow::anyhow!("request body admission closed"))
    }

    async fn acquire_publish(&self) -> Result<PublishPermit> {
        self.publish_admission.acquire().await
    }

    pub fn new(repo: PathBuf, bucket: Option<&str>, auth_mode: AuthMode) -> Result<Self> {
        let settings = user_settings()?;
        Ok(Self::from_repository_with_admissions(
            Repository::new(&settings, repo, bucket)?,
            SINGLE_REPOSITORY,
            auth_mode,
            Arc::new(tokio::sync::Semaphore::new(FORGE_BODY_ADMISSION)),
            Arc::new(tokio::sync::Semaphore::new(FORGE_CONTROL_BODY_ADMISSION)),
            Arc::new(tokio::sync::Semaphore::new(FORGE_PUBLISH_ADMISSION)),
        ))
    }

    pub(crate) fn new_with_faults_and_budget(
        repo: PathBuf,
        bucket: Option<&str>,
        auth_mode: AuthMode,
        faults: Arc<jj_tandem_repository::FaultPoints>,
        staging_budget: Arc<jj_tandem_repository::StagingBudget>,
        body_admission: Arc<tokio::sync::Semaphore>,
        control_body_admission: Arc<tokio::sync::Semaphore>,
        publish_admission: Arc<tokio::sync::Semaphore>,
    ) -> Result<Self> {
        let settings = user_settings()?;
        Ok(Self::from_repository_with_admissions(
            Repository::new_with_faults_and_budget(
                &settings,
                repo,
                bucket,
                faults,
                staging_budget,
            )?,
            SINGLE_REPOSITORY,
            auth_mode,
            body_admission,
            control_body_admission,
            publish_admission,
        ))
    }

    /// In-process integration seam for driving an exact repository fault.
    #[doc(hidden)]
    pub fn new_with_faults_for_test(
        repo: PathBuf,
        bucket: Option<&str>,
        auth_mode: AuthMode,
        faults: Arc<jj_tandem_repository::FaultPoints>,
    ) -> Result<Self> {
        Self::new_with_faults_and_budget(
            repo,
            bucket,
            auth_mode,
            faults,
            Arc::new(jj_tandem_repository::StagingBudget::default()),
            Arc::new(tokio::sync::Semaphore::new(FORGE_BODY_ADMISSION)),
            Arc::new(tokio::sync::Semaphore::new(FORGE_CONTROL_BODY_ADMISSION)),
            Arc::new(tokio::sync::Semaphore::new(FORGE_PUBLISH_ADMISSION)),
        )
    }

    pub fn from_repository(repository: Repository, auth_mode: AuthMode) -> Self {
        Self::from_repository_with_admissions(
            repository,
            SINGLE_REPOSITORY,
            auth_mode,
            Arc::new(tokio::sync::Semaphore::new(FORGE_BODY_ADMISSION)),
            Arc::new(tokio::sync::Semaphore::new(FORGE_CONTROL_BODY_ADMISSION)),
            Arc::new(tokio::sync::Semaphore::new(FORGE_PUBLISH_ADMISSION)),
        )
    }

    /// `name` labels the publish metrics.
    pub(crate) fn from_repository_with_admissions(
        repository: Repository,
        name: &str,
        auth_mode: AuthMode,
        body_admission: Arc<tokio::sync::Semaphore>,
        control_body_admission: Arc<tokio::sync::Semaphore>,
        host_publish: Arc<tokio::sync::Semaphore>,
    ) -> Self {
        let stream_admission = streaming::Admission::new(repository.metrics());
        let publish_metrics = repository.metrics().publisher(name);
        Self {
            repository: Arc::new(repository),
            auth_mode,
            writer_roles: writer::WriterRoles::new(),
            body_admission,
            control_body_admission,
            publish_admission: PublishAdmission::new(host_publish, publish_metrics),
            stream_admission,
            github_app: Arc::new(github_mirror::GitHubAppSlot::empty(PathBuf::new())),
            mirror_notify: Arc::new(tokio::sync::Notify::new()),
            mirror_sync_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    pub(crate) fn sample(&self, ready: bool) -> HostSample {
        let staging = self.repository.staging_budget();
        let mut repositories_behind = RepositoriesBehind::default();
        count_lag(&mut repositories_behind, self.repository.lag());
        HostSample {
            ready,
            resident_engines: 1,
            resident_engines_limit: 1,
            staged_bytes: staging.used(),
            staged_bytes_limit: staging.limit(),
            cache_used_bytes: self.repository.cache_used_bytes(),
            damaged_caches: 0,
            repositories_behind,
        }
    }

    /// Share one limit between all repositories of a host.
    pub(crate) fn with_stream_admission(mut self, stream_admission: streaming::Admission) -> Self {
        self.stream_admission = stream_admission;
        self
    }

    pub fn with_github_app(
        mut self,
        github_app: Option<Arc<github_mirror::GitHubAppAuth>>,
    ) -> Self {
        self.github_app = match github_app {
            Some(auth) => Arc::new(github_mirror::GitHubAppSlot::from_auth(auth)),
            None => Arc::new(github_mirror::GitHubAppSlot::empty(PathBuf::new())),
        };
        self
    }

    pub fn with_github_app_slot(mut self, slot: Arc<github_mirror::GitHubAppSlot>) -> Self {
        self.github_app = slot;
        self
    }

    pub fn with_mirror_notify(mut self, mirror_notify: Arc<tokio::sync::Notify>) -> Self {
        self.mirror_notify = mirror_notify;
        self
    }

    #[doc(hidden)]
    pub fn durably_initialize(&self) -> Result<()> {
        self.repository.durably_initialize()
    }

    pub(crate) fn repo_info_body(&self) -> wire::RepoInfoBody {
        let info = self.repository.info();
        wire::RepoInfoBody {
            protocol_major: test_repo_info_u16(
                "TANDEM_TEST_REPO_INFO_PROTOCOL_MAJOR",
                wire::PROTOCOL_MAJOR,
            ),
            protocol_minor: test_repo_info_u16(
                "TANDEM_TEST_REPO_INFO_PROTOCOL_MINOR",
                wire::PROTOCOL_MINOR,
            ),
            tandem_version: env!("CARGO_PKG_VERSION").to_string(),
            backend_name: test_repo_info_text(
                "TANDEM_TEST_REPO_INFO_BACKEND_NAME",
                wire::BACKEND_NAME,
            ),
            op_store_name: test_repo_info_text(
                "TANDEM_TEST_REPO_INFO_OP_STORE_NAME",
                wire::OP_STORE_NAME,
            ),
            commit_id_length: info.commit_id_length,
            change_id_length: info.change_id_length,
            root_commit_id: info.root_commit_id,
            root_change_id: info.root_change_id,
            empty_tree_id: info.empty_tree_id,
            root_operation_id: info.root_operation_id,
            capabilities: test_repo_info_capabilities(),
        }
    }

    pub(crate) fn claim_writer_role_sync(
        &self,
        workspace_id: &str,
        holder: &str,
        ttl: Duration,
    ) -> Result<writer::WriterRole, writer::WriterConflict> {
        let outcome = self.writer_roles.claim(workspace_id, holder, ttl);
        match &outcome {
            Ok(role) => {
                tracing::info!(workspace_id = %role.workspace_id, holder = %role.holder, expires_in_seconds = role.expires_in.as_secs(), "writer role claimed")
            }
            Err(conflict) => {
                tracing::info!(workspace_id = %conflict.workspace_id, holder = %conflict.holder, "writer role claim refused; another client holds it")
            }
        }
        outcome
    }

    pub(crate) fn update_op_heads_sync(
        &self,
        new_id: Vec<u8>,
        expected_version: u64,
        workspace_id: Option<String>,
        authority: &PublishAuthority,
    ) -> Result<UpdateResult> {
        self.repository
            .update_op_heads_sync(new_id, expected_version, workspace_id, authority)
    }

    pub fn list_tree_sync(
        &self,
        rev: &str,
        path_prefix: Option<&str>,
        sparse_paths: &[String],
    ) -> Result<TreeListResponse> {
        self.repository
            .list_tree_sync(rev, path_prefix, sparse_paths)
    }

    pub fn read_file_sync(&self, rev: &str, path: &str) -> Result<(String, String, bool, Vec<u8>)> {
        self.repository.read_file_sync(rev, path)
    }

    pub fn log_sync(&self, revset: Option<&str>, limit: usize) -> Result<LogResponse> {
        self.repository.log_sync(revset, limit)
    }

    pub fn diff_sync(
        &self,
        from_rev: Option<&str>,
        to_rev: &str,
        path_prefix: Option<&str>,
    ) -> Result<DiffResponse> {
        self.repository.diff_sync(from_rev, to_rev, path_prefix)
    }

    pub fn search_sync(
        &self,
        rev: &str,
        query: &str,
        path_prefix: Option<&str>,
        is_regex: bool,
        limit: usize,
    ) -> Result<SearchResponse> {
        self.repository
            .search_sync(rev, query, path_prefix, is_regex, limit)
    }

    pub fn list_workspaces_sync(&self) -> Result<ListWorkspacesResponse> {
        self.repository.list_workspaces_sync()
    }

    pub fn get_workspace_sync(&self, name: &str) -> Result<WorkspaceSummary> {
        self.repository.get_workspace_sync(name)
    }

    pub fn list_bookmarks_sync(&self) -> Result<ListBookmarksResponse> {
        self.repository.list_bookmarks_sync()
    }

    pub fn snapshot_workspace_sync(
        &self,
        workspace: &str,
        req: &SnapshotRequest,
        authority: &PublishAuthority,
    ) -> Result<SnapshotResponse> {
        self.repository
            .snapshot_workspace_sync(workspace, req, authority)
    }

    pub fn new_workspace_commit_sync(
        &self,
        workspace: &str,
        req: &NewCommitRequest,
        authority: &PublishAuthority,
    ) -> Result<SnapshotResponse> {
        self.repository
            .new_workspace_commit_sync(workspace, req, authority)
    }

    pub fn describe_workspace_sync(
        &self,
        workspace: &str,
        req: &DescribeRequest,
        authority: &PublishAuthority,
    ) -> Result<SnapshotResponse> {
        self.repository
            .describe_workspace_sync(workspace, req, authority)
    }

    pub fn squash_workspace_sync(
        &self,
        workspace: &str,
        req: &SquashRequest,
        authority: &PublishAuthority,
    ) -> Result<SnapshotResponse> {
        self.repository
            .squash_workspace_sync(workspace, req, authority)
    }

    pub fn rebase_workspace_sync(
        &self,
        workspace: &str,
        req: &RebaseRequest,
        authority: &PublishAuthority,
    ) -> Result<SnapshotResponse> {
        self.repository
            .rebase_workspace_sync(workspace, req, authority)
    }

    pub fn set_bookmark_sync(
        &self,
        name: &str,
        rev: &str,
        authority: &PublishAuthority,
    ) -> Result<()> {
        self.repository.set_bookmark_sync(name, rev, authority)
    }

    pub fn delete_bookmark_sync(&self, name: &str, authority: &PublishAuthority) -> Result<()> {
        self.repository.delete_bookmark_sync(name, authority)
    }

    pub fn land_sync(
        &self,
        req: LandRequest,
        authority: &PublishAuthority,
    ) -> Result<LandResponse> {
        let started = std::time::Instant::now();
        let result = self.repository.land_sync(req, authority);
        let outcome = result.as_ref().map_or_else(land_failure, |_| "ok");
        self.repository.metrics().landed(outcome, started.elapsed());
        result
    }

    pub fn report_check_sync(&self, req: ReportCheckRequest, reporter: String) -> Result<CheckRun> {
        self.repository.report_check_sync(req, reporter)
    }

    pub fn list_checks_sync(
        &self,
        change_id: Option<&str>,
        commit_id: Option<&str>,
        rev: Option<&str>,
    ) -> Result<ListChecksResponse> {
        self.repository.list_checks_sync(change_id, commit_id, rev)
    }

    pub fn get_github_mirror_sync(&self) -> Result<GitHubMirrorResponse> {
        Ok(GitHubMirrorResponse {
            app_configured: self.github_app.current().is_some(),
            config: self.repository.get_github_mirror_config_sync()?,
            status: self.repository.get_github_mirror_status_sync()?,
        })
    }

    pub fn set_github_mirror_sync(
        &self,
        req: SetGitHubMirrorRequest,
    ) -> Result<GitHubMirrorResponse> {
        let config = self.repository.set_github_mirror_config_sync(req)?;
        let status = self.repository.get_github_mirror_status_sync()?;
        Ok(GitHubMirrorResponse {
            app_configured: self.github_app.current().is_some(),
            config: Some(config),
            status,
        })
    }

    pub fn delete_github_mirror_sync(&self) -> Result<bool> {
        self.repository.delete_github_mirror_config_sync()
    }

    pub fn notify_mirror_changed(&self) {
        self.mirror_notify.notify_one();
    }

    pub async fn sync_github_mirror(
        self: &Arc<Self>,
        manual: bool,
        force_override: bool,
    ) -> Result<MirrorSyncResponse> {
        let _guard = self.mirror_sync_lock.lock().await;
        let server = Arc::clone(self);
        let (config, previous_status) = tokio::task::spawn_blocking(move || {
            Ok::<_, anyhow::Error>((
                server.repository.get_github_mirror_config_sync()?,
                server.repository.get_github_mirror_status_sync()?,
            ))
        })
        .await
        .map_err(|error| anyhow::anyhow!("mirror state task failed: {error}"))??;

        let Some(config) = config else {
            return Err(anyhow::Error::new(jj_tandem_repository::InvalidRequest(
                "GitHub mirror is not configured".to_string(),
            )));
        };

        let idle_status = || MirrorSyncStatus {
            state: MirrorSyncState::Idle,
            last_attempt_at: None,
            last_success_at: None,
            last_error: None,
            pushed_refs: BTreeMap::new(),
        };

        if !manual && !config.enabled {
            let status = previous_status.unwrap_or_else(idle_status);
            return Ok(MirrorSyncResponse {
                pushed_refs: status.pushed_refs.clone(),
                skipped: true,
                status,
            });
        }

        let Some(github_app) = self.github_app.current() else {
            return Err(anyhow::Error::new(jj_tandem_repository::InvalidRequest(
                "GitHub App credentials are not configured on this server".to_string(),
            )));
        };

        let server = Arc::clone(self);
        let bookmarks = config.bookmarks.clone();
        let refs = tokio::task::spawn_blocking(move || {
            server.repository.resolve_mirror_bookmarks_sync(&bookmarks)
        })
        .await
        .map_err(|error| anyhow::anyhow!("mirror bookmark resolve task failed: {error}"))??;

        if refs.is_empty() {
            let status = previous_status.unwrap_or_else(idle_status);
            return Ok(MirrorSyncResponse {
                pushed_refs: BTreeMap::new(),
                skipped: true,
                status,
            });
        }

        if !force_override {
            if let Some(prev) = previous_status.as_ref() {
                if prev.state == MirrorSyncState::Synced && prev.pushed_refs == refs {
                    return Ok(MirrorSyncResponse {
                        pushed_refs: refs,
                        skipped: true,
                        status: prev.clone(),
                    });
                }
            }
        }

        let server = Arc::clone(self);
        let refs_for_materialize = refs.clone();
        let (temp_dir, git_dir) = tokio::task::spawn_blocking(move || {
            server
                .repository
                .materialize_mirror_git_repo_sync(&refs_for_materialize)
        })
        .await
        .map_err(|error| anyhow::anyhow!("mirror materialization task failed: {error}"))??;

        let attempt_at = github_mirror::now_unix_secs();
        let force_push = config.force || force_override;
        let push_result: Result<()> = async {
            let installation_id = github_app
                .resolve_installation_id(&config.owner, &config.repo, config.installation_id)
                .await?;
            let token = github_app
                .installation_token(&config.owner, &config.repo, installation_id)
                .await?;
            let app = Arc::clone(&github_app);
            let owner = config.owner.clone();
            let repo = config.repo.clone();
            let refs_for_push = refs.clone();
            let git_dir_for_push = git_dir.clone();
            tokio::task::spawn_blocking(move || {
                app.push_refs_sync(
                    &git_dir_for_push,
                    &owner,
                    &repo,
                    &refs_for_push,
                    &token,
                    force_push,
                )
            })
            .await
            .map_err(|error| anyhow::anyhow!("mirror push task failed: {error}"))?
        }
        .await;
        drop(temp_dir);

        match push_result {
            Ok(()) => {
                let status = MirrorSyncStatus {
                    state: MirrorSyncState::Synced,
                    last_attempt_at: Some(attempt_at),
                    last_success_at: Some(attempt_at),
                    last_error: None,
                    pushed_refs: refs.clone(),
                };
                let server = Arc::clone(self);
                let status_to_store = status.clone();
                tokio::task::spawn_blocking(move || {
                    server
                        .repository
                        .record_github_mirror_status_sync(&status_to_store)
                })
                .await
                .map_err(|error| anyhow::anyhow!("mirror status write task failed: {error}"))??;
                Ok(MirrorSyncResponse {
                    pushed_refs: refs,
                    skipped: false,
                    status,
                })
            }
            Err(error) => {
                let status = MirrorSyncStatus {
                    state: MirrorSyncState::Error,
                    last_attempt_at: Some(attempt_at),
                    last_success_at: previous_status.as_ref().and_then(|s| s.last_success_at),
                    last_error: Some(format!("{error:#}")),
                    pushed_refs: previous_status.map(|s| s.pushed_refs).unwrap_or_default(),
                };
                let server = Arc::clone(self);
                if let Err(record_err) = tokio::task::spawn_blocking(move || {
                    server.repository.record_github_mirror_status_sync(&status)
                })
                .await
                .map_err(|join_err| anyhow::anyhow!("mirror status write task failed: {join_err}"))
                .and_then(|inner| inner)
                {
                    tracing::warn!(error = %record_err, "failed to persist GitHub mirror error status");
                }
                Err(error)
            }
        }
    }

    pub(crate) fn storage_stats_sync(
        &self,
    ) -> Result<jj_tandem_protocol::forge::StorageStatsResponse> {
        self.repository.storage_stats_sync()
    }

    pub(crate) fn compact_sync(
        &self,
        gc: bool,
    ) -> Result<jj_tandem_protocol::forge::CompactResponse> {
        let started = std::time::Instant::now();
        let result = self.repository.compact_sync(gc);
        self.repository.metrics().compacted(
            result.as_ref().ok().map(|response| response.packed_objects),
            started.elapsed(),
        );
        result
    }

    pub fn export_git_bundle_sync(
        &self,
        rev: Option<&str>,
        branch: Option<&str>,
    ) -> Result<Vec<u8>> {
        self.repository.export_git_bundle_sync(rev, branch)
    }

    pub fn needs_background_compaction(&self) -> Result<bool> {
        self.repository.needs_background_compaction()
    }

    /// `actor` is the one compaction handle of this host.
    pub async fn compact_if_due(
        self: &Arc<Self>,
        actor: &ActorMetrics,
    ) -> Result<Option<jj_tandem_protocol::forge::CompactResponse>> {
        let result = async {
            let started = std::time::Instant::now();
            let permit = self.acquire_publish().await?;
            actor.waited(started.elapsed());
            let server = Arc::clone(self);
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                if !server.needs_background_compaction()? {
                    return Ok(None);
                }
                server.compact_sync(true).map(Some)
            })
            .await
            .map_err(|error| anyhow::anyhow!("background compaction task failed: {error}"))?
        }
        .await;
        if result.is_err() {
            actor.failed();
        }
        result
    }
}

/// The bounded name of a landing that did not succeed.
fn land_failure(error: &anyhow::Error) -> &'static str {
    use jj_tandem_repository::{InvalidRequest, LandConflict, ShardConflict};
    if error.is::<LandConflict>() || error.is::<ShardConflict>() {
        "conflict"
    } else if error.is::<ScopeDenied>() {
        "denied"
    } else if error.is::<InvalidRequest>() || error.is::<MalformedId>() || error.is::<NotFound>() {
        "invalid"
    } else {
        "error"
    }
}

const COMPACTION_IDLE: &str = "idle";
const COMPACTION_RUNNING: &str = "running";

/// The background compaction loop, as an actor in the metrics.
fn compaction_actor(metrics: &Metrics) -> ActorMetrics {
    metrics.actor("compaction", &[COMPACTION_IDLE, COMPACTION_RUNNING])
}

// Compatibility test hooks belong to the host, not the repository authority.
fn test_repo_info_u16(var: &str, default: u16) -> u16 {
    std::env::var(var)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default)
}

fn test_repo_info_text(var: &str, default: &'static str) -> String {
    std::env::var(var).unwrap_or_else(|_| default.to_string())
}

fn test_repo_info_capabilities() -> Vec<String> {
    let Ok(raw) = std::env::var("TANDEM_TEST_REPO_INFO_CAPABILITIES") else {
        return [
            wire::RepoCapability::WatchHeads,
            wire::RepoCapability::ObjectStream,
            wire::RepoCapability::HistoryStream,
        ]
        .map(|capability| capability.as_str().to_string())
        .to_vec();
    };
    let mut caps = Vec::new();
    for token in raw.trim().split(',') {
        let Some(capability) = wire::RepoCapability::from_name(token.trim()) else {
            continue;
        };
        let name = capability.as_str().to_string();
        if !caps.contains(&name) {
            caps.push(name);
        }
    }
    caps
}

pub(crate) fn user_settings() -> Result<jj_lib::settings::UserSettings> {
    let config_env = jj_cli::config::ConfigEnv::from_environment();
    let mut config =
        jj_cli::config::config_from_environment(jj_cli::config::default_config_layers());
    config_env
        .reload_user_config(&mut config)
        .context("load jj user config")?;
    let config = config_env
        .resolve_config(&config)
        .context("resolve jj config")?;
    jj_lib::settings::UserSettings::from_config_and_home_dir(config, None)
        .context("create jj settings")
}

#[allow(dead_code)]
pub struct ServeOptions {
    pub listen_addr: String,
    /// A second address with only the monitoring endpoints and no authentication.
    pub ops_listen_addr: Option<String>,
    pub repo_path: String,
    pub log_level: String,
    pub log_format: String,
    pub control_socket: Option<String>,
    pub daemon: bool,
    pub log_file: Option<String>,
    pub bucket: Option<String>,
    pub auth: AuthConfig,
    pub single_repo: bool,
    pub compact_interval_secs: u64,
    pub mirror_interval_secs: u64,
    pub state_dir: Option<PathBuf>,
}

pub async fn run_serve(opts: ServeOptions) -> Result<()> {
    let (log_tx, _) = broadcast::channel::<control::LogEvent>(1024);
    logging::init_tracing(&opts.log_level, &opts.log_format, log_tx.clone())?;
    tracing::info!(
        listen_addr = %opts.listen_addr,
        repo = %opts.repo_path,
        daemon = opts.daemon,
        log_level = %opts.log_level,
        log_format = %opts.log_format,
        bucket = opts.bucket.as_deref().unwrap_or("<repo-local>"),
        single_repo = opts.single_repo,
        "starting tandem server"
    );
    if let Some(path) = opts.log_file.as_deref() {
        tracing::debug!(log_file = %path, "serve log file argument");
    }

    let cache_root = PathBuf::from(&opts.repo_path);
    let state_dir = opts
        .state_dir
        .clone()
        .or_else(|| std::env::var_os("STATE_DIRECTORY").map(PathBuf::from))
        .unwrap_or_else(|| cache_root.join(".tandem-host"));
    let github_slot = Arc::new(github_mirror::GitHubAppSlot::from_env_or_state_dir(
        state_dir,
    )?);
    let github_status = github_slot.status(None);
    if github_status.configured {
        tracing::info!(
            app_id = ?github_status.app_id,
            source = ?github_status.source,
            default_installation_id = ?github_status.default_installation_id,
            "GitHub App mirror integration enabled"
        );
    }
    let mirror_notify = Arc::new(tokio::sync::Notify::new());

    let auth_mode = opts.auth.into_mode();
    let (host, api, bucket_status, single_compactor, forge_compactor) = if opts.single_repo {
        let server = Arc::new(
            Server::new(cache_root, opts.bucket.as_deref(), auth_mode)?
                .with_github_app_slot(Arc::clone(&github_slot))
                .with_mirror_notify(Arc::clone(&mirror_notify)),
        );
        let bucket_status: control::BucketStatus = server.repository.bucket_status().into();
        (
            ops::Host::Single(Arc::clone(&server)),
            http::router(Arc::clone(&server)),
            bucket_status,
            Some(server),
            None,
        )
    } else {
        let bucket_spec = opts
            .bucket
            .clone()
            .unwrap_or_else(|| cache_root.join("bucket").to_string_lossy().into_owned());
        let forge = Arc::new(
            forge::ForgeServer::new(cache_root, bucket_spec.clone(), auth_mode)?
                .with_github_app_slot(Arc::clone(&github_slot))
                .with_mirror_notify(Arc::clone(&mirror_notify)),
        );
        tokio::task::spawn_blocking({
            let forge = Arc::clone(&forge);
            move || forge.recover_interrupted_catalog_states()
        })
        .await
        .context("catalog recovery task failed")??;
        let bucket_status = control::BucketStatus {
            backend: "forge".to_string(),
            location: bucket_spec,
            conditional_put: true,
            materialized: false,
            replayed_heads: 0,
            replayed_entries: 0,
            replay_ms: 0,
        };
        (
            ops::Host::Forge(Arc::clone(&forge)),
            forge::router(Arc::clone(&forge)),
            bucket_status,
            None,
            Some(forge),
        )
    };
    let compaction = compaction_actor(host.metrics());
    let ops = ops::Ops::new(host);
    let router = ops.router(api);
    let single_mirror_server = single_compactor.clone();
    let forge_mirror_server = forge_compactor.clone();

    let listener = tokio::net::TcpListener::bind(&opts.listen_addr)
        .await
        .with_context(|| format!("failed to bind {}", opts.listen_addr))?;
    let local_addr = listener.local_addr()?;
    tracing::info!(listen_addr = %local_addr, "tandem server listening on");
    if let Some(addr) = &opts.ops_listen_addr {
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .with_context(|| format!("failed to bind monitoring address {addr}"))?;
        tracing::info!(
            ops_listen_addr = %listener.local_addr()?,
            "monitoring endpoints listening without authentication"
        );
        // Not drained at shutdown: a probe must be able to see the host stop.
        let endpoints = ops.open_router();
        tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, endpoints).await {
                tracing::error!(%error, "monitoring listener failed");
            }
        });
    }
    // Not awaited at shutdown: a probe has its own thread, so a bucket that does
    // not answer cannot keep the process alive.
    tokio::spawn(ops.watch_bucket());
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::mpsc::channel::<()>(1);
    let control_socket_path = opts.control_socket.clone();
    if let Some(sock_path) = control_socket_path.clone() {
        let state = Arc::new(control::ControlState {
            pid: std::process::id(),
            start_time: std::time::Instant::now(),
            repo: opts.repo_path.clone(),
            listen: local_addr.to_string(),
            shutdown_tx: shutdown_tx.clone(),
            log_tx,
            bucket: bucket_status,
        });
        tokio::spawn(async move {
            if let Err(error) = control::run_control_socket(sock_path.clone(), state).await {
                tracing::error!(socket_path = %sock_path, %error, "control socket error");
            }
        });
    }
    let (signal_tx, mut signal_rx) = tokio::sync::mpsc::channel::<()>(2);
    let signal_tx_task = signal_tx.clone();
    tokio::spawn(async move {
        let mut interrupt =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
                .expect("SIGINT handler");
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("SIGTERM handler");
        let mut first = true;
        loop {
            tokio::select! { _ = interrupt.recv() => {}, _ = terminate.recv() => {} }
            if first {
                first = false;
                tracing::warn!("signal received, shutting down gracefully");
                let _ = signal_tx_task.send(()).await;
            } else {
                tracing::error!("second signal received, forcing shutdown");
                std::process::exit(0);
            }
        }
    });
    let (compact_stop_tx, mut compact_stop_rx) = tokio::sync::watch::channel(false);
    let compact_task = if opts.compact_interval_secs > 0 {
        let interval_secs = opts.compact_interval_secs;
        tracing::info!(interval_secs, "starting background compaction loop");
        Some(tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(interval_secs));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            interval.tick().await;
            loop {
                compaction.set_state(COMPACTION_IDLE);
                tokio::select! {
                    _ = interval.tick() => {
                        compaction.set_state(COMPACTION_RUNNING);
                        if let Some(forge) = &forge_compactor {
                            let compacted = forge.compact_due_repos(&compaction).await;
                            tracing::debug!(compacted, "background forge compaction tick complete");
                        } else if let Some(server) = &single_compactor {
                            match server.compact_if_due(&compaction).await {
                                Ok(Some(stats)) => {
                                    tracing::info!(
                                        checkpoint_id = %stats.checkpoint_id,
                                        packed_objects = stats.packed_objects,
                                        swept_wal_entries = stats.swept_wal_entries,
                                        "background compaction completed"
                                    );
                                }
                                Ok(None) => {
                                    tracing::debug!("background compaction skipped; repository is up to date");
                                }
                                Err(error) => {
                                    tracing::warn!(%error, "background compaction failed");
                                }
                            }
                        }
                    }
                    changed = compact_stop_rx.changed() => {
                        if changed.is_err() || *compact_stop_rx.borrow() {
                            break;
                        }
                    }
                }
            }
        }))
    } else {
        None
    };
    let (mirror_stop_tx, mut mirror_stop_rx) = tokio::sync::watch::channel(false);
    let mirror_task = if opts.mirror_interval_secs > 0 {
        let interval_secs = opts.mirror_interval_secs;
        let notify = Arc::clone(&mirror_notify);
        let github_slot = Arc::clone(&github_slot);
        tracing::info!(interval_secs, "starting background GitHub mirror loop");
        Some(tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(interval_secs));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            interval.tick().await;
            loop {
                tokio::select! {
                    _ = interval.tick() => {}
                    _ = notify.notified() => {
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                            changed = mirror_stop_rx.changed() => {
                                if changed.is_err() || *mirror_stop_rx.borrow() {
                                    break;
                                }
                            }
                        }
                    }
                    changed = mirror_stop_rx.changed() => {
                        if changed.is_err() || *mirror_stop_rx.borrow() {
                            break;
                        }
                    }
                }
                if *mirror_stop_rx.borrow() {
                    break;
                }
                if github_slot.current().is_none() {
                    continue;
                }
                if let Some(forge) = &forge_mirror_server {
                    let synced = forge.sync_due_mirrors().await;
                    tracing::debug!(synced, "background forge mirror tick complete");
                } else if let Some(server) = &single_mirror_server {
                    match server.sync_github_mirror(false, false).await {
                        Ok(response) => {
                            if !response.skipped {
                                tracing::info!(
                                    refs = response.pushed_refs.len(),
                                    "background GitHub mirror sync completed"
                                );
                            }
                        }
                        Err(error)
                            if error
                                .downcast_ref::<jj_tandem_repository::InvalidRequest>()
                                .is_some() =>
                        {
                            tracing::debug!(%error, "background GitHub mirror sync skipped");
                        }
                        Err(error) => {
                            tracing::warn!(%error, "background GitHub mirror sync failed");
                        }
                    }
                }
            }
        }))
    } else {
        None
    };
    let (drain_tx, drain_rx) = tokio::sync::oneshot::channel();
    let serve = tokio::spawn(std::future::IntoFuture::into_future(
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = drain_rx.await;
        }),
    ));
    tokio::select! {
        _ = signal_rx.recv() => tracing::info!("signal received, draining connections"),
        _ = shutdown_rx.recv() => tracing::info!("shutdown requested via control socket, draining connections"),
    }
    let _ = compact_stop_tx.send(true);
    let _ = mirror_stop_tx.send(true);
    let _ = drain_tx.send(());
    if let Some(task) = compact_task {
        match tokio::time::timeout(Duration::from_secs(5), task).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "background compaction task failed"),
            Err(_) => tracing::warn!("background compaction shutdown timeout reached"),
        }
    }
    if let Some(task) = mirror_task {
        match tokio::time::timeout(Duration::from_secs(5), task).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "background GitHub mirror task failed"),
            Err(_) => tracing::warn!("background GitHub mirror shutdown timeout reached"),
        }
    }
    match tokio::time::timeout(Duration::from_secs(5), serve).await {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(error))) => tracing::error!(%error, "http server error"),
        Ok(Err(error)) => tracing::error!(%error, "http server task failed"),
        Err(_) => tracing::warn!("drain timeout reached"),
    }
    if let Some(path) = control_socket_path {
        if let Err(error) = std::fs::remove_file(&path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(socket_path = %path, %error, "failed to remove control socket");
            }
        }
    }
    tracing::info!("tandem server stopped");
    Ok(())
}

impl From<jj_tandem_repository::BucketStatus> for control::BucketStatus {
    fn from(value: jj_tandem_repository::BucketStatus) -> Self {
        Self {
            backend: value.backend,
            location: value.location,
            conditional_put: value.conditional_put,
            materialized: value.materialized,
            replayed_heads: value.replayed_heads,
            replayed_entries: value.replayed_entries,
            replay_ms: value.replay_ms,
        }
    }
}

#[cfg(test)]
mod admission_tests {
    use super::*;

    fn admission_on(host: Arc<tokio::sync::Semaphore>) -> PublishAdmission {
        PublishAdmission::new(host, Metrics::default().publisher("test"))
    }

    fn test_admission() -> PublishAdmission {
        admission_on(Arc::new(tokio::sync::Semaphore::new(MAX_ACTIVE_PUBLISHES)))
    }

    /// An admission, and a reader of its `tandem_publish_*` series.
    fn measured_admission(
        host: Arc<tokio::sync::Semaphore>,
    ) -> (Arc<PublishAdmission>, impl Fn(&str) -> f64) {
        let metrics = Metrics::default();
        let admission = Arc::new(PublishAdmission::new(host, metrics.publisher("app")));
        let series = move |name: &str| {
            let prefix = format!("tandem_publish_{name}{{repository=\"app\"}} ");
            let page = metrics.render(HostSample::default());
            page.lines()
                .find_map(|line| line.strip_prefix(&prefix)?.parse().ok())
                .unwrap_or_else(|| panic!("no {name} in {page}"))
        };
        (admission, series)
    }

    #[tokio::test]
    async fn decoded_body_admission_is_bounded_to_four() {
        let admission = Arc::new(tokio::sync::Semaphore::new(MAX_DECODED_BODIES));
        let held: Vec<_> = (0..MAX_DECODED_BODIES)
            .map(|_| admission.clone().try_acquire_owned().unwrap())
            .collect();
        assert!(admission.clone().try_acquire_owned().is_err());
        drop(held);
        assert!(admission.try_acquire_owned().is_ok());
    }

    #[test]
    fn a_failed_landing_has_a_bounded_name() {
        use jj_tandem_repository::{InvalidRequest, LandConflict, ShardConflict};
        let conflict = LandConflict {
            message: "x".into(),
            conflicted_paths: vec!["private/path".into()],
        };
        let stale = ShardConflict {
            workspace: "w".into(),
            expected: 1,
            actual: 2,
        };
        for (error, expected) in [
            (anyhow::Error::new(conflict), "conflict"),
            (anyhow::Error::new(stale), "conflict"),
            (anyhow::Error::new(ScopeDenied("x".into())), "denied"),
            (anyhow::Error::new(InvalidRequest("x".into())), "invalid"),
            (anyhow::Error::new(MalformedId("x".into())), "invalid"),
            (anyhow::Error::new(NotFound("x".into())), "invalid"),
            (anyhow::anyhow!("disk"), "error"),
            (
                anyhow::Error::new(ScopeDenied("x".into())).context("while landing"),
                "denied",
            ),
        ] {
            assert_eq!(land_failure(&error), expected, "{error:#}");
        }
    }

    #[tokio::test]
    async fn publish_queue_refuses_the_ninth_waiter_and_recovers() {
        let host = Arc::new(tokio::sync::Semaphore::new(MAX_ACTIVE_PUBLISHES));
        let (admission, series) = measured_admission(host);
        let active = admission.acquire().await.unwrap();
        assert_eq!((series("active"), series("queued")), (1.0, 0.0));
        let mut waiters = Vec::new();
        for _ in 0..MAX_QUEUED_PUBLISHES_PER_REPOSITORY {
            let admission = admission.clone();
            waiters.push(tokio::spawn(async move { admission.acquire().await }));
        }
        tokio::time::timeout(Duration::from_secs(1), async {
            while admission.queued.load(Ordering::Acquire) != MAX_QUEUED_PUBLISHES_PER_REPOSITORY {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("all eight waiters should enter the bounded queue");
        assert!(admission
            .acquire()
            .await
            .unwrap_err()
            .to_string()
            .contains("queue is full"));
        assert_eq!((series("active"), series("queued")), (1.0, 8.0));
        assert_eq!(series("hold_seconds_count"), 0.0);
        drop(active);
        for waiter in waiters {
            drop(waiter.await.unwrap().unwrap());
        }
        assert_eq!(admission.queued.load(Ordering::Acquire), 0);
        drop(admission.acquire().await.unwrap());
        assert_eq!((series("active"), series("queued")), (0.0, 0.0));
        // The first, the eight that waited, and the last one.
        for name in ["wait", "hold"] {
            assert_eq!(series(&format!("{name}_seconds_count")), 10.0);
            assert!(series(&format!("{name}_seconds_sum")) > 0.0);
        }
    }

    #[tokio::test]
    async fn cancelled_publish_waiters_release_queue_capacity() {
        let host = Arc::new(tokio::sync::Semaphore::new(MAX_ACTIVE_PUBLISHES));
        let (admission, series) = measured_admission(host);
        let active = admission.acquire().await.unwrap();
        assert_eq!((series("active"), series("queued")), (1.0, 0.0));
        let mut waiters = Vec::new();
        for _ in 0..MAX_QUEUED_PUBLISHES_PER_REPOSITORY {
            let admission = admission.clone();
            waiters.push(tokio::spawn(async move { admission.acquire().await }));
        }
        tokio::time::timeout(Duration::from_secs(1), async {
            while admission.queued.load(Ordering::Acquire) != MAX_QUEUED_PUBLISHES_PER_REPOSITORY {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        for waiter in waiters {
            waiter.abort();
            let _ = waiter.await;
        }
        assert_eq!(admission.queued.load(Ordering::Acquire), 0);
        // A caller that disconnects while it waits is not queued any more.
        assert_eq!(series("queued"), 0.0);
        drop(active);
        drop(admission.acquire().await.unwrap());
    }

    #[tokio::test]
    async fn cancelled_handler_does_not_release_an_active_publish() {
        let admission = Arc::new(test_admission());
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let task_admission = admission.clone();
        let handler = tokio::spawn(async move {
            let permit = task_admission.acquire().await.unwrap();
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            })
            .await
            .unwrap();
        });
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                match entered_rx.try_recv() {
                    Ok(()) => break,
                    Err(std::sync::mpsc::TryRecvError::Empty) => tokio::task::yield_now().await,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        panic!("blocking publish ended before entering")
                    }
                }
            }
        })
        .await
        .unwrap();
        handler.abort();
        let _ = handler.await;
        assert!(admission.repository.clone().try_acquire_owned().is_err());
        release_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(1), admission.acquire())
            .await
            .expect("finished blocking work must return admission")
            .unwrap();
    }

    #[tokio::test]
    async fn one_slow_repository_leaves_publish_capacity_for_another() {
        let host = Arc::new(tokio::sync::Semaphore::new(MAX_ACTIVE_PUBLISHES));
        let slow = admission_on(host.clone());
        let unrelated = admission_on(host);
        let _held = slow.acquire().await.unwrap();
        let other = tokio::time::timeout(Duration::from_secs(1), unrelated.acquire())
            .await
            .expect("an unrelated repository should not wait for the slow one")
            .unwrap();
        assert_eq!(other.queue_depth, 0);
    }

    #[tokio::test]
    async fn a_publish_that_waits_for_the_host_is_queued_and_not_active() {
        let host = Arc::new(tokio::sync::Semaphore::new(1));
        let (admission, series) = measured_admission(Arc::clone(&host));
        let busy = host.acquire_owned().await.unwrap();
        let waiter = tokio::spawn({
            let admission = Arc::clone(&admission);
            async move { admission.acquire().await }
        });
        while admission.repository.available_permits() != 0 {
            tokio::task::yield_now().await;
        }
        assert_eq!((series("active"), series("queued")), (0.0, 1.0));
        drop(busy);
        let permit = waiter.await.unwrap().unwrap();
        assert_eq!((series("active"), series("queued")), (1.0, 0.0));
        drop(permit);
    }
}
