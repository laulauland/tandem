//! Network host around the headless Tandem repository authority.

pub mod auth;
mod catalog;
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
mod rebuild;
pub mod site;
mod streaming;
pub mod tailscale;
mod writer;

pub use auth::{AuthConfig, AuthMode, Authority};
pub use http::router;
pub use process::{resolve_control_socket, start_background, stop_background, StartedServer};

use std::collections::BTreeMap;
use std::path::PathBuf;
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
    Caller, Directory, HostResources, Lag, MalformedId, Mirror, NotFound, PublishAuthority,
    Repository, ScopeDenied, UpdateResult,
};
use jj_tandem_storage::metrics::{ActorMetrics, HostSample, Metrics, RepositoriesBehind};
use tokio::sync::broadcast;

pub struct Server {
    repository: Arc<Repository>,
    auth_mode: AuthMode,
    writer_roles: Arc<writer::WriterRoles>,
    body_admission: BodyAdmission,
    /// All publishes of this repository together read one of the largest bodies
    /// at a time, so that its saves cannot take all of `repository_bodies`.
    publish_bodies: Arc<tokio::sync::Semaphore>,
    /// All bodies of this repository together take two thirds of the host
    /// budget. Its requests can wait for a lock with their body in memory, or
    /// send slowly, and the other repositories go on.
    repository_bodies: Arc<tokio::sync::Semaphore>,
    /// Writer claims have their own place, because they must not expire behind
    /// large uploads.
    writer_body: Arc<tokio::sync::Semaphore>,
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

/// Memory for the request bodies that one host holds decoded, in units of
/// [`BODY_UNIT`]. Three of the largest fit.
const BODY_UNITS: usize = 3 * LARGEST_BODY as usize;
const REPOSITORY_BODY_UNITS: usize = 2 * LARGEST_BODY as usize;
const LARGEST_BODY: u32 = (wire::MAX_REQUEST_BODY_BYTES / BODY_UNIT) as u32;
/// A small body costs one unit, for the work that it makes. So at most 384
/// requests with a body run at once. A publish gives its units back before it
/// waits for its group, and holds a place of the host instead.
const BODY_UNIT: usize = 512 * 1024;

/// The threads for blocking work: one for each waiting publish and each request
/// with a body, and as many as the runtime has by default for the reads.
pub const BLOCKING_THREADS: usize = jj_tandem_repository::PUBLISH_PLACES + BODY_UNITS + 512;

/// What all repositories of one host share to hold request bodies.
#[derive(Clone)]
pub(crate) struct BodyAdmission {
    bodies: Arc<tokio::sync::Semaphore>,
}

impl Default for BodyAdmission {
    fn default() -> Self {
        Self {
            bodies: Arc::new(tokio::sync::Semaphore::new(BODY_UNITS)),
        }
    }
}

/// The units for a body with this `Content-Length`. Without one it can be as
/// large as the limit.
fn body_units(length: Option<u64>) -> u32 {
    let units = length.map(|bytes| bytes.div_ceil(BODY_UNIT as u64));
    let units = units.and_then(|units| u32::try_from(units).ok());
    units.unwrap_or(LARGEST_BODY).clamp(1, LARGEST_BODY)
}

/// What a request with a body does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BodyUse {
    WriterControl,
    Publish,
    Other,
}

/// The memory that one request may use for its body.
type BodyPermits = Vec<tokio::sync::OwnedSemaphorePermit>;

impl Server {
    pub fn new(repo: PathBuf, bucket: Option<&str>, auth_mode: AuthMode) -> Result<Self> {
        let faults = jj_tandem_repository::FaultPoints::from_environment();
        Self::new_with_faults_for_test(repo, bucket, auth_mode, faults)
    }

