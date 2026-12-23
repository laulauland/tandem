//! Headless repository authority over a disposable jj+git materialization.
//!
//! The server stores objects through jj's Git backend so that `jj git push`
//! on the server repo just works. Operations and views are stored in the
//! standard jj op_store directory. Op heads are managed through jj-lib's
//! op-heads store; `.jj/repo/tandem/heads.json` stores tandem metadata only
//! (CAS version + workspace head attribution).
//!
//! This file holds the state, the object and operation stores, and the update
//! of the heads. Siblings hold the rest: `heads` reads the heads, `bucket` is
//! the durability half — WAL entries, the index object, and the recovery
//! that replays them — `repair` puts back a workspace a merge
//! settled on an interrupted clone's placeholder, `closure` decides which
//! objects a publish has to write and `restorable` writes them, `intent`
//! publishes the operations the server makes itself, `land` is one of them, and `authority`
//! enforces publish scope using the caller's already-authenticated identity.

mod prepared;
mod publish;
pub use prepared::PreparedPublishError;
mod authority;
mod bucket;
mod checkpoint;
mod checks;
mod closure;
mod commit_metadata;
mod compaction;
mod compaction_delta;
mod compaction_turns;
pub mod compat_v0_5;
#[cfg(test)]
mod durability_tests;
mod faults;
mod forge_api;
mod git_bundle;
mod group;
mod heads;
pub mod history_transfer;
mod index_segment;
mod index_store;
mod intent;
#[cfg(test)]
mod intent_tests;
mod land;
mod lane;
mod mirror;
pub mod object_transfer;
mod parallel;
mod places;
mod record;
mod repair;
mod restorable;
mod scope;
mod shards;
mod shared_index;
pub mod storage_v2;
mod trees;

pub use faults::{CrashWindow, FaultPoints};
pub use forge_api::WorkspaceShard;
pub use publish::Lag;
pub use scope::ScopeDenied;

use anyhow::{anyhow, bail, Context, Result};
use futures::io::Cursor;
use jj_lib::backend::{CommitId, TreeId};
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::OperationId;
use jj_lib::ref_name::WorkspaceName;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPath;
use prost::Message as _;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use tokio::sync::broadcast;

use group::{Draft, Turn};
pub use lane::Peer;
pub use places::{PublishPlace, PublishPlaces, PUBLISH_PLACES};

pub use self::bucket::StagingBudget;
use jj_tandem_jj::git_object::{self, Kind};
pub use jj_tandem_jj::protos;
use jj_tandem_jj::{ids, proto_convert};
use jj_tandem_protocol::forge::ForgeEvent;
use jj_tandem_protocol::hex::{from_hex, to_hex};
use jj_tandem_storage::metrics::Metrics;
use jj_tandem_storage::{self as object_store, AccessFailure, ObjectStore};
use jj_tandem_wal::RecordKind;

// ─── Repository state ─────────────────────────────────────────────────────────────

/// How many wake-ups a watcher may fall behind before the oldest are dropped.
///
/// Dropping them is safe: an event says only that a version happened, and the
/// watcher's next read of `/api/heads` carries everything it missed.
const HEADS_EVENT_BUFFER: usize = 64;

/// What the repositories of one host share.
#[derive(Clone)]
pub struct HostResources {
    /// The memory that all publishes on this host may use for object data.
    pub staging_budget: Arc<StagingBudget>,
    pub publish_places: Arc<PublishPlaces>,
    pub metrics: Metrics,
    pub directory: Directory,
    /// Woken when a repository has a compaction due. See
    /// [`Repository::is_compaction_due`].
    pub compaction_due: Arc<tokio::sync::Notify>,
}

/// What the directory of a repository on the host is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Directory {
    /// Only the server uses it, and the bucket has everything in it. The server
    /// does not sync its files, and refuses it with [`UntrustedCache`](object_store::UntrustedCache) if some
    /// of them can be lost.
    Cache,
    /// It is also a jj workspace. Its user can have work in it that the bucket
    /// does not have. So jj writes to it, with a sync of each file.
    Workspace,
}

impl HostResources {
    /// A host with the default limits, and with metrics that nobody reads yet.
    pub fn new(directory: Directory) -> Self {
        Self {
            staging_budget: Arc::default(),
            publish_places: Arc::default(),
            metrics: Metrics::default(),
            directory,
            compaction_due: Arc::default(),
        }
    }
}

pub struct Repository {
    /// jj Store wrapping the GitBackend — used for all object I/O.
    store: Arc<jj_lib::store::Store>,
    /// Repo loader for jj-lib reads/transactions.
    repo_loader: jj_lib::repo::RepoLoader,
    /// Path to `.jj/repo/op_store/` for operations and views.
    op_store_path: PathBuf,
    /// jj-lib op heads store — single authority for operation heads.
    op_heads_store: Arc<dyn jj_lib::op_heads_store::OpHeadsStore>,
    /// Path to `.jj/repo/` for jj repository state.
    repo_dir: PathBuf,
    /// Path to `.jj/repo/tandem/` for tandem metadata sidecar (CAS/workspace map).
    tandem_dir: PathBuf,
    /// Demand-paged segment catalog for Storage v2 objects.
    catalog: Arc<storage_v2::SegmentCatalog>,
    /// Held while another checkpoint is read or written and installed.
    checkpoint_lock: Mutex<()>,
    /// Held during a compaction, so that this host runs one at a time here.
    compaction_lock: Mutex<()>,
    compaction_turns: Mutex<compaction_turns::Turns>,
    /// Bounded local NVMe object cache.
    nvme: Arc<jj_tandem_storage::nvme_cache::NvmeCache>,
    /// Configured NVMe cache capacity in bytes.
    nvme_cache_max_bytes: u64,
    /// The durable source of truth: WAL entries plus the CAS'd index object.
    bucket: Arc<dyn ObjectStore>,
    /// Whether the bucket was proven to enforce conditional puts at startup.
    bucket_conditional_put: bool,
    /// The index object as this server last saw it.
    index_seen: Mutex<publish::IndexSeen>,
    /// What the bucket is known to hold. Built by the first publish.
    evidence: RwLock<Option<restorable::Evidence>>,
    /// Object bytes that one WAL entry may carry, if a test makes it smaller.
    #[cfg(test)]
    entry_limit: std::sync::atomic::AtomicUsize,
    /// Whether this process created the repo directory it is serving. An empty
    /// disk has no local state worth comparing against the bucket.
    bootstrapped: bool,
    /// Op heads that repo init left behind on an empty disk, before any replay.
    bootstrap_op_heads: Mutex<Vec<String>>,
    /// What materializing the repo from the bucket cost at startup.
    boot_replay: Mutex<bucket::BootReplay>,
    /// The faults this server is under. Inert unless a test says otherwise.
    faults: Arc<FaultPoints>,
    host: HostResources,
    lock: Mutex<()>,
    /// The heads and their version change together for a reader. Held for no
    /// bucket write, unlike `lock`.
    heads_lock: Mutex<()>,
    /// The publishes that wait for `lock`, and go through it in groups.
    lane: group::PublishLane,
    /// Several op heads and the operation that merges them for readers. It is
    /// never a head itself: see `load_head_repo`.
    merged_heads: Mutex<Option<(Vec<OperationId>, OperationId)>>,
    /// Per-workspace locks so sharded workspace mutations never serialize on
    /// the global repository lock.
    workspace_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Durable per-workspace shard metadata, mirrored from
    /// `workspaces/<name>.json` in the bucket.
    workspace_shards: Mutex<BTreeMap<String, WorkspaceShard>>,
    /// Commits that have a shard, as have all unpublished commits below them.
    stored_shards: Mutex<HashSet<CommitId>>,
    /// Serializes check metadata read-modify-write when the bucket has no CAS.
    checks_lock: Mutex<()>,
    /// Serializes GitHub mirror metadata read-modify-write when the bucket has no CAS.
    mirror_lock: Mutex<()>,
    /// Wake-ups for every `/api/events` subscriber.
    heads_events: broadcast::Sender<u64>,
    /// Forge events for HTTP/SSE subscribers (heads, workspaces, landings).
    forge_events: broadcast::Sender<ForgeEvent>,
}

struct RepositoryLockGuard<'a> {
    _guard: std::sync::MutexGuard<'a, ()>,
    metrics: &'a Metrics,
    acquired: std::time::Instant,
    operation: &'static str,
}

impl Drop for RepositoryLockGuard<'_> {
    fn drop(&mut self) {
        let held = self.acquired.elapsed();
        self.metrics.repository_lock_held(self.operation, held);
        tracing::debug!(
            lock_hold_ms = held.as_millis() as u64,
            lock_hold_us = held.as_micros() as u64,
            lock_operation = self.operation,
            "repository lock released"
        );
    }
}

/// Backend identity needed by hosts to construct compatibility handshakes.
pub struct RepositoryInfo {
    pub commit_id_length: u32,
    pub change_id_length: u32,
    pub root_commit_id: String,
    pub root_change_id: String,
    pub empty_tree_id: String,
    pub root_operation_id: String,
}

