//! TandemOpHeadsStore — jj-lib OpHeadsStore impl that routes head
//! management to a remote tandem server over HTTP.

use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use jj_lib::backend::BackendLoadError;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_heads_store::*;
use jj_lib::op_store::OperationId;
use jj_lib::settings::UserSettings;
use jj_tandem_jj::protos::simple_op_store::Operation;
use prost::Message as _;

use crate::env::env_flag_enabled;
use crate::http_client::TandemClient;
use crate::repo_link;
use crate::version_hint::VersionHint;

const CAS_MAX_ATTEMPTS: usize = 80;
const CAS_BACKOFF_BASE_MS: u64 = 2;
const CAS_BACKOFF_MAX_MS: u64 = 256;
const BENCH_DISABLE_OPTIMISTIC_VERSION_ENV: &str =
    "TANDEM_BENCH_DISABLE_OPTIMISTIC_OP_HEAD_VERSION_CACHE";
/// How far a head of a workspace is looked for behind the global one. Past it jj
/// does the walk, and pays for it with a publish.
const MAX_ANCESTOR_READS: usize = 1024;
const VERSION_CACHE_FILE: &str = "heads_version_cache";

/// OpHeadsStore implementation that proxies all reads/writes to a tandem server.
pub struct TandemOpHeadsStore {
    client: Arc<TandemClient>,
    workspace_id: String,
    version: VersionHint,
    optimistic_version_cache: bool,
    update_guard: Mutex<()>,
    pending_updates: AtomicUsize,
}

impl fmt::Debug for TandemOpHeadsStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TandemOpHeadsStore")
            .field("workspace_id", &self.workspace_id)
            .finish()
    }
}

fn cas_retry_backoff(attempt: usize, new_id: &[u8]) -> Duration {
    let shift = (attempt.saturating_sub(1)).min(5) as u32;
    let exp_ms = CAS_BACKOFF_BASE_MS.saturating_mul(1u64 << shift);
    let base_ms = exp_ms.min(CAS_BACKOFF_MAX_MS);
    let jitter_window = (base_ms / 2).max(1);
    let seed = new_id
        .iter()
        .fold(0u64, |acc, b| acc.wrapping_mul(131).wrapping_add(*b as u64));
    let jitter_ms = seed.wrapping_add(attempt as u64) % jitter_window;
    Duration::from_millis(base_ms + jitter_ms)
}

fn optimistic_version_cache_enabled() -> bool {
    !env_flag_enabled(BENCH_DISABLE_OPTIMISTIC_VERSION_ENV)
}

fn version_hint(store_path: &Path, optimistic: bool) -> VersionHint {
    VersionHint::new(optimistic.then(|| store_path.join(VERSION_CACHE_FILE)))
}

struct PendingUpdateGuard<'a> {
    pending_updates: &'a AtomicUsize,
}

impl Drop for PendingUpdateGuard<'_> {
    fn drop(&mut self) {
        self.pending_updates.fetch_sub(1, Ordering::SeqCst);
    }
}

impl TandemOpHeadsStore {
    /// Initialize a new tandem op heads store (called during workspace init).
    pub fn init(
        store_path: &Path,
        server_addr: &str,
        workspace_id: &str,
    ) -> Result<Self, jj_lib::backend::BackendInitError> {
        repo_link::write_link(store_path, server_addr)?;
        std::fs::write(store_path.join(repo_link::WORKSPACE_ID_FILE), workspace_id)
            .map_err(|e| jj_lib::backend::BackendInitError(e.into()))?;

        let client = TandemClient::connect(server_addr)
            .map_err(|e| jj_lib::backend::BackendInitError(e.into()))?;
        let optimistic_version_cache = optimistic_version_cache_enabled();

        Ok(Self {
            client,
            workspace_id: workspace_id.to_string(),
            version: version_hint(store_path, optimistic_version_cache),
            optimistic_version_cache,
            update_guard: Mutex::new(()),
            pending_updates: AtomicUsize::new(0),
        })
    }

