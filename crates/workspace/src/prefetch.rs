//! Bringing the objects of a checkout here in few round trips.
//!
//! jj writes a working copy by reading each tree and file on its own, which is
//! one request per object. These functions put the same objects into the
//! client cache first, so that those reads find them there. They only ever
//! save time: without them the checkout does its own reads, so a failure is
//! logged and the checkout goes on.

use std::sync::Arc;

use anyhow::{Context as _, Result};
use jj_lib::backend::TreeId;
use jj_lib::commit::Commit;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::store::Store;
use jj_lib::workspace::Workspace;
use jj_tandem_client::backend::TandemBackend;
use jj_tandem_client::FetchSummary;

/// Prefetch what a checkout of `commit` reads. `sparse` has jj's meaning: the
/// root path selects everything.
pub(crate) fn prefetch_commit(commit: &Commit, sparse: &[RepoPathBuf]) {
    let roots: Vec<TreeId> = commit.tree_ids().iter().cloned().collect();
    log_transfer(prefetch_roots(commit.store(), &roots, sparse));
}

/// Prefetch what `jj workspace update-stale` is about to check out here.
///
/// jj merges the operation heads itself, later. This looks at each head on its
/// own and publishes nothing.
pub async fn prefetch_stale_checkout(workspace: &Workspace) {
    if tandem_backend(workspace.repo_loader().store()).is_none() {
        return;
    }
    log_transfer(prefetch_heads(workspace).await);
}

async fn prefetch_heads(workspace: &Workspace) -> Result<FetchSummary> {
    let loader = workspace.repo_loader();
    let heads = loader.op_heads_store().get_op_heads().await?;
    if heads
        .iter()
        .all(|head| head == workspace.working_copy().operation_id())
    {
        return Ok(FetchSummary::default());
    }
    let mut roots = Vec::new();
    for head in &heads {
        let operation = loader.op_store().read_operation(head).await?;
        let view = loader.op_store().read_view(&operation.view_id).await?;
        if let Some(id) = view.wc_commit_ids.get(workspace.workspace_name()) {
            let commit = loader.store().get_commit_async(id).await?;
            roots.extend(commit.tree_ids().iter().cloned());
        }
    }
    let sparse = workspace.working_copy().sparse_patterns()?;
    prefetch_roots(loader.store(), &roots, sparse)
}

fn prefetch_roots(
    store: &Arc<Store>,
    roots: &[TreeId],
    sparse: &[RepoPathBuf],
) -> Result<FetchSummary> {
    tandem_backend(store)
        .context("the repository is not on a tandem server")?
        .client()
        .prefetch_trees(roots, sparse)
}

fn tandem_backend(store: &Arc<Store>) -> Option<&TandemBackend> {
    store.backend_impl::<TandemBackend>()
}

/// The one place that says how a batch transfer ended. A failure is not an
/// error here: every caller then reads what is left one object at a time.
pub(crate) fn log_transfer(result: Result<FetchSummary>) {
    match result {
        Ok(summary) => tracing::debug!(
            requests = summary.requests,
            objects = summary.objects,
            bytes = summary.bytes,
            refused = summary.refused,
            "fetched objects in batches"
        ),
        Err(error) => tracing::warn!(
            error = %format!("{error:#}"),
            "batch transfer failed; reading the rest one object at a time"
        ),
    }
}