pub enum PrefixResolution {
    NoMatch,
    SingleMatch(Vec<u8>),
    Ambiguous,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BucketStatus {
    pub backend: String,
    pub location: String,
    pub conditional_put: bool,
    pub materialized: bool,
    pub replayed_heads: u64,
    pub replayed_entries: u64,
    pub replay_ms: u64,
}

/// What a local Git import brought into the repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportLocalGitSummary {
    pub imported_bookmarks: Vec<String>,
    pub head_commit_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublishAuthority {
    Admin,
    Workspace(String),
}

impl PublishAuthority {
    fn workspace(&self) -> Option<&str> {
        match self {
            Self::Admin => None,
            Self::Workspace(name) => Some(name),
        }
    }
}

/// Who asks for a publish.
pub struct Caller {
    pub authority: PublishAuthority,
    pub peer: Peer,
}

impl From<&PublishAuthority> for Caller {
    fn from(authority: &PublishAuthority) -> Self {
        Self {
            authority: authority.clone(),
            peer: Peer {
                identity: authority.workspace().unwrap_or_default().to_string(),
                workspace: String::new(),
            },
        }
    }
}

// ─── Read failures worth telling apart ────────────────────────────────────────

/// The thing a read asked for is not here.
///
/// Every other read failure — a permission denied, a short read, a corrupt
/// file — is the server's fault, and the two must not answer alike. A 404
/// under the immutable-cache model is a conclusion a client may keep, so a
/// disk fault that wore one would poison a cache with "this object does not
/// exist". Reads raise this marker, `http::ApiError::from_read` matches on it,
/// and everything else becomes a 500 the caller can retry.
#[derive(Debug)]
pub struct NotFound(pub String);

impl std::fmt::Display for NotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotFound {}

/// A publish names an object that neither the bucket nor this server has.
///
/// The upload did not arrive, or it was lost with the disk of an earlier
/// server. Nothing was published. The client has the object and sends it again
/// when the user repeats the command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingObject {
    pub kind: &'static str,
    pub id: String,
}

impl std::fmt::Display for MissingObject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "nothing was published: the server does not have {} {}; \
             run the command again to upload it",
            self.kind, self.id
        )
    }
}

impl std::error::Error for MissingObject {}

/// Why this host does not take a publish now. Except for [`Self::Closed`], the
/// same request can succeed later, and it does no harm if the first one arrived
/// after all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostBusy {
    /// The bucket does not answer, or this host cannot follow it.
    Bucket(String),
    /// The host has no memory left for the objects of this publish.
    BudgetFull(String),
    /// Other hosts moved the index before every attempt.
    Overtaken,
    /// The bucket confirmed no write. A late one can still arrive.
    Unconfirmed,
    /// Too many publishes wait for this repository.
    QueueFull,
    /// Too many of them are from this identity.
    PeerFull,
    /// Too many publishes wait on this host, for the share of this repository.
    HostFull,
    /// A panic can leave local state that no later publish expects, so only a
    /// restart helps. This does not say what happened to the publish.
    Closed,
}

impl std::fmt::Display for HostBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Bucket(message) | Self::BudgetFull(message) => message,
            Self::Overtaken => {
                "nothing was published: other servers changed the repository each time; repeat"
            }
            Self::Unconfirmed => {
                "the bucket did not confirm this publish, and it can still arrive; repeat it"
            }
            Self::QueueFull => "nothing was published: the publish queue is full; repeat later",
            Self::PeerFull => {
                "nothing was published: this caller has too many publishes in the queue; repeat \
                 later"
            }
            Self::HostFull => {
                "nothing was published: too many publishes wait on this host; repeat later"
            }
            Self::Closed => {
                "this server takes no more publishes for this repository after a panic; only a \
                 restart of the server helps"
            }
        })
    }
}

impl std::error::Error for HostBusy {}

/// The id a read was given cannot name an object in this backend.
///
/// A wrong-length hash is a malformed request, not a missing object: no
/// amount of writing will ever make that id resolve.
#[derive(Debug)]
pub struct MalformedId(pub String);

impl std::fmt::Display for MalformedId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MalformedId {}

/// A workspace shard update lost its optimistic version race.
#[derive(Debug)]
pub struct ShardConflict {
    pub workspace: String,
    pub expected: u64,
    pub actual: u64,
}

impl std::fmt::Display for ShardConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "workspace {} shard version conflict: expected {}, actual {}",
            self.workspace, self.expected, self.actual
        )
    }
}

impl std::error::Error for ShardConflict {}

/// Landing a commit produced conflicts and the request did not allow them.
#[derive(Debug)]
pub struct LandConflict {
    pub message: String,
    pub conflicted_paths: Vec<String>,
}

impl std::fmt::Display for LandConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for LandConflict {}

/// A forge intent or query had malformed input.
#[derive(Debug)]
pub struct InvalidRequest(pub String);

impl std::fmt::Display for InvalidRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InvalidRequest {}

/// Classify a backend read failure so the API can answer it honestly.
fn backend_read_error(
    error: jj_lib::backend::BackendError,
    what: &str,
    id: &[u8],
) -> anyhow::Error {
    use jj_lib::backend::BackendError;
    let hex = to_hex(id);
    match error {
        BackendError::ObjectNotFound { .. } => {
            anyhow::Error::new(NotFound(format!("{what} not found: {hex}")))
        }
        BackendError::InvalidHashLength { .. } => {
            anyhow::Error::new(MalformedId(format!("{what} id is not a {what} id: {hex}")))
        }
        other => anyhow::Error::new(other).context(format!("read {what} {hex}")),
    }
}

/// The same classification for the operation and view stores, which are plain
/// files rather than a jj backend.
fn file_read_error(error: std::io::Error, what: &str, hex: &str) -> anyhow::Error {
    if error.kind() == std::io::ErrorKind::NotFound {
        anyhow::Error::new(NotFound(format!("{what} not found: {hex}")))
    } else {
        anyhow::Error::new(error).context(format!("read {what} {hex}"))
    }
}

/// Operation ids for an RPC response.
///
/// A head that will not parse is dropped with a warning rather than sent as a
/// zero-length operation id: an empty id fails the client somewhere far from
/// the corrupt string that caused it.
fn head_ids_for_wire(heads: &[String]) -> Vec<Vec<u8>> {
    heads
        .iter()
        .filter_map(|hex| match from_hex(hex) {
            Ok(bytes) => Some(bytes),
            Err(err) => {
                tracing::warn!(head = %hex, error = %err, "dropping an unreadable op head id from the response");
                None
            }
        })
        .collect()
}

// Metadata is duplicated into the publish WAL (the operation and view as
// records, and operation parents in the entry header). Keep these limits in
// step with bucket::WAL_METADATA_RESERVE_BYTES so every accepted staged object
// set remains publishable.
const MAX_VIEW_BYTES: usize = 2 * 1024 * 1024;
const MAX_OPERATION_BYTES: usize = 2 * 1024 * 1024;
const MAX_OPERATION_PARENTS: usize = 1024;
const MAX_OPERATION_PARENT_BYTES: usize = 2 * 1024 * 1024;

const OPERATION_ID_BYTES: usize = 64;
const COMMIT_ID_BYTES: usize = 20;

fn check_operation_id(id: &OperationId) -> Result<()> {
    check_id_length("operation", id.as_bytes(), OPERATION_ID_BYTES)
}

fn check_id_length(what: &str, id: &[u8], expected: usize) -> Result<()> {
    if id.len() == expected {
        return Ok(());
    }
    Err(InvalidRequest(format!(
        "{what} ID `{}` has {} bytes instead of {expected}",
        to_hex(id),
        id.len()
    ))
    .into())
}

/// Refuse an operation that a rebuild from the bucket could not follow. The
/// root is synthetic, so each stored operation has a parent.
fn check_operation(operation: &jj_lib::op_store::Operation) -> Result<()> {
    if operation.parents.is_empty() {
        return Err(InvalidRequest("operation has no parents".to_string()).into());
    }
    operation
        .commit_predecessors
        .iter()
        .flatten()
        .flat_map(|(commit, predecessors)| predecessors.iter().chain([commit]))
        .try_for_each(|id| check_id_length("commit", id.as_bytes(), COMMIT_ID_BYTES))
}

fn check_view(view: jj_lib::op_store::View) -> Result<()> {
    jj_lib::view::View::new(view, false)
        .all_referenced_commit_ids()
        .try_for_each(|id| check_id_length("commit", id.as_bytes(), COMMIT_ID_BYTES))
}

fn validate_operation_publish_size(
    data: &[u8],
    operation: &jj_lib::op_store::Operation,
) -> Result<()> {
    anyhow::ensure!(
        data.len() <= MAX_OPERATION_BYTES,
        "operation needs {} bytes (limit {MAX_OPERATION_BYTES}); reduce operation metadata",
        data.len()
    );
    let parents = &operation.parents;
    anyhow::ensure!(
        parents.len() <= MAX_OPERATION_PARENTS,
        "operation has {} parents (limit {MAX_OPERATION_PARENTS})",
        parents.len()
    );
    let parent_bytes = parents.iter().try_fold(0usize, |total, id| {
        total
            .checked_add(id.as_bytes().len())
            .context("operation parent bytes overflow")
    })?;
    anyhow::ensure!(
        parent_bytes <= MAX_OPERATION_PARENT_BYTES,
        "operation parent ids need {parent_bytes} bytes (limit {MAX_OPERATION_PARENT_BYTES})"
    );
    Ok(())
}