    pub(crate) fn new_with_faults_and_budget(
        repo: PathBuf,
        bucket: Option<&str>,
        auth_mode: AuthMode,
        faults: Arc<jj_tandem_repository::FaultPoints>,
        staging_budget: Arc<jj_tandem_repository::StagingBudget>,
        body_admission: BodyAdmission,
    ) -> Result<Self> {
        let settings = user_settings()?;
        let host = HostResources {
            staging_budget,
            ..HostResources::new(Directory::Workspace)
        };
        Ok(Self::from_repository_with_admission(
            Repository::new_with_faults_and_budget(&settings, repo, bucket, faults, host)?,
            SINGLE_REPOSITORY,
            auth_mode,
            body_admission,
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
            BodyAdmission::default(),
        )
    }

    pub fn from_repository(repository: Repository, auth_mode: AuthMode) -> Self {
        Self::from_repository_with_admission(
            repository,
            SINGLE_REPOSITORY,
            auth_mode,
            BodyAdmission::default(),
        )
    }

    /// `name` labels the publish metrics.
    pub(crate) fn from_repository_with_admission(
        repository: Repository,
        name: &str,
        auth_mode: AuthMode,
        body_admission: BodyAdmission,
    ) -> Self {
        let stream_admission = streaming::Admission::new(repository.metrics());
        Self {
            repository: Arc::new(repository.with_name(name)),
            auth_mode,
            writer_roles: Arc::default(),
            body_admission,
            publish_bodies: Arc::new(tokio::sync::Semaphore::new(LARGEST_BODY as usize)),
            repository_bodies: Arc::new(tokio::sync::Semaphore::new(REPOSITORY_BODY_UNITS)),
            writer_body: Arc::new(tokio::sync::Semaphore::new(1)),
            stream_admission,
            github_app: Arc::new(github_mirror::GitHubAppSlot::empty(PathBuf::new())),
            mirror_notify: Arc::new(tokio::sync::Notify::new()),
            mirror_sync_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// Wait for the memory for a body. The caller must not read it before.
    pub(crate) async fn admit_body(
        &self,
        body_use: BodyUse,
        length: Option<u64>,
    ) -> Result<BodyPermits> {
        let host = &self.body_admission.bodies;
        let of_repository = &self.repository_bodies;
        // The limits of the repository first: who waits for them must hold
        // nothing of the host.
        let (semaphores, units) = match body_use {
            BodyUse::WriterControl => (vec![&self.writer_body], 1),
            BodyUse::Publish => (
                vec![&self.publish_bodies, of_repository, host],
                body_units(length),
            ),
            BodyUse::Other => (vec![of_repository, host], body_units(length)),
        };
        let started = std::time::Instant::now();
        let mut permits = Vec::with_capacity(semaphores.len());
        for semaphore in semaphores {
            let permit = semaphore.clone().acquire_many_owned(units).await;
            permits.push(permit.context("request body admission closed")?);
        }
        self.repository.metrics().body_waited(started.elapsed());
        Ok(permits)
    }

    pub(crate) fn sample(&self, ready: bool) -> HostSample {
        let staging = self.repository.staging_budget();
        let mut repositories_behind = RepositoriesBehind::default();
        count_lag(&mut repositories_behind, self.repository.lag());
        let uncompacted = self.repository.compaction_tail();
        HostSample {
            ready,
            resident_engines: 1,
            resident_engines_limit: 1,
            staged_bytes: staging.used(),
            staged_bytes_limit: staging.limit(),
            cache_used_bytes: self.repository.cache_used_bytes(),
            damaged_caches: 0,
            repositories_behind,
            uncompacted_entries: uncompacted.entries,
            uncompacted_bytes: uncompacted.bytes,
        }
    }

    pub(crate) fn with_writer_roles(mut self, writer_roles: Arc<writer::WriterRoles>) -> Self {
        self.writer_roles = writer_roles;
        self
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
        caller: Caller,
    ) -> Result<UpdateResult> {
        self.repository
            .update_op_heads_sync(new_id, expected_version, workspace_id, caller)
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
        caller: impl Into<Caller>,
    ) -> Result<()> {
        self.repository.set_bookmark_sync(name, rev, caller)
    }

    pub fn delete_bookmark_sync(&self, name: &str, caller: impl Into<Caller>) -> Result<()> {
        self.repository.delete_bookmark_sync(name, caller)
    }

    pub fn land_sync(&self, req: LandRequest, caller: impl Into<Caller>) -> Result<LandResponse> {
        let started = std::time::Instant::now();
        let result = self.repository.land_sync(req, caller);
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
        Ok(self.mirror_response(self.repository.get_github_mirror_sync()?))
    }

    pub fn set_github_mirror_sync(
        &self,
        req: SetGitHubMirrorRequest,
    ) -> Result<GitHubMirrorResponse> {
        Ok(self.mirror_response(self.repository.set_github_mirror_config_sync(req)?))
    }

    fn mirror_response(&self, mirror: Mirror) -> GitHubMirrorResponse {
        GitHubMirrorResponse {
            app_configured: self.github_app.current().is_some(),
            config: mirror.config,
            status: mirror.status,
        }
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
        let mirror =
            tokio::task::spawn_blocking(move || server.repository.get_github_mirror_sync())
                .await
                .map_err(|error| anyhow::anyhow!("mirror state task failed: {error}"))??;
        let previous_status = mirror.status;
        let Some(config) = mirror.config else {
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
                        .record_github_mirror_status_sync(&config, &status_to_store)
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
                    server
                        .repository
                        .record_github_mirror_status_sync(&config, &status)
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
        let server = Arc::clone(self);
        let result = tokio::task::spawn_blocking(move || {
            if !server.needs_background_compaction()? {
                return Ok(None);
            }
            server.compact_sync(true).map(Some)
        })
        .await
        .unwrap_or_else(|error| {
            Err(anyhow::anyhow!(
                "background compaction task failed: {error}"
            ))
        });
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

/// 16 random bytes, for a name that nobody else has.
pub(crate) fn random_id() -> Result<String> {
    use ring::rand::{SecureRandom as _, SystemRandom};
    let mut bytes = [0; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("generate a random id failed"))?;
    Ok(jj_tandem_protocol::hex::to_hex(&bytes))
}

/// Tandem does not start on a bucket without conditional writes, because it can
/// lose acknowledged data there.
async fn check_bucket(spec: String) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        let bucket = jj_tandem_storage::open(&spec, &Metrics::default())
            .with_context(|| format!("open bucket {spec}"))?;
        jj_tandem_storage::check_conditional_writes(bucket.as_ref(), &random_id()?)
            .with_context(|| format!("check bucket {}", bucket.describe()))
    })
    .await
    .context("bucket check task failed")?
}

/// Give the server a chance to note a clean stop, with [`StoppedServer`].
pub async fn run_serve(opts: ServeOptions) -> Result<StoppedServer> {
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
    if !opts.single_repo {
        jj_tandem_storage::hold_cache_root(&cache_root)?;
    }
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
        // Without this option, the bucket is a directory that only we use.
        if let Some(bucket) = opts.bucket.clone() {
            check_bucket(bucket).await?;
        }
        let server = Arc::new(
            Server::new(cache_root.clone(), opts.bucket.as_deref(), auth_mode)?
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
        check_bucket(bucket_spec.clone()).await?;
        let forge = Arc::new(
            forge::ForgeServer::new(cache_root.clone(), bucket_spec.clone(), auth_mode)?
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
    let compaction_due = host.compaction_due();
    let ops = ops::Ops::new(host);
    let stopped = StoppedServer {
        cache_root,
        repair: ops.repair(),
    };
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
                // One loop for both, so one compaction at a time on this host.
                // What comes due during a pass gets the next one.
                let is_timer = tokio::select! {
                    _ = compaction_due.notified() => false,
                    _ = interval.tick() => true,
                    changed = compact_stop_rx.changed() => {
                        if changed.is_err() || *compact_stop_rx.borrow() {
                            break;
                        }
                        continue;
                    }
                };
                compaction.set_state(COMPACTION_RUNNING);
                if let Some(forge) = &forge_compactor {
                    let compacted = if is_timer {
                        forge.compact_due_repos(&compaction).await
                    } else {
                        forge.compact_long_tails(&compaction).await
                    };
                    tracing::debug!(compacted, is_timer, "background compaction pass complete");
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
                            tracing::debug!(
                                "background compaction skipped; repository is up to date"
                            );
                        }
                        Err(error) => {
                            tracing::warn!(%error, "background compaction failed");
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
    Ok(stopped)
}

/// A server that answers no requests any more.
#[must_use]
pub struct StoppedServer {
    cache_root: PathBuf,
    /// Held by a repair, which has a thread of its own.
    repair: Arc<tokio::sync::Mutex<String>>,
}

impl StoppedServer {
    /// Let the next server trust the local caches also after a restart of the
    /// system. Call this only when the runtime of the server is gone: a request
    /// whose client left can still write to a cache until then.
    pub fn note_clean_stop(self) {
        let Ok(_no_repair) = self.repair.try_lock() else {
            tracing::warn!(
                "a repair still writes to a local cache; \
                 the next server builds the caches again after a restart of the system"
            );
            return;
        };
        let caches: Vec<_> = rebuild::entries(&self.cache_root.join("repos"))
            .map(|cache| cache.path())
            .collect();
        match jj_tandem_storage::mark_clean_stop(&self.cache_root, &caches) {
            Ok(caches) => tracing::info!(caches, "local caches are complete on the disk"),
            Err(error) => tracing::warn!(
                error = format!("{error:#}"),
                "local caches are possibly not complete on the disk; \
                 the next server builds them again after a restart of the system"
            ),
        }
    }
}

impl From<jj_tandem_repository::BucketStatus> for control::BucketStatus {
    fn from(value: jj_tandem_repository::BucketStatus) -> Self {
        Self {
            backend: value.backend,
            location: value.location,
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

    #[test]
    fn a_body_costs_what_it_can_take() {
        let unit = BODY_UNIT as u64;
        let largest = wire::MAX_REQUEST_BODY_BYTES as u64;
        for (length, units) in [
            (Some(0), 1),
            (Some(1), 1),
            (Some(unit), 1),
            (Some(unit + 1), 2),
            (Some(largest), LARGEST_BODY),
            (Some(u64::MAX), LARGEST_BODY),
            (None, LARGEST_BODY),
        ] {
            assert_eq!(body_units(length), units, "{length:?}");
        }
    }

    #[tokio::test]
    async fn a_repository_leaves_one_of_the_largest_bodies_to_the_others() {
        let host = BodyAdmission::default();
        let directory = tempfile::tempdir().unwrap();
        let [first, other] = ["first", "other"].map(|name| {
            Server::new_with_faults_and_budget(
                directory.path().join(name),
                None,
                AuthMode::None,
                jj_tandem_repository::FaultPoints::inert(),
                Arc::new(jj_tandem_repository::StagingBudget::default()),
                host.clone(),
            )
            .unwrap()
        });
        for held_by_first in [
            [BodyUse::Other, BodyUse::Other],
            [BodyUse::Publish, BodyUse::Other],
        ] {
            let mut held = Vec::new();
            for body_use in held_by_first {
                held.push(first.admit_body(body_use, None).await.unwrap());
            }
            held.push(
                first
                    .admit_body(BodyUse::WriterControl, None)
                    .await
                    .unwrap(),
            );
            for body_use in [BodyUse::Publish, BodyUse::Other, BodyUse::WriterControl] {
                let mut one_more = std::pin::pin!(first.admit_body(body_use, None));
                assert!(futures::poll!(one_more.as_mut()).is_pending());
            }
            for body_use in [BodyUse::Publish, BodyUse::WriterControl] {
                let mut beside = std::pin::pin!(other.admit_body(body_use, None));
                match futures::poll!(beside.as_mut()) {
                    std::task::Poll::Ready(permits) => held.push(permits.unwrap()),
                    std::task::Poll::Pending => panic!("the other repository waits"),
                }
            }
            assert_eq!(host.bodies.available_permits(), 0);
            drop(held);
            assert_eq!(host.bodies.available_permits(), BODY_UNITS);
        }
    }

    /// The saves of a repository then still go on.
    #[tokio::test]
    async fn the_publishes_of_a_repository_read_one_of_the_largest_bodies_at_a_time() {
        let directory = tempfile::tempdir().unwrap();
        let server = Server::new(directory.path().to_path_buf(), None, AuthMode::None).unwrap();
        let _publish = server.admit_body(BodyUse::Publish, None).await.unwrap();
        let mut next = std::pin::pin!(server.admit_body(BodyUse::Publish, None));
        assert!(futures::poll!(next.as_mut()).is_pending());
        let mut save = std::pin::pin!(server.admit_body(BodyUse::Other, None));
        assert!(futures::poll!(save.as_mut()).is_ready());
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
}