    /// Load an existing tandem op heads store from `store_path`.
    pub fn load(_settings: &UserSettings, store_path: &Path) -> Result<Self, BackendLoadError> {
        let server_addr = repo_link::read_server_address(store_path)?;
        let client = TandemClient::connect(&server_addr).map_err(|e| BackendLoadError(e.into()))?;
        Self::from_client(client, store_path)
    }

    pub(crate) fn from_client(
        client: Arc<TandemClient>,
        store_path: &Path,
    ) -> Result<Self, BackendLoadError> {
        let workspace_id = repo_link::read_workspace_id(store_path)?;
        let optimistic_version_cache = optimistic_version_cache_enabled();
        Ok(Self {
            client,
            workspace_id,
            version: version_hint(store_path, optimistic_version_cache),
            optimistic_version_cache,
            update_guard: Mutex::new(()),
            pending_updates: AtomicUsize::new(0),
        })
    }

    /// Mostly from the local cache, where the history that others wrote is
    /// already.
    fn operation(&self, id: &[u8]) -> Option<Operation> {
        let data = self.client.get_operation(id).ok()?;
        Operation::decode(&*data).ok()
    }
}

/// The heads that jj resolves when it loads the repository for a workspace.
///
/// The head of the workspace is one of them, or else a command could load the
/// repository at an operation that its working copy has not seen. It is left out
/// only if the global head has seen it. jj would find that too: with two heads
/// it asks for the heads again, walks their ancestors, and publishes the result.
/// So a walk here costs no more reads than the one that it replaces, also for a
/// client without a cache.
fn heads_for_workspace(
    mut heads: Vec<Vec<u8>>,
    workspace_head: Option<&Vec<u8>>,
    read: impl Fn(&[u8]) -> Option<Operation>,
) -> Vec<OperationId> {
    if let Some(workspace_head) = workspace_head.filter(|head| !heads.contains(head)) {
        let is_seen = matches!(&heads[..], [only] if has_ancestor(only, workspace_head, read));
        if !is_seen {
            heads.push(workspace_head.clone());
        }
    }
    heads.into_iter().map(OperationId::new).collect()
}

/// Whether `ancestor` is found behind the operation `id`. `false` can also mean
/// that the search met its limit or an operation that it cannot read. It does
/// not go on after that: a server that does not answer must not be asked for
/// each sibling.
///
/// The search is by breadth, because the server names the heads of all
/// workspaces as parents each time it merges.
fn has_ancestor(id: &[u8], ancestor: &Vec<u8>, read: impl Fn(&[u8]) -> Option<Operation>) -> bool {
    let mut seen = HashSet::new();
    let mut pending = VecDeque::from([id.to_vec()]);
    for _ in 0..MAX_ANCESTOR_READS {
        let Some(id) = pending.pop_front() else { break };
        let Some(operation) = read(&id) else { break };
        if operation.parents.contains(ancestor) {
            return true;
        }
        for parent in operation.parents {
            if seen.insert(parent.clone()) {
                pending.push_back(parent);
            }
        }
    }
    false
}

#[async_trait]
impl OpHeadsStore for TandemOpHeadsStore {
    fn name(&self) -> &str {
        "tandem_op_heads_store"
    }