impl Repository {
    fn acquire_lock(&self, operation: &'static str) -> Result<RepositoryLockGuard<'_>> {
        let started = std::time::Instant::now();
        let guard = self.lock.lock().map_err(|_| publish::poisoned())?;
        let waited = started.elapsed();
        self.host.metrics.repository_lock_waited(operation, waited);
        tracing::debug!(
            lock_wait_ms = waited.as_millis() as u64,
            lock_wait_us = waited.as_micros() as u64,
            lock_operation = operation,
            "repository lock acquired"
        );
        Ok(RepositoryLockGuard {
            _guard: guard,
            metrics: &self.host.metrics,
            acquired: std::time::Instant::now(),
            operation,
        })
    }

    pub fn metrics(&self) -> &Metrics {
        &self.host.metrics
    }

    pub fn staging_budget(&self) -> &StagingBudget {
        &self.host.staging_budget
    }

    /// The local directory of this repository, which also names it in the log.
    pub fn repo_dir(&self) -> &Path {
        &self.repo_dir
    }

    /// Whether this repository's bucket can be written and read now.
    pub fn check_bucket_access(&self) -> std::result::Result<(), AccessFailure> {
        object_store::check_access(self.bucket.as_ref())
    }

    /// Local disk that the caches of this repository use.
    pub fn cache_used_bytes(&self) -> u64 {
        self.nvme.used_bytes() + self.catalog.segments().used_bytes()
    }

    /// Make a newly provisioned repository recoverable before its catalog
    /// entry may become ready. Existing durable repositories are unchanged.
    pub fn durably_initialize(&self) -> Result<()> {
        let heads = self.get_heads_sync()?;
        if heads.version != 0 {
            return Ok(());
        }
        let head = heads
            .heads
            .first()
            .context("new repository has no operation head")?;
        let head_bytes = from_hex(head).context("decode initial operation head")?;
        let result = self.update_op_heads_sync(head_bytes, 0, None, &PublishAuthority::Admin)?;
        if !result.ok {
            bail!("initial repository publication lost a bucket race");
        }
        Ok(())
    }

    /// A server over `repo`, under whatever faults the environment names —
    /// which, outside a test, is none.
    pub fn new(
        settings: &jj_lib::settings::UserSettings,
        repo: PathBuf,
        bucket_spec: Option<&str>,
    ) -> Result<Self> {
        Self::new_with_faults_and_cache_limit(
            settings,
            repo,
            bucket_spec,
            FaultPoints::from_environment(),
            jj_tandem_storage::nvme_cache::max_bytes_from_env(),
        )
    }

    /// A server with an explicit NVMe cache capacity in bytes.
    pub fn new_with_cache_limit(
        settings: &jj_lib::settings::UserSettings,
        repo: PathBuf,
        bucket_spec: Option<&str>,
        cache_max_bytes: u64,
    ) -> Result<Self> {
        Self::new_with_faults_and_cache_limit(
            settings,
            repo,
            bucket_spec,
            FaultPoints::from_environment(),
            cache_max_bytes,
        )
    }

    /// The same, under a fault set a test can drive from the same process.
    pub fn new_with_faults(
        settings: &jj_lib::settings::UserSettings,
        repo: PathBuf,
        bucket_spec: Option<&str>,
        faults: Arc<FaultPoints>,
    ) -> Result<Self> {
        Self::new_with_faults_and_cache_limit(
            settings,
            repo,
            bucket_spec,
            faults,
            jj_tandem_storage::nvme_cache::max_bytes_from_env(),
        )
    }

    fn new_with_faults_and_cache_limit(
        settings: &jj_lib::settings::UserSettings,
        repo: PathBuf,
        bucket_spec: Option<&str>,
        faults: Arc<FaultPoints>,
        cache_max_bytes: u64,
    ) -> Result<Self> {
        Self::new_with_faults_and_budget_and_cache_limit(
            settings,
            repo,
            bucket_spec,
            faults,
            HostResources::new(Directory::Cache),
            cache_max_bytes,
        )
    }

    pub fn new_with_faults_and_budget(
        settings: &jj_lib::settings::UserSettings,
        repo: PathBuf,
        bucket_spec: Option<&str>,
        faults: Arc<FaultPoints>,
        host: HostResources,
    ) -> Result<Self> {
        Self::new_with_faults_and_budget_and_cache_limit(
            settings,
            repo,
            bucket_spec,
            faults,
            host,
            jj_tandem_storage::nvme_cache::max_bytes_from_env(),
        )
    }

    fn new_with_faults_and_budget_and_cache_limit(
        settings: &jj_lib::settings::UserSettings,
        repo: PathBuf,
        bucket_spec: Option<&str>,
        faults: Arc<FaultPoints>,
        host: HostResources,
        cache_max_bytes: u64,
    ) -> Result<Self> {
        let server = Self::open_with_faults_and_budget_and_cache_limit(
            settings,
            repo,
            bucket_spec,
            faults,
            host,
            cache_max_bytes,
        )?;
        server.recover_from_bucket()?;
        Ok(server)
    }

    /// Construct the server over a repo directory and bucket without replaying
    /// the bucket. Ordinary startup calls `recover_from_bucket` next; local Git
    /// import calls `seed_empty_bucket` instead.
    fn open_with_faults_and_budget(
        settings: &jj_lib::settings::UserSettings,
        repo: PathBuf,
        bucket_spec: Option<&str>,
        faults: Arc<FaultPoints>,
        host: HostResources,
    ) -> Result<Self> {
        Self::open_with_faults_and_budget_and_cache_limit(
            settings,
            repo,
            bucket_spec,
            faults,
            host,
            jj_tandem_storage::nvme_cache::max_bytes_from_env(),
        )
    }

    fn open_with_faults_and_budget_and_cache_limit(
        settings: &jj_lib::settings::UserSettings,
        repo: PathBuf,
        bucket_spec: Option<&str>,
        faults: Arc<FaultPoints>,
        host: HostResources,
        nvme_cache_max_bytes: u64,
    ) -> Result<Self> {
        fs::create_dir_all(&repo)?;
        if host.directory == Directory::Cache {
            object_store::enter_cache(&repo).inspect_err(|error| {
                if error.is::<object_store::UntrustedCache>() {
                    host.metrics.cache_not_trusted();
                }
            })?;
        }

        // This cache is disposable until its initializer head has been
        // identified durably. A process killed inside jj initialization (or
        // before that identity record lands) leaves this intent behind; the
        // next process starts the local cache over rather than trusting an
        // initializer it cannot distinguish from bucket history.
        let initialization_intent = repo.join(".tandem-initializing");
        if initialization_intent.exists() {
            for local_state in [".jj", ".git"] {
                match fs::remove_dir_all(repo.join(local_state)) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => {
                        return Err(err).with_context(|| {
                            format!("discard interrupted {local_state} initialization")
                        })
                    }
                }
            }
        }

        // An empty directory is not an empty repo: with a bucket behind it, it
        // is a repo whose whole history is somewhere else. Remember which of
        // the two this is, because everything about the boot depends on it.
        let bootstrapped = !repo.join(".jj").exists();
        if bootstrapped {
            write_bytes_if_missing(&initialization_intent, b"initializing\n")?;
            tracing::info!(
                repo = %repo.display(),
                "no repo on disk; creating one to materialize into"
            );
            Self::init_jj_git_repo(settings, &repo)?;
        }

        let repo_dir = dunce::canonicalize(repo.join(".jj/repo"))
            .with_context(|| format!("cannot canonicalize .jj/repo at {}", repo.display()))?;
        let op_store_path = repo_dir.join("op_store");

        // Create tandem-specific directory for CAS/version/workspace metadata.
        let tandem_dir = repo_dir.join("tandem");
        fs::create_dir_all(&tandem_dir)?;

        let metadata_path = tandem_dir.join("heads.json");
        if !metadata_path.exists() {
            let initial = HeadsMetadata {
                version: 0,
                workspace_heads: BTreeMap::new(),
            };
            fs::write(&metadata_path, serde_json::to_vec_pretty(&initial)?)?;
        }

        let bucket = match bucket_spec {
            Some(spec) => object_store::open(spec, &host.metrics)
                .with_context(|| format!("open bucket {spec}"))?,
            None => object_store::open_directory(&tandem_dir.join("bucket"), &host.metrics)
                .context("open repo-local bucket")?,
        };

        let bucket_conditional_put = object_store::probe_conditional_put(bucket.as_ref())
            .with_context(|| format!("probe bucket {}", bucket.describe()))?;
        tracing::info!(
            bucket = %bucket.describe(),
            backend = bucket.backend_name(),
            conditional_put = bucket_conditional_put,
            "bucket ready"
        );
        if !bucket_conditional_put {
            tracing::warn!(
                bucket = %bucket.describe(),
                "bucket does not enforce conditional puts; index writes rely on \
                 this server being the only writer"
            );
        }

        // The caches live inside the disposable repo cache directory so
        // wiping the local repo wipes them cleanly too. Each has a half of the
        // limit.
        let nvme = Arc::new(
            jj_tandem_storage::nvme_cache::NvmeCache::open(
                tandem_dir.join("nvme-cache"),
                nvme_cache_max_bytes / 2,
                host.metrics.cache(),
            )
            .context("open NVMe cache")?,
        );
        let segments = jj_tandem_storage::segment_cache::SegmentCache::open(
            bucket.clone(),
            tandem_dir.join("segment-cache"),
            nvme_cache_max_bytes / 2,
            host.metrics.cache(),
        )
        .context("open segment cache")?;
        let catalog = Arc::new(storage_v2::SegmentCatalog::new(segments, nvme.clone()));
        let factories = storage_v2::store_factories(catalog.clone(), host.directory);
        let loader = factories
            .load_repo(settings, &repo_dir)
            .context("load jj repo state")?;

        let op_heads_store = loader.op_heads_store().clone();
        let server = Self {
            store: loader.store().clone(),
            repo_loader: loader,
            op_store_path,
            op_heads_store,
            repo_dir,
            tandem_dir,
            catalog,
            checkpoint_lock: Mutex::new(()),
            compaction_lock: Mutex::new(()),
            compaction_turns: Mutex::default(),
            nvme,
            nvme_cache_max_bytes,
            bucket,
            bucket_conditional_put,
            index_seen: Mutex::default(),
            evidence: RwLock::new(None),
            merged_heads: Mutex::new(None),
            #[cfg(test)]
            entry_limit: std::sync::atomic::AtomicUsize::new(bucket::ENTRY_OBJECT_LIMIT),
            bootstrapped,
            bootstrap_op_heads: Mutex::new(Vec::new()),
            boot_replay: Mutex::new(bucket::BootReplay::default()),
            faults,
            host,
            lock: Mutex::new(()),
            heads_lock: Mutex::new(()),
            lane: group::PublishLane::new(Metrics::default().publisher("")),
            workspace_locks: Mutex::new(HashMap::new()),
            workspace_shards: Mutex::new(BTreeMap::new()),
            stored_shards: Mutex::new(HashSet::new()),
            checks_lock: Mutex::new(()),
            mirror_lock: Mutex::new(()),
            heads_events: broadcast::channel(HEADS_EVENT_BUFFER).0,
            forge_events: broadcast::channel(HEADS_EVENT_BUFFER).0,
        };
        let bootstrap_heads_path = server.tandem_dir.join("bootstrap-heads.json");
        if bootstrapped {
            // Persist this before replay starts. If the process dies while
            // materializing the bucket, the next process must still know which
            // local head came from disposable repo initialization.
            let bootstrap_op_heads = server.read_jj_op_heads()?;
            write_bytes_if_missing(
                &bootstrap_heads_path,
                &serde_json::to_vec_pretty(&bootstrap_op_heads)?,
            )?;
            *server
                .bootstrap_op_heads
                .lock()
                .expect("bootstrap heads lock") = bootstrap_op_heads;
            // The bucket can be in here, and it is only as durable as the
            // directories above it. Nor may the intent come back after a power
            // loss, because all this would be deleted then.
            let above = [Path::new(".jj/repo"), Path::new(".jj"), Path::new("")];
            for directory in above {
                object_store::sync_dir(&repo.join(directory))?;
            }
            fs::remove_file(&initialization_intent)
                .context("finish local repository initialization")?;
            object_store::sync_dir(&repo)?;
        } else if bootstrap_heads_path.exists() {
            *server
                .bootstrap_op_heads
                .lock()
                .expect("bootstrap heads lock") = serde_json::from_slice(
                &fs::read(&bootstrap_heads_path)
                    .with_context(|| format!("read {}", bootstrap_heads_path.display()))?,
            )
            .with_context(|| format!("decode {}", bootstrap_heads_path.display()))?;
        }
        Ok(server)
    }

