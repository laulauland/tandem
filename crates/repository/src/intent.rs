//! How the server publishes an operation of its own: a land or a bookmark
//! change.
//!
//! An intent owns the objects it publishes. They never pass through the buffer
//! that holds client uploads, so an intent that fails has nothing to undo, and
//! an intent that succeeds cannot carry off somebody else's objects.

use anyhow::{anyhow, bail, Context as _, Result};
use jj_lib::backend::{CommitId, TreeId, TreeValue};
use jj_lib::commit::Commit;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::OperationId;
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use jj_lib::repo_path::RepoPath;
use jj_lib::transaction::Transaction;
use jj_tandem_wal as wal;
use std::collections::HashSet;
use std::sync::{Arc, MutexGuard};

use super::bucket::{encoded_record_len, object_kind_for_record, PendingBlobs, StagingBudget};
use super::{HeadsMetadata, Repository};

/// Host staging bytes held for as long as this value lives.
struct Reservation {
    budget: Arc<StagingBudget>,
    bytes: usize,
}

impl Reservation {
    fn grow(&mut self, bytes: usize) -> Result<()> {
        self.budget.reserve(bytes)?;
        self.bytes += bytes;
        Ok(())
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.budget.release(self.bytes);
    }
}

/// The objects of one intent, read and ready for its WAL entry. Dropping it,
/// on any path, gives back everything it holds.
pub(super) struct StagedBatch {
    records: Vec<wal::WalRecord>,
    encoded_bytes: usize,
    encoded_limit: usize,
    reservation: Reservation,
}

impl StagedBatch {
    fn empty(budget: Arc<StagingBudget>, encoded_limit: usize) -> Self {
        Self {
            records: Vec::new(),
            encoded_bytes: 0,
            encoded_limit,
            reservation: Reservation { budget, bytes: 0 },
        }
    }

    fn push(&mut self, record: wal::WalRecord) -> Result<()> {
        let encoded_bytes = self.encoded_bytes + encoded_record_len(&record);
        if encoded_bytes > self.encoded_limit {
            bail!(
                "this change needs more than {} encoded bytes of objects in one publish; \
                 publish it in smaller parts",
                self.encoded_limit
            );
        }
        self.reservation.grow(record.data.len())?;
        self.encoded_bytes = encoded_bytes;
        self.records.push(record);
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn records(&self) -> &[wal::WalRecord] {
        &self.records
    }
}

type ObjectKey = (wal::RecordKind, Vec<u8>);

impl Repository {
    /// Read everything `head` needs that `known_repo` does not have.
    pub(super) fn stage_commits(
        &self,
        head: &Commit,
        known_repo: &ReadonlyRepo,
    ) -> Result<StagedBatch> {
        let mut batch = self.empty_batch()?;
        for (kind, id) in self.objects_to_publish(head, known_repo)? {
            let name = object_kind_for_record(kind).context("a view or operation is no object")?;
            let data = self
                .get_object_sync(name, &id)
                .with_context(|| format!("read {name} object for WAL staging"))?;
            batch.push(wal::WalRecord { kind, id, data })?;
        }
        Ok(batch)
    }

    pub(super) fn empty_batch(&self) -> Result<StagedBatch> {
        let pending = self.pending_uploads()?;
        Ok(StagedBatch::empty(
            pending.host_budget(),
            pending.encoded_limit(),
        ))
    }

    /// Decide which objects a publish of `head` has to write: each commit that
    /// `known_repo` does not index, with its complete trees.
    ///
    /// This is the only place that makes this decision.
    fn objects_to_publish(
        &self,
        head: &Commit,
        known_repo: &ReadonlyRepo,
    ) -> Result<Vec<ObjectKey>> {
        let mut objects = Vec::new();
        let mut seen: HashSet<ObjectKey> = HashSet::new();
        let mut commits = vec![head.id().clone()];
        while let Some(commit_id) = commits.pop() {
            if commit_id == *self.store.root_commit_id() || self.is_known(known_repo, &commit_id)? {
                continue;
            }
            let key = (wal::RecordKind::Commit, commit_id.as_bytes().to_vec());
            if !seen.insert(key.clone()) {
                continue;
            }
            let commit = self
                .store
                .get_commit(&commit_id)
                .map_err(|e| anyhow!("read commit {} for staging: {e}", commit_id.hex()))?;
            for tree_id in commit.tree_ids().iter() {
                self.add_tree_objects(tree_id, &mut seen, &mut objects)?;
            }
            objects.push(key);
            commits.extend(commit.parent_ids().iter().cloned());
        }
        Ok(objects)
    }