    async fn update_op_heads(
        &self,
        old_ids: &[OperationId],
        new_id: &OperationId,
    ) -> Result<(), OpHeadsStoreError> {
        let old_bytes: Vec<Vec<u8>> = old_ids.iter().map(|id| id.as_bytes().to_vec()).collect();
        let new_bytes = new_id.as_bytes().to_vec();

        let pending_now = self.pending_updates.fetch_add(1, Ordering::SeqCst) + 1;
        let queue_depth = pending_now.saturating_sub(1);
        let _pending_guard = PendingUpdateGuard {
            pending_updates: &self.pending_updates,
        };

        // Guard head updates per workspace instance so retries for a single
        // workspace remain ordered and measurable.
        let _ordering_guard = self.update_guard.lock().expect("update guard lock");

        // Retry loop for CAS conflicts. Start with a cached version when
        // available to avoid an unconditional get_heads() RTT on hot commit paths.
        let mut expected_version = if self.optimistic_version_cache {
            if let Some(version) = self.version.get() {
                version
            } else {
                let state =
                    self.client
                        .get_heads_state()
                        .map_err(|e| OpHeadsStoreError::Write {
                            new_op_id: new_id.clone(),
                            source: e.into(),
                        })?;
                self.version.observe(state.version);
                state.version
            }
        } else {
            let state = self
                .client
                .get_heads_state()
                .map_err(|e| OpHeadsStoreError::Write {
                    new_op_id: new_id.clone(),
                    source: e.into(),
                })?;
            self.version.observe(state.version);
            state.version
        };

        let mut cas_retries = 0usize;
        let mut saw_contention = false;
        let started_at = Instant::now();

        for attempt in 1..=CAS_MAX_ATTEMPTS {
            let result = self
                .client
                .update_op_heads(&old_bytes, &new_bytes, expected_version, &self.workspace_id)
                .map_err(|e| {
                    tracing::error!(
                        rpc_method = "updateOpHeads",
                        workspace_id = %self.workspace_id,
                        attempt,
                        cas_retries,
                        queue_depth,
                        latency_ms = started_at.elapsed().as_millis() as u64,
                        error = %e,
                        "op-head update failed"
                    );
                    OpHeadsStoreError::Write {
                        new_op_id: new_id.clone(),
                        source: e.into(),
                    }
                })?;

            if result.ok {
                if saw_contention {
                    self.version.forget();
                } else {
                    self.version.observe(result.version);
                }
                tracing::debug!(
                    rpc_method = "updateOpHeads",
                    workspace_id = %self.workspace_id,
                    attempt,
                    cas_retries,
                    queue_depth,
                    latency_ms = started_at.elapsed().as_millis() as u64,
                    "op-head update succeeded"
                );
                return Ok(());
            }

            cas_retries += 1;
            saw_contention = true;
            expected_version = result.version;
            if attempt == CAS_MAX_ATTEMPTS {
                break;
            }

            let backoff = cas_retry_backoff(attempt, &new_bytes);
            tracing::warn!(
                rpc_method = "updateOpHeads",
                workspace_id = %self.workspace_id,
                attempt,
                cas_retries,
                queue_depth,
                latency_ms = started_at.elapsed().as_millis() as u64,
                backoff_ms = backoff.as_millis() as u64,
                "CAS contention detected; retrying"
            );
            std::thread::sleep(backoff);
        }

        tracing::error!(
            rpc_method = "updateOpHeads",
            workspace_id = %self.workspace_id,
            attempt = CAS_MAX_ATTEMPTS,
            cas_retries,
            queue_depth,
            latency_ms = started_at.elapsed().as_millis() as u64,
            "CAS retry limit exceeded"
        );

        self.version.forget();

        Err(OpHeadsStoreError::Write {
            new_op_id: new_id.clone(),
            source: anyhow::anyhow!("CAS retry limit exceeded after {CAS_MAX_ATTEMPTS} attempts")
                .into(),
        })
    }

    async fn get_op_heads(&self) -> Result<Vec<OperationId>, OpHeadsStoreError> {
        let state = self
            .client
            .get_heads_state()
            .map_err(|e| OpHeadsStoreError::Read(e.into()))?;
        // First, because the next call can take long, and a save can use this.
        self.version.observe(state.version);
        self.client.prefetch_history(&state, &self.workspace_id);
        let workspace_head_present = state.workspace_heads.contains_key(&self.workspace_id);
        let effective_heads = heads_for_workspace(
            state.heads.clone(),
            state.workspace_heads.get(&self.workspace_id),
            |id| self.operation(id),
        );
        tracing::debug!(
            rpc_method = "getHeads",
            workspace_id = %self.workspace_id,
            server_heads = state.heads.len(),
            workspace_heads = state.workspace_heads.len(),
            workspace_head_present,
            effective_heads = effective_heads.len(),
            "loaded op heads for workspace"
        );
        Ok(effective_heads)
    }

    async fn lock(&self) -> Result<Box<dyn OpHeadsStoreLock + '_>, OpHeadsStoreError> {
        Ok(Box::new(NoopLock))
    }
}

/// No-op lock — tandem uses server-side CAS instead of client-side locking.
struct NoopLock;

impl OpHeadsStoreLock for NoopLock {}

#[cfg(test)]
mod tests;