    /// Import a local Git repository into a fresh Tandem repository.
    pub fn import_local_git(
        settings: &jj_lib::settings::UserSettings,
        repo_dir: PathBuf,
        bucket_spec: Option<&str>,
        source_git_path: &Path,
        branch: Option<&str>,
    ) -> Result<(Self, ImportLocalGitSummary)> {
        Self::import_local_git_with_faults_and_budget(
            settings,
            repo_dir,
            bucket_spec,
            source_git_path,
            branch,
            FaultPoints::from_environment(),
            HostResources::new(Directory::Cache),
        )
    }

    /// Import a local Git repository under an explicit fault set and host.
    pub fn import_local_git_with_faults_and_budget(
        settings: &jj_lib::settings::UserSettings,
        repo_dir: PathBuf,
        bucket_spec: Option<&str>,
        source_git_path: &Path,
        branch: Option<&str>,
        faults: Arc<FaultPoints>,
        host: HostResources,
    ) -> Result<(Self, ImportLocalGitSummary)> {
        anyhow::ensure!(
            source_git_path.exists(),
            "source Git repository {} does not exist",
            source_git_path.display()
        );
        let is_git_repo = source_git_path.join(".git").exists()
            || (source_git_path.join("HEAD").is_file() && source_git_path.join("objects").is_dir());
        anyhow::ensure!(
            is_git_repo,
            "source path {} is not a Git repository",
            source_git_path.display()
        );
        let source_git_path = dunce::canonicalize(source_git_path).with_context(|| {
            format!(
                "canonicalize source Git repository {}",
                source_git_path.display()
            )
        })?;

        if repo_dir.join(".jj").exists() {
            bail!(
                "target repository directory {} is already initialized",
                repo_dir.display()
            );
        }
        fs::create_dir_all(&repo_dir)
            .with_context(|| format!("create repository directory {}", repo_dir.display()))?;
        Self::init_jj_git_repo(settings, &repo_dir)?;

        let output = std::process::Command::new("git")
            .args([
                "-C",
                &repo_dir.to_string_lossy(),
                "fetch",
                "--update-head-ok",
                "--no-tags",
                &source_git_path.to_string_lossy(),
                "+refs/heads/*:refs/heads/*",
            ])
            .output()
            .context("run git fetch for local Git import")?;
        if !output.status.success() {
            bail!(
                "git fetch from {} failed: {}",
                source_git_path.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }

        let jj_repo_dir = dunce::canonicalize(repo_dir.join(".jj/repo"))
            .with_context(|| format!("cannot canonicalize .jj/repo at {}", repo_dir.display()))?;
        let factories = jj_lib::default_backend_factories::default_backend_factories();
        let loader = factories
            .load_repo(settings, &jj_repo_dir)
            .context("load jj repo state for local Git import")?;
        let loaded = pollster::block_on(loader.load_at_head(None))
            .map_err(|e| anyhow!("load imported repository at head: {e}"))?;
        let mut tx = loaded.start_transaction();
        let import_options = jj_lib::git::GitImportOptions {
            abandon_unreachable_commits: false,
            record_synthetic_predecessors: false,
            remote_auto_track_bookmarks: Default::default(),
        };
        pollster::block_on(jj_lib::git::import_refs(tx.repo_mut(), &import_options))
            .map_err(|e| anyhow!("import Git refs: {e}"))?;

        let all_bookmarks: BTreeMap<String, jj_lib::op_store::RefTarget> = tx
            .repo()
            .view()
            .local_bookmarks()
            .map(|(name, target)| (name.as_str().to_string(), target.clone()))
            .collect();
        let imported_bookmarks: Vec<String> = all_bookmarks
            .iter()
            .filter(|(_, target)| target.is_present())
            .map(|(name, _)| name.clone())
            .collect();

        let tip_commit_id: Option<CommitId> = if let Some(requested) = branch {
            let Some(target) = all_bookmarks.get(requested) else {
                bail!(
                    "branch {requested:?} was not found in {} (available branches: {})",
                    source_git_path.display(),
                    if imported_bookmarks.is_empty() {
                        "(none)".to_string()
                    } else {
                        imported_bookmarks.join(", ")
                    }
                );
            };
            if !target.is_present() {
                bail!(
                    "branch {requested:?} is absent in {}",
                    source_git_path.display()
                );
            }
            let Some(id) = target.as_normal() else {
                bail!("branch {requested:?} is conflicted and has no single tip commit to import");
            };
            Some(id.clone())
        } else {
            let mut selected = None;
            for candidate in ["main", "master"] {
                if let Some(target) = all_bookmarks.get(candidate) {
                    if target.is_present() {
                        let Some(id) = target.as_normal() else {
                            bail!("branch {candidate:?} is conflicted; select a branch explicitly");
                        };
                        selected = Some(id.clone());
                        break;
                    }
                }
            }
            if selected.is_none() {
                if let Some(name) = imported_bookmarks.first() {
                    let target = all_bookmarks
                        .get(name)
                        .expect("imported bookmark exists in bookmark map");
                    let Some(id) = target.as_normal() else {
                        bail!("branch {name:?} is conflicted; select a branch explicitly");
                    };
                    selected = Some(id.clone());
                }
            }
            selected
        };

        if let Some(tip_commit_id) = &tip_commit_id {
            let tip_commit = tx.repo().store().get_commit(tip_commit_id)?;
            let new_wc_commit = {
                let builder = tx
                    .repo_mut()
                    .new_commit(vec![tip_commit_id.clone()], tip_commit.tree())
                    .detach();
                pollster::block_on(builder.write(tx.repo_mut()))
                    .map_err(|e| anyhow!("create imported working-copy commit: {e}"))?
            };
            pollster::block_on(
                tx.repo_mut()
                    .edit(WorkspaceName::DEFAULT.to_owned(), &new_wc_commit),
            )
            .map_err(|e| anyhow!("point default workspace at imported commit: {e}"))?;
            pollster::block_on(tx.repo_mut().rebase_descendants())
                .map_err(|e| anyhow!("rebase imported descendants: {e}"))?;
            pollster::block_on(tx.commit("import local git repository"))
                .map_err(|e| anyhow!("commit local Git import operation: {e}"))?;
        } else {
            drop(tx);
        }

        let repo =
            Self::open_with_faults_and_budget(settings, repo_dir, bucket_spec, faults, host)?;
        repo.seed_empty_bucket()?;
        let summary = ImportLocalGitSummary {
            imported_bookmarks,
            head_commit_id: tip_commit_id.as_ref().map(|id| id.hex()),
        };
        Ok((repo, summary))
    }

    /// Where the durable history lives and what this boot had to fetch from it.
    pub fn bucket_status(&self) -> BucketStatus {
        let replay = self.boot_replay();
        BucketStatus {
            backend: self.bucket.backend_name().to_string(),
            location: self.bucket.describe(),
            conditional_put: self.bucket_conditional_put,
            materialized: self.bootstrapped,
            replayed_heads: replay.heads,
            replayed_entries: replay.entries,
            replay_ms: replay.millis,
        }
    }

    /// Initialize a new jj+git colocated repo.
    fn init_jj_git_repo(settings: &jj_lib::settings::UserSettings, repo_path: &Path) -> Result<()> {
        pollster::block_on(jj_lib::workspace::Workspace::init_colocated_git(
            &settings,
            repo_path,
            jj_lib::ref_name::WorkspaceName::DEFAULT,
            gix_hash::Kind::Sha1,
        ))
        .context("init colocated git repo")?;
        Ok(())
    }

    fn read_jj_op_heads(&self) -> Result<Vec<String>> {
        let ids = pollster::block_on(self.op_heads_store.get_op_heads())
            .map_err(|e| anyhow!("read op heads: {e}"))?;
        let mut heads: Vec<String> = ids.into_iter().map(|id| id.hex()).collect();
        heads.sort();
        Ok(heads)
    }

    /// Merge `heads` into one operation, and return the heads after that.
    ///
    /// The candidates are the heads plus the last operation each workspace
    /// published. The second half matters because a head the store has lost — a
    /// crash between two writes, a client that published and never came back —
    /// is otherwise unreachable, and the workspace record is the only place it
    /// is still named.
    ///
    /// `arriving` are the operations that the publish in progress adds. None is
    /// made the merge base while there is another one — see `order_op_heads`.
    fn reconcile_op_heads(
        &self,
        heads: &[String],
        workspace_heads: &BTreeMap<String, String>,
        arriving: &[OperationId],
    ) -> Result<Vec<String>> {
        let candidate_hex: BTreeSet<&String> =
            heads.iter().chain(workspace_heads.values()).collect();
        if candidate_hex.len() <= 1 {
            return Ok(heads.to_vec());
        }

        let mut operations = Vec::new();
        for &op_hex in &candidate_hex {
            let loaded = from_hex(op_hex).and_then(|bytes| {
                pollster::block_on(self.repo_loader.load_operation(&OperationId::new(bytes)))
                    .map_err(anyhow::Error::from)
            });
            match loaded {
                Ok(op) => operations.push(op),
                Err(err) if heads.contains(op_hex) => {
                    return Err(err.context(format!("load operation head {op_hex}")));
                }
                Err(err) => {
                    tracing::warn!(op_id = %op_hex, error = %err, "skipping missing workspace head operation");
                }
            }
        }

        // The degrade of the caller, on demand. What a test looks at is the
        // state that it leaves, not which of the real causes produced it.
        if self.faults.take_reconcile_failure() {
            bail!("injected reconcile failure");
        }

        // ── Ancestors first, then the merge ──
        //
        // A candidate that another candidate already descends from is not a
        // branch; it is the same branch seen earlier. `workspace_heads` is full
        // of those, because it records the operation each workspace published
        // last and the server has usually merged that operation since.
        //
        // Merging an operation with its own descendant is what jj-lib's head
        // resolution goes out of its way to avoid, and for good reason: the
        // merge is computed against a base that is older than the rewrite the
        // descendant carries, so a commit the descendant replaced comes back
        // beside its replacement — two commits, one change id, a divergent
        // change. That is the whole of the auto-workspace-name flake.
        //
        // So the candidates are filtered down to real heads, exactly as
        // `jj_lib::op_heads_store` does it.
        let mut ordered = order_op_heads(operations, arriving)?;
        tracing::debug!(
            candidates = candidate_hex.len(),
            heads = ordered.len(),
            workspace_heads = workspace_heads.len(),
            "reconciling divergent operation heads"
        );

        let settled_op = if ordered.len() == 1 {
            // One real head, and every other candidate is behind it.
            ordered.remove(0)
        } else {
            let merge = Some("reconcile divergent operations");
            pollster::block_on(self.repo_loader.merge_operations(ordered, None, merge, []))?
                .0
                .operation()
                .clone()
        };

        // The merge just made is checked here, where its parents are the heads
        // it merged, rather than only at the end of the publish: the operation
        // `record_merged_parents` wraps it in carries the same view but a
        // different parent set. See `repair_merged_workspace_pointers`.
        let settled_op = match self.repair_merged_workspace_pointers(&settled_op) {
            Ok(Some(repaired)) => repaired,
            Ok(None) => settled_op,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "could not check the merge for a workspace it lost; serving it as it is"
                );
                settled_op
            }
        };