    fn is_known(&self, known_repo: &ReadonlyRepo, commit_id: &CommitId) -> Result<bool> {
        pollster::block_on(known_repo.index().has_id(commit_id))
            .map_err(|e| anyhow!("check index for commit {}: {e}", commit_id.hex()))
    }

    fn add_tree_objects(
        &self,
        root: &TreeId,
        seen: &mut HashSet<ObjectKey>,
        objects: &mut Vec<ObjectKey>,
    ) -> Result<()> {
        let mut trees = vec![root.clone()];
        while let Some(tree_id) = trees.pop() {
            let key = (wal::RecordKind::Tree, tree_id.as_bytes().to_vec());
            if !seen.insert(key.clone()) {
                continue;
            }
            objects.push(key);
            let tree =
                pollster::block_on(self.store.backend().read_tree(RepoPath::root(), &tree_id))
                    .map_err(|e| anyhow!("read tree {}: {e}", tree_id.hex()))?;
            for entry in tree.entries() {
                let key = match entry.value() {
                    TreeValue::Tree(child) => {
                        trees.push(child.clone());
                        continue;
                    }
                    TreeValue::File { id, .. } => (wal::RecordKind::File, id.as_bytes().to_vec()),
                    TreeValue::Symlink(id) => (wal::RecordKind::Symlink, id.as_bytes().to_vec()),
                    TreeValue::GitSubmodule(_) => continue,
                };
                if seen.insert(key.clone()) {
                    objects.push(key);
                }
            }
        }
        Ok(())
    }

    /// Publish `tx` with the objects it needs, in place of the heads that
    /// `load_heads` gave with its base. The caller has held the repository lock
    /// since before that. Returns the new heads version once the bucket has committed it.
    pub(super) fn publish_transaction_sync(
        &self,
        tx: Transaction,
        description: &str,
        objects: StagedBatch,
        replaced: &[OperationId],
    ) -> Result<u64> {
        let operation = pollster::block_on(tx.write(description.to_string()))
            .map_err(|e| anyhow!("write transaction: {e}"))?
            .leave_unpublished()
            .operation()
            .clone();
        let new_op_id = operation.id().clone();
        let new_hex = new_op_id.hex();
        let metadata = self.read_heads_metadata()?;
        let next_version = metadata
            .version
            .checked_add(1)
            .context("heads version exhausted")?;
        let next_workspace_heads = metadata.workspace_heads.clone();
        let prospective_heads = self.prospective_op_heads(replaced, &new_op_id)?;

        // The reservation lasts as long as the records are in memory.
        let StagedBatch {
            records,
            reservation: _reservation,
            ..
        } = objects;
        self.write_batch_wal_entry(&new_hex, records)
            .context("write WAL entry before acknowledging forge intent")?;
        if self.inject_index_conflict()
            || !self.publish_index(next_version, &prospective_heads, &next_workspace_heads)?
        {
            self.index_conflict_result(metadata)?;
            return Err(anyhow!(
                "bucket index changed concurrently while publishing forge intent; retry"
            ));
        }

        pollster::block_on(self.op_heads_store.update_op_heads(replaced, &new_op_id))
            .map_err(|e| anyhow!("publish transaction operation: {e}"))?;

        let reconciled = match self.reconcile_jj_op_heads(&next_workspace_heads, Some(&new_op_id)) {
            Ok(heads) => heads,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "could not reconcile heads after forge intent; acknowledging published set"
                );
                self.read_jj_op_heads()?
            }
        };
        let next_metadata = HeadsMetadata {
            version: next_version,
            workspace_heads: next_workspace_heads.clone(),
        };
        self.write_heads_metadata(&next_metadata)?;
        if reconciled != prospective_heads {
            let _ = self.publish_derived_heads(
                next_version,
                &reconciled,
                &prospective_heads,
                &next_workspace_heads,
            );
        }
        self.notify_watchers(next_version);
        Ok(next_version)
    }

    fn pending_uploads(&self) -> Result<MutexGuard<'_, PendingBlobs>> {
        self.pending_blobs
            .lock()
            .map_err(|e| anyhow!("pending blobs lock: {e}"))
    }
}