        // ── Keep every workspace operation next to the head ──
        //
        // A client refuses to run when its working-copy operation is neither
        // the operation the repo loaded at nor an ancestor of it. It decides
        // which by `dag_walk::closest_common_node_ok`, a breadth-first search
        // from both ends that returns the first node the two sides have both
        // seen. That is an approximation: when the working-copy operation is a
        // *distant* ancestor of the head, the search from the working-copy side
        // reaches the operation's own ancestors before the search from the head
        // side has walked back far enough, so it settles on a common ancestor
        // that is neither end, and the client calls a plain ancestor a sibling:
        //
        //   Internal error: The repo was loaded at operation X, which seems to
        //   be a sibling of the working copy's operation Y
        //
        // A workspace that sits idle while other workspaces publish drifts
        // exactly that far. So the settled head records the merged-away
        // candidates as extra parents, which puts every workspace's last
        // operation one step from the head and inside what the search can see.
        // The operation's view is the settled view unchanged — these parents
        // were already merged, so there is nothing left to merge, and building
        // it by hand rather than through another `merge_operations` is what
        // keeps a view merge against an outdated base from resurrecting the
        // commits that base has since had rewritten.
        let settled_op = self
            .record_merged_parents(settled_op, candidate_hex)
            .context("record the merged operations as parents")?;
        Ok(vec![settled_op.id().hex()])
    }

    /// Name the already-merged candidates as parents of the settled head.
    ///
    /// The written operation carries the settled operation's view byte for
    /// byte. Nothing about the repository changes; what changes is how far a
    /// client has to walk to find its own working-copy operation, which is the
    /// whole point (see the caller). If every candidate is already the head or
    /// one of its parents, the head is handed back untouched.
    fn record_merged_parents(
        &self,
        settled: jj_lib::operation::Operation,
        candidate_hex: BTreeSet<&String>,
    ) -> Result<jj_lib::operation::Operation> {
        let mut parents = vec![settled.id().clone()];
        for op_hex in candidate_hex {
            let Ok(bytes) = from_hex(op_hex) else {
                continue;
            };
            let op_id = OperationId::new(bytes);
            if op_id == *settled.id()
                || settled.parent_ids().contains(&op_id)
                || parents.contains(&op_id)
            {
                continue;
            }
            parents.push(op_id);
        }
        if parents.len() == 1 {
            return Ok(settled);
        }

        let now = jj_lib::backend::Timestamp::now();
        let metadata = jj_lib::op_store::OperationMetadata {
            time: jj_lib::op_store::TimestampRange {
                start: now,
                end: now,
            },
            description: "record merged operations".to_string(),
            hostname: settled.metadata().hostname.clone(),
            username: settled.metadata().username.clone(),
            is_snapshot: false,
            workspace_name: None,
            attributes: Default::default(),
        };
        let data = jj_lib::op_store::Operation {
            view_id: settled.view_id().clone(),
            parents,
            metadata,
            commit_predecessors: None,
        };

        let op_store = self.repo_loader.op_store().clone();
        let id = pollster::block_on(op_store.write_operation(&data))
            .map_err(|e| anyhow!("write the operation recording merged parents: {e}"))?;
        Ok(jj_lib::operation::Operation::new(op_store, id, data))
    }

    // ─── Object operations (through git backend) ─────────────────────

    pub fn get_object_sync(&self, kind: &str, id: &[u8]) -> Result<Vec<u8>> {
        let backend = self.store.backend();

        match kind {
            "file" => {
                let file_id = jj_lib::backend::FileId::new(id.to_vec());
                let mut reader = pollster::block_on(backend.read_file(RepoPath::root(), &file_id))
                    .map_err(|e| backend_read_error(e, "file", id))?;
                let mut buf = Vec::new();
                pollster::block_on(futures::io::AsyncReadExt::read_to_end(
                    &mut reader,
                    &mut buf,
                ))
                .map_err(|e| anyhow!("read file bytes: {e}"))?;
                Ok(buf)
            }
            "tree" => {
                let tree_id = TreeId::new(id.to_vec());
                let tree = pollster::block_on(backend.read_tree(RepoPath::root(), &tree_id))
                    .map_err(|e| backend_read_error(e, "tree", id))?;
                // jj's encoding has no form for one, and `tree_to_proto` panics.
                if tree.entries().any(|entry| {
                    matches!(entry.value(), jj_lib::backend::TreeValue::GitSubmodule(_))
                }) {
                    let message = format!("tree {} contains a Git submodule", to_hex(id));
                    return Err(InvalidRequest(message).into());
                }
                let proto = proto_convert::tree_to_proto(&tree);
                Ok(proto.encode_to_vec())
            }
            "commit" => {
                let commit_id = CommitId::new(id.to_vec());
                if commit_id == *backend.root_commit_id() {
                    let commit = jj_lib::backend::make_root_commit(
                        backend.root_change_id().clone(),
                        backend.empty_tree_id().clone(),
                    );
                    let proto = jj_tandem_jj::proto_convert::commit_to_proto(&commit);
                    return Ok(proto.encode_to_vec());
                }
                let commit = pollster::block_on(backend.read_commit(&commit_id))
                    .map_err(|e| backend_read_error(e, "commit", id))?;
                let proto = jj_tandem_jj::proto_convert::commit_to_proto(&commit);
                Ok(proto.encode_to_vec())
            }
            "symlink" => {
                let symlink_id = jj_lib::backend::SymlinkId::new(id.to_vec());
                let target =
                    pollster::block_on(backend.read_symlink(RepoPath::root(), &symlink_id))
                        .map_err(|e| backend_read_error(e, "symlink", id))?;
                Ok(target.into_bytes())
            }
            "copy" => {
                bail!("copy objects not yet supported")
            }
            _ => bail!("unknown object kind: {kind}"),
        }
    }

    /// How many encoded bytes of objects one WAL entry may carry.
    fn entry_limit(&self) -> usize {
        #[cfg(test)]
        return self.entry_limit.load(std::sync::atomic::Ordering::Relaxed);
        #[cfg(not(test))]
        bucket::ENTRY_OBJECT_LIMIT
    }

    /// Write an uploaded object to the local store. The publish that names it
    /// makes it durable; until then only this disk has it.
    pub fn put_object_sync(&self, kind: &str, data: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
        self.faults.hold_object_write_if_armed();
        let limit = self.entry_limit() - bucket::RECORD_FRAME_BYTES;
        anyhow::ensure!(
            data.len() <= limit,
            "a {kind} of {} bytes is too large to publish (limit {limit})",
            data.len()
        );
        if let ("commit", Some(raw)) = (kind, git_object::raw_contents(Kind::Commit, data)) {
            git_object::check_raw_commit(raw)?;
        }
        if kind == "tree" && git_object::raw_contents(Kind::Tree, data).is_some() {
            // Clients send what jj wrote. Raw trees come from an import.
            return Err(InvalidRequest("a raw Git tree cannot be uploaded".to_string()).into());
        }
        self.write_object_sync(kind, data)
    }

    /// Write an object to the local git backend. Content-addressed, so writing
    /// the same bytes twice is a no-op.
    fn write_object_sync(&self, kind: &str, data: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
        let backend = self.store.backend();

        match kind {
            "file" => {
                let mut cursor = Cursor::new(data.to_vec());
                let file_id = pollster::block_on(backend.write_file(RepoPath::root(), &mut cursor))
                    .map_err(|e| anyhow!("write file: {e}"))?;
                Ok((file_id.as_bytes().to_vec(), data.to_vec()))
            }
            "tree" => {
                if let Some(raw) = git_object::raw_contents(Kind::Tree, data) {
                    let git_repo = self.git_backend()?.git_repo();
                    let id = git_object::write_raw(&git_repo, Kind::Tree, raw)?;
                    return Ok((id.as_bytes().to_vec(), data.to_vec()));
                }
                let proto = jj_tandem_jj::protos::simple_store::Tree::decode(data)
                    .context("decode tree proto")?;
                proto_convert::validate_git_tree(&proto)?;
                let tree = proto_convert::tree_from_proto(proto);
                let tree_id = pollster::block_on(backend.write_tree(RepoPath::root(), &tree))
                    .map_err(|e| anyhow!("write tree: {e}"))?;
                // Return the original proto data as normalized (the tree is the same)
                Ok((tree_id.as_bytes().to_vec(), data.to_vec()))
            }
            "commit" => {
                if let Some(raw) = git_object::raw_contents(Kind::Commit, data) {
                    let git_repo = self.git_backend()?.git_repo();
                    let id = git_object::write_raw(&git_repo, Kind::Commit, raw)?;
                    return Ok((id.as_bytes().to_vec(), data.to_vec()));
                }
                let proto = jj_tandem_jj::protos::simple_store::Commit::decode(data)
                    .context("decode commit proto")?;
                proto_convert::validate_git_commit(&proto)?;
                let commit = proto_convert::commit_from_proto(proto);
                let (commit_id, stored_commit) =
                    pollster::block_on(backend.write_commit(commit, None))
                        .map_err(record::commit_write_error)?;
                // Re-encode the stored commit (may have normalized fields)
                let stored_proto = jj_tandem_jj::proto_convert::commit_to_proto(&stored_commit);
                let normalized_data = stored_proto.encode_to_vec();
                Ok((commit_id.as_bytes().to_vec(), normalized_data))
            }
            "symlink" => {
                let target =
                    std::str::from_utf8(data).context("symlink target is not valid UTF-8")?;
                let symlink_id =
                    pollster::block_on(backend.write_symlink(RepoPath::root(), target))
                        .map_err(|e| anyhow!("write symlink: {e}"))?;
                Ok((symlink_id.as_bytes().to_vec(), data.to_vec()))
            }
            "copy" => {
                bail!("copy objects not yet supported")
            }
            _ => bail!("unknown object kind: {kind}"),
        }
    }

    fn demand_paged(&self) -> Result<&storage_v2::DemandPagedBackend> {
        let backend = self.store.backend();
        backend
            .downcast_ref()
            .context("Git operation requires the Git backend")
    }

    fn git_backend(&self) -> Result<&jj_lib::git_backend::GitBackend> {
        Ok(self.demand_paged()?.git_backend())
    }

    // ─── Operation/View operations ────────────────────────────────────
    //
    // Operations and views are stored in jj's op_store directory using
    // ContentHash-based IDs (compatible with jj's SimpleOpStore).

    pub fn get_operation_sync(&self, id: &[u8]) -> Result<Vec<u8>> {
        let hex = to_hex(id);
        let path = self.op_store_path.join("operations").join(&hex);
        match fs::read(&path) {
            Ok(bytes) => Ok(bytes),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if let Some(bytes) = self.catalog.fetch(storage_v2::KIND_OPERATION, id)? {
                    Ok(bytes)
                } else {
                    Err(file_read_error(err, "operation", &hex))
                }
            }
            Err(err) => Err(file_read_error(err, "operation", &hex)),
        }
    }

    pub fn put_operation_sync(&self, data: &[u8]) -> Result<Vec<u8>> {
        let (id, operation) = ids::operation_with_id(data)?;
        validate_operation_publish_size(data, &operation)?;
        check_operation(&operation)?;
        let hex = to_hex(&id);

        let dir = self.op_store_path.join("operations");
        let path = dir.join(&hex);
        write_bytes_if_missing(&path, data)?;
        Ok(id)
    }

    /// Stage immutable metadata together; head publication still owns bucket durability.
    pub fn put_operation_with_view_sync(
        &self,
        view: &[u8],
        operation: &[u8],
    ) -> Result<(Vec<u8>, Vec<u8>)> {
        anyhow::ensure!(
            view.len() <= MAX_VIEW_BYTES,
            "view needs {} bytes (limit {MAX_VIEW_BYTES}); reduce view metadata",
            view.len()
        );
        let (view_id, _) = ids::view_with_id(view)?;
        let (_, operation_contents) = ids::operation_with_id(operation)?;
        validate_operation_publish_size(operation, &operation_contents)?;
        check_operation(&operation_contents)?;
        anyhow::ensure!(
            operation_contents.view_id.as_bytes() == view_id,
            "operation references another view"
        );
        self.put_view_sync(view)?;
        let operation_id = self.put_operation_sync(operation)?;
        Ok((view_id, operation_id))
    }

    pub fn get_view_sync(&self, id: &[u8]) -> Result<Vec<u8>> {
        let hex = to_hex(id);
        let path = self.op_store_path.join("views").join(&hex);
        match fs::read(&path) {
            Ok(bytes) => Ok(bytes),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if let Some(bytes) = self.catalog.fetch(storage_v2::KIND_VIEW, id)? {
                    Ok(bytes)
                } else {
                    Err(file_read_error(err, "view", &hex))
                }
            }
            Err(err) => Err(file_read_error(err, "view", &hex)),
        }
    }

    pub fn put_view_sync(&self, data: &[u8]) -> Result<Vec<u8>> {
        anyhow::ensure!(
            data.len() <= MAX_VIEW_BYTES,
            "view needs {} bytes (limit {MAX_VIEW_BYTES}); reduce view metadata",
            data.len()
        );
        let (id, view) = ids::view_with_id(data)?;
        check_view(view)?;
        let hex = to_hex(&id);

        let dir = self.op_store_path.join("views");
        let path = dir.join(&hex);
        write_bytes_if_missing(&path, data)?;
        Ok(id)
    }

    // ─── Operation prefix resolution ──────────────────────────────────

    pub fn resolve_operation_id_prefix_sync(&self, hex_prefix: &str) -> Result<PrefixResolution> {
        let mut matches: std::collections::HashSet<String> = std::collections::HashSet::new();
        let dir = self.op_store_path.join("operations");
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries {
                let entry = entry?;
                let file_name = entry.file_name();
                let file_name = file_name.to_string_lossy();
                if file_name.starts_with(hex_prefix) {
                    matches.insert(file_name.to_string());
                }
            }
        }
        let packed = self.catalog.operation_ids_with_prefix(hex_prefix);
        matches.extend(packed.iter().map(|id| to_hex(id)));
        let mut matches: Vec<String> = matches.into_iter().collect();
        matches.sort();
        match matches.len() {
            0 => Ok(PrefixResolution::NoMatch),
            1 => {
                let id_bytes = from_hex(&matches[0])?;
                Ok(PrefixResolution::SingleMatch(id_bytes))
            }
            _ => Ok(PrefixResolution::Ambiguous),
        }
    }

    // ─── Heads management ─────────────────────────────────────────────

    /// Read the head state. A read only reads: it does not reconcile.
    ///
    /// A client reads the heads in the middle of a command. A merge here would
    /// move the version under that command, which then has to repeat its
    /// transaction and rewrites the same change a second time: the change ID
    /// becomes divergent. Several heads are a normal state. Each jj client
    /// merges them and publishes the merge.
    pub fn get_heads_sync(&self) -> Result<HeadsState> {
        let _reads = self.lock_heads()?;
        let metadata = self.read_heads_metadata()?;
        let heads = self.read_jj_op_heads()?;

        // The workspace entries are reported as recorded. A client uses its own
        // entry to find the operation its working copy was written at, and that
        // operation is not always a head — dropping it makes the client load a
        // repo that its own working copy is a sibling of.
        Ok(HeadsState {
            version: metadata.version,
            heads,
            workspace_heads: metadata.workspace_heads,
        })
    }

    /// Publish an uploaded operation as a head.
    ///
    /// `expected_version` is the version that the client saw. Any version that
    /// this repository has had will do: the operation takes the place of its
    /// parents only, so what came after them stays, and the server merges the
    /// two. A client that got a refusal would send the same operation again
    /// with the newer version, to the same effect. Only a version from the
    /// future is refused, because it comes from another repository or from a
    /// history that the bucket has lost.
    pub fn update_op_heads_sync(
        &self,
        new_id: Vec<u8>,
        expected_version: u64,
        workspace_id: Option<String>,
        caller: impl Into<Caller>,
    ) -> Result<UpdateResult> {
        let new_op_id = OperationId::new(new_id);
        check_operation_id(&new_op_id)?;
        let Caller { authority, peer } = caller.into();
        let published = self.publish(peer, Turn::Upload, move |repository, draft| {
            if expected_version > draft.version {
                return Ok(false);
            }
            repository.plan_upload(draft, &new_op_id, workspace_id.as_deref(), &authority)?;
            Ok(true)
        });
        let (ok, state) = match published {
            Ok(published) => published,
            // This is what a client repeats on its own.
            Err(error) if matches!(error.downcast_ref(), Some(HostBusy::Overtaken)) => {
                (false, Arc::new(self.get_heads_sync()?))
            }
            Err(error) => return Err(error),
        };
        Ok(UpdateResult {
            ok,
            heads: head_ids_for_wire(&state.heads),
            version: state.version,
            workspace_heads: state.workspace_heads.clone(),
        })
    }

    fn plan_upload(
        &self,
        draft: &mut Draft,
        new: &OperationId,
        workspace_id: Option<&str>,
        authority: &PublishAuthority,
    ) -> Result<()> {
        // An operation below the present heads must not become a head again:
        // its WAL entry can be gone, and a merge would bring back an old state.
        // The client only repeats a publish whose answer it did not get.
        let is_head = draft.heads().contains(new);
        if !is_head && (draft.has_arrived(new) || self.is_operation_published(new)?) {
            tracing::debug!(operation = %new.hex(), "operation is already published");
            return Ok(());
        }

        // Only its parents: a head that the client wants to drop for another
        // reason, as `jj op abandon` does, may hold what the bucket has nowhere
        // else.
        let parents = self.operation_parents(new)?;

        // ── The scope check ──
        //
        // Before anything durable happens. A workspace token is checked against
        // what its operation does to the view; the admin token is the integrator
        // and is not.
        if let Some(scoped_workspace) = authority.workspace() {
            self.check_publish_scope(scoped_workspace, new, draft.heads())?;
        }

        if let Some(workspace) = workspace_id.filter(|id| !id.is_empty()) {
            draft
                .workspace_heads
                .insert(workspace.to_string(), new.hex());
        }
        draft.add(new.clone(), &parents);
        Ok(())
    }

    /// The parents of an uploaded operation, as its file names them.
    fn operation_parents(&self, id: &OperationId) -> Result<Vec<OperationId>> {
        let data = self.get_operation_sync(id.as_bytes()).map_err(|error| {
            match error.is::<NotFound>() {
                true => record::missing(&(RecordKind::Operation, id.to_bytes())),
                false => error,
            }
        })?;
        let (_, operation) = ids::operation_with_id(&data)?;
        check_operation(&operation)?;
        Ok(operation.parents)
    }

    /// A new subscriber on `/api/events`.
    pub fn subscribe_heads(&self) -> broadcast::Receiver<u64> {
        self.heads_events.subscribe()
    }

    /// A new subscriber on the forge event stream.
    pub fn subscribe_forge_events(&self) -> broadcast::Receiver<ForgeEvent> {
        self.forge_events.subscribe()
    }

    /// Tell every watcher that the head set moved.
    ///
    /// The event carries the version and nothing else. A watcher answers it
    /// by reading `/api/heads`, which is why a wake-up that is dropped, or
    /// coalesced with the one behind it, costs a watcher nothing.
    fn notify_watchers(&self, version: u64) {
        match self.heads_events.send(version) {
            Ok(watchers) => {
                tracing::trace!(watchers, version, "woke watchers");
            }
            // No subscribers is the normal case, not a failure.
            Err(_) => tracing::trace!(version, "no watchers to wake"),
        }
        let _ = self.forge_events.send(ForgeEvent::HeadsUpdated { version });
    }

    /// Describe the materialized backend without imposing a transport protocol.
    pub fn info(&self) -> RepositoryInfo {
        let backend = self.store.backend();
        RepositoryInfo {
            commit_id_length: backend.commit_id_length() as u32,
            change_id_length: backend.change_id_length() as u32,
            root_commit_id: to_hex(backend.root_commit_id().as_bytes()),
            root_change_id: to_hex(backend.root_change_id().as_bytes()),
            empty_tree_id: to_hex(backend.empty_tree_id().as_bytes()),
            root_operation_id: to_hex(&[0u8; 64]),
        }
    }

    fn lock_heads(&self) -> Result<MutexGuard<'_, ()>> {
        self.heads_lock.lock().map_err(|_| publish::poisoned())
    }

    fn read_heads_metadata(&self) -> Result<HeadsMetadata> {
        let bytes = fs::read(self.tandem_dir.join("heads.json"))?;
        let metadata = serde_json::from_slice(&bytes)?;
        Ok(metadata)
    }

    fn write_heads_metadata(&self, metadata: &HeadsMetadata) -> Result<()> {
        // A full disk must not leave half a file: nothing can follow the bucket
        // without it.
        storage_v2::write_bytes_overwrite(
            &self.tandem_dir.join("heads.json"),
            &serde_json::to_vec_pretty(metadata)?,
        )
    }
}

// ─── Data types ───────────────────────────────────────────────────────────────

pub struct UpdateResult {
    pub ok: bool,
    pub heads: Vec<Vec<u8>>,
    pub version: u64,
    pub workspace_heads: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HeadsMetadata {
    version: u64,
    #[serde(default)]
    workspace_heads: BTreeMap<String, String>, // hex-encoded
}

pub struct HeadsState {
    pub version: u64,
    pub heads: Vec<String>, // hex-encoded op IDs from jj-lib op-heads store
    pub workspace_heads: BTreeMap<String, String>, // hex-encoded
}

// ─── Helpers ──────────────────────────────────────────────────────────────────

/// Keep the operations nothing else in the set descends from, oldest first,
/// and never let an operation that just arrived be the oldest.
///
/// Both halves of the first part come from `jj_lib::op_heads_store::
/// resolve_op_heads`, which is the reference implementation for this:
/// ancestors are dropped so that no operation is ever merged with its own
/// descendant, and what is left is ordered by end time so the merge starts
/// from the oldest state and applies the later ones onto it.
/// `merge_operations` takes the first entry as the base, so the order is not
/// cosmetic.
///
/// The base is not merely a starting point. When both sides move the same
/// workspace's working-copy pointer and their common ancestor knows nothing
/// about that workspace, jj has no ancestry argument to settle it with and
/// keeps the base side's answer (`MutableRepo::merge_wc_commit`). So whoever
/// is the base decides who a workspace belongs to — and the end time deciding
/// that is a *client's* clock. A machine whose clock is behind could publish
/// an operation that becomes the base of every merge and hand every contested
/// workspace to itself; the case that matters is a clone that died between the
/// two operations it publishes, whose leftover points the name at an empty
/// commit. Winning that merge would replace a workspace's last published
/// snapshot with an empty tree.
///
/// `arriving` are the operations this publish is adding, and they are pinned
/// last, in their order: what was already settled stays settled, and a head
/// that has only just turned up merges onto it rather than under it. See
/// `tests/integration/clone.rs::a_clone_killed_between_its_two_operations_does_not_cost_the_next_one_its_files`.
fn order_op_heads(
    operations: Vec<jj_lib::operation::Operation>,
    arriving: &[OperationId],
) -> Result<Vec<jj_lib::operation::Operation>> {
    let heads = jj_lib::dag_walk::heads_ok(
        operations.into_iter().map(Ok),
        |op: &jj_lib::operation::Operation| op.id().clone(),
        |op: &jj_lib::operation::Operation| match pollster::block_on(op.parents()) {
            Ok(parents) => parents.into_iter().map(Ok).collect(),
            Err(err) => vec![Err(err)],
        },
    )
    .map_err(|e: jj_lib::op_store::OpStoreError| anyhow!("walk operation parents: {e}"))?;

    let mut heads: Vec<_> = heads.into_iter().collect();
    heads.sort_by_key(|op| {
        (
            // `None`, which is what all settled heads have, sorts first.
            arriving.iter().position(|id| op.id() == id),
            op.metadata().time.end.timestamp,
            // The heads come out of a hash set. Without a last word, operations
            // of one millisecond would merge in another order at every open.
            op.id().clone(),
        )
    });
    Ok(heads)
}

/// Write a content-addressed file, once.
///
/// Requests now run in parallel, so two clients can write the same operation
/// at the same moment while a third reads it. The write therefore lands in a
/// scratch file and is renamed into place: a reader sees either no file or
/// the whole file, never half of one.
fn write_bytes_if_missing(path: &Path, bytes: &[u8]) -> Result<()> {
    if path.exists() {
        return Ok(());
    }
    let Some(parent) = path.parent() else {
        bail!(
            "cannot write {} — it has no parent directory",
            path.display()
        );
    };
    fs::create_dir_all(parent)?;

    static SCRATCH_SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let scratch = parent.join(format!(
        ".{}.{}.{}.tmp",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id(),
        SCRATCH_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    fs::write(&scratch, bytes)?;
    match fs::rename(&scratch, path) {
        Ok(()) => Ok(()),
        Err(err) => {
            let _ = fs::remove_file(&scratch);
            Err(err.into())
        }
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn operation_with_parents(parents: Vec<OperationId>) -> jj_lib::op_store::Operation {
        let now = jj_lib::backend::Timestamp::now();
        jj_lib::op_store::Operation {
            view_id: jj_lib::op_store::ViewId::new(vec![0; 64]),
            parents,
            metadata: jj_lib::op_store::OperationMetadata {
                time: jj_lib::op_store::TimestampRange {
                    start: now,
                    end: now,
                },
                description: String::new(),
                hostname: String::new(),
                username: String::new(),
                is_snapshot: false,
                workspace_name: None,
                attributes: Default::default(),
            },
            commit_predecessors: None,
        }
    }

    #[test]
    fn publish_metadata_bounds_cover_operation_and_duplicated_parents() {
        let operation =
            operation_with_parents(vec![OperationId::new(vec![7; 64]); MAX_OPERATION_PARENTS]);
        assert!(validate_operation_publish_size(&vec![0; MAX_OPERATION_BYTES], &operation).is_ok());

        let too_many = operation_with_parents(vec![
            OperationId::new(vec![7; 64]);
            MAX_OPERATION_PARENTS + 1
        ]);
        assert!(validate_operation_publish_size(&[], &too_many).is_err());
        assert!(
            validate_operation_publish_size(&vec![0; MAX_OPERATION_BYTES + 1], &operation).is_err()
        );
    }

    #[test]
    fn a_repository_does_not_open_when_the_conditional_write_probe_fails() {
        let dir = TestTempDir::new("probe-failure");
        let bucket = dir.path().join("bucket");
        // A directory in the place of the probe object makes the write fail.
        let object = bucket.join("_tandem/conditional-put-probe");
        fs::create_dir_all(&object).unwrap();
        let settings = jj_lib::settings::UserSettings::from_config_and_home_dir(
            jj_lib::config::StackedConfig::with_defaults(),
            None,
        )
        .unwrap();
        let open = || Repository::new(&settings, dir.path().join("repo"), bucket.to_str());
        let error = open().err().expect("the probe cannot succeed");
        assert!(error.to_string().contains("probe bucket"), "{error}");

        fs::remove_dir(&object).unwrap();
        assert!(open().unwrap().bucket_conditional_put);
    }

    /// A head id that will not parse is dropped, not sent as an empty id.
    #[test]
    fn unreadable_head_ids_are_dropped_from_the_wire() {
        let heads = vec![
            "00ff".to_string(),
            "not-hex".to_string(),
            "abc".to_string(),
            "1234".to_string(),
        ];
        assert_eq!(
            head_ids_for_wire(&heads),
            vec![vec![0x00, 0xff], vec![0x12, 0x34]]
        );
    }

    struct TestTempDir {
        path: PathBuf,
    }

    impl TestTempDir {
        fn new(label: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "tandem-repository-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn run_git(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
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

    fn read_commit_tree_files(
        store: &Arc<jj_lib::store::Store>,
        commit_id: &CommitId,
    ) -> BTreeMap<String, Vec<u8>> {
        let commit = store.get_commit(commit_id).expect("read commit");
        let root_tree = commit.tree_ids().as_resolved().expect("resolved root tree");
        let mut files = BTreeMap::new();
        collect_tree_files(store, root_tree, "", &mut files);
        files
    }

    fn collect_tree_files(
        store: &Arc<jj_lib::store::Store>,
        tree_id: &TreeId,
        prefix: &str,
        files: &mut BTreeMap<String, Vec<u8>>,
    ) {
        let tree = pollster::block_on(store.backend().read_tree(RepoPath::root(), tree_id))
            .expect("read tree");
        for entry in tree.entries() {
            let name = entry.name().as_internal_str();
            let path = if prefix.is_empty() {
                name.to_string()
            } else {
                format!("{prefix}/{name}")
            };
            match entry.value() {
                jj_lib::backend::TreeValue::Tree(child) => {
                    collect_tree_files(store, child, &path, files)
                }
                jj_lib::backend::TreeValue::File { id, .. } => {
                    let mut reader =
                        pollster::block_on(store.backend().read_file(RepoPath::root(), id))
                            .expect("read file");
                    let mut bytes = Vec::new();
                    pollster::block_on(futures::io::AsyncReadExt::read_to_end(
                        &mut reader,
                        &mut bytes,
                    ))
                    .expect("read file bytes");
                    files.insert(path, bytes);
                }
                jj_lib::backend::TreeValue::Symlink(_) => {}
                jj_lib::backend::TreeValue::GitSubmodule(_) => {}
            }
        }
    }

    #[test]
    fn import_local_git_preserves_history_and_cold_recovers_from_bucket() {
        let settings = jj_lib::settings::UserSettings::from_config_and_home_dir(
            jj_lib::config::StackedConfig::with_defaults(),
            None,
        )
        .expect("test settings");
        let root = TestTempDir::new("import-local-git");
        let source = root.path().join("source-git");
        fs::create_dir_all(&source).expect("create source dir");
        run_git(&source, &["init", "-q", "-b", "main"]);
        run_git(&source, &["config", "user.name", "Test User"]);
        run_git(&source, &["config", "user.email", "test@example.com"]);
        run_git(&source, &["config", "commit.gpgsign", "false"]);

        let first_hello = b"hello v1\x00\xff\n";
        let first_root = b"root v1\n";
        fs::create_dir_all(source.join("dir")).expect("create nested dir");
        fs::write(source.join("dir/hello.txt"), first_hello).expect("write first hello");
        fs::write(source.join("root.txt"), first_root).expect("write first root");
        run_git(&source, &["add", "--all"]);
        run_git(&source, &["commit", "-q", "-m", "first commit"]);
        run_git(&source, &["branch", "feature"]);
        let feature_tip = run_git(&source, &["rev-parse", "feature"])
            .trim()
            .to_string();

        let second_hello = b"hello v2\n";
        let second_root = b"root v2\n";
        let second_only = b"only on the second commit\n";
        fs::create_dir_all(source.join("dir/sub")).expect("create nested subdir");
        fs::write(source.join("dir/hello.txt"), second_hello).expect("write second hello");
        fs::write(source.join("root.txt"), second_root).expect("write second root");
        fs::write(source.join("dir/sub/only-second.txt"), second_only)
            .expect("write second-only file");
        run_git(&source, &["add", "--all"]);
        run_git(&source, &["commit", "-q", "-m", "second commit"]);
        let main_tip = run_git(&source, &["rev-parse", "main"]).trim().to_string();

        let bucket = root.path().join("bucket");
        fs::create_dir_all(&bucket).expect("create bucket dir");
        let bucket_spec = bucket.to_string_lossy().into_owned();
        let (imported, summary) = Repository::import_local_git(
            &settings,
            root.path().join("imported-repo"),
            Some(&bucket_spec),
            &source,
            None,
        )
        .expect("import local git repository");
        assert_eq!(summary.imported_bookmarks, vec!["feature", "main"]);
        assert_eq!(summary.head_commit_id.as_deref(), Some(main_tip.as_str()));
        drop(imported);

        let cold = Repository::new(
            &settings,
            root.path().join("cold-cache"),
            Some(&bucket_spec),
        )
        .expect("cold recover imported repository from bucket");
        let cold_repo = pollster::block_on(cold.repo_loader.load_at_head(None))
            .expect("load cold replayed repo at head");
        let bookmarks: BTreeMap<String, CommitId> = cold_repo
            .view()
            .local_bookmarks()
            .filter(|(_, target)| target.is_present())
            .map(|(name, target)| {
                (
                    name.as_str().to_string(),
                    target
                        .as_normal()
                        .expect("imported bookmark is not conflicted")
                        .clone(),
                )
            })
            .collect();
        assert_eq!(
            bookmarks.keys().cloned().collect::<Vec<_>>(),
            vec!["feature".to_string(), "main".to_string()]
        );
        assert_eq!(bookmarks["main"].hex(), main_tip);
        assert_eq!(bookmarks["feature"].hex(), feature_tip);
        assert_eq!(bookmarks["main"].hex(), summary.head_commit_id.unwrap());

        assert_eq!(
            cold_repo.view().wc_commit_ids().len(),
            1,
            "default workspace should point at the imported working-copy commit"
        );

        let main_commit = cold
            .store
            .get_commit(&bookmarks["main"])
            .expect("read main commit");
        assert_eq!(
            main_commit.parent_ids(),
            &[bookmarks["feature"].clone()],
            "main should keep its imported parent chain"
        );

        let expected_feature = BTreeMap::from([
            ("dir/hello.txt".to_string(), first_hello.to_vec()),
            ("root.txt".to_string(), first_root.to_vec()),
        ]);
        let expected_main = BTreeMap::from([
            ("dir/hello.txt".to_string(), second_hello.to_vec()),
            ("dir/sub/only-second.txt".to_string(), second_only.to_vec()),
            ("root.txt".to_string(), second_root.to_vec()),
        ]);
        assert_eq!(
            read_commit_tree_files(&cold.store, &bookmarks["feature"]),
            expected_feature
        );
        assert_eq!(
            read_commit_tree_files(&cold.store, &bookmarks["main"]),
            expected_main
        );
    }
}
