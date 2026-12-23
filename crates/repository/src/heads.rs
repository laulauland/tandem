//! What the live operation heads are, and the repository as they show it.
//!
//! jj's op-heads store is the authority. Nothing here writes to it: a read
//! never reconciles or publishes.

use anyhow::{anyhow, Result};
use jj_lib::commit::Commit;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::OperationId;
use jj_lib::ref_name::RefName;
use jj_lib::repo::ReadonlyRepo;
use std::sync::{Arc, MutexGuard};

use super::Repository;

impl Repository {
    /// The repository at its operation head, or at a merge of several heads.
    ///
    /// The merge is not made a head. jj's `load_at_head` would do that, but
    /// here it would let a read, or a publish that then fails, change the live
    /// heads ahead of the bucket. A publish on top of the merge replaces the
    /// merged heads itself, so `load_heads` returns them too.
    pub(super) fn load_head_repo(&self) -> Result<Arc<ReadonlyRepo>> {
        Ok(self.load_heads()?.1)
    }

    pub(super) fn load_heads(&self) -> Result<(Vec<OperationId>, Arc<ReadonlyRepo>)> {
        let mut heads = self.op_head_ids()?;
        if heads.len() != 1 {
            // Another thread may be replacing a head just now. A settled read
            // is worth the wait; one more merge would not be wrong.
            let _lock = pollster::block_on(self.op_heads_store.lock())
                .map_err(|e| anyhow!("lock op heads: {e}"))?;
            heads = self.op_head_ids()?;
        }
        if let [head] = &heads[..] {
            let repo = self.load_repo_at(head)?;
            return Ok((heads, repo));
        }

        // The merge is a new operation with its own time, and it may rebase
        // commits. Everybody who reads the same heads must see the same one.
        // Loading and merging may read the bucket, so the lock is not held for
        // them. Of several threads that merge the same heads, the first wins.
        if let Some(merge) = self.known_merge(&heads)? {
            let repo = self.load_repo_at(&merge)?;
            return Ok((heads, repo));
        }
        let operations = heads
            .iter()
            .map(|id| pollster::block_on(self.repo_loader.load_operation(id)))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| anyhow!("load operation head: {e}"))?;
        let (repo, _) = pollster::block_on(self.repo_loader.merge_operations(
            super::order_op_heads(operations, None)?,
            None,
            Some("reconcile divergent operations"),
            [],
        ))
        .map_err(|e| anyhow!("merge operation heads: {e}"))?;
        let first = self.remember_merge(&heads, repo.op_id())?;
        let repo = self.load_repo_at(&first)?;
        Ok((heads, repo))
    }

    /// The merge of exactly `heads` that readers see, if one is made.
    pub(super) fn known_merge(&self, heads: &[OperationId]) -> Result<Option<OperationId>> {
        let merged = self.merged_heads()?;
        Ok(merged
            .as_ref()
            .filter(|(of, _)| of == heads)
            .map(|(_, merge)| merge.clone()))
    }

    /// Make `new` the merge of `heads` that readers see, and return the one that
    /// they do see: another thread may have been first.
    pub(super) fn remember_merge(
        &self,
        heads: &[OperationId],
        new: &OperationId,
    ) -> Result<OperationId> {
        let mut merged = self.merged_heads()?;
        match &*merged {
            Some((of, first)) if of == heads => Ok(first.clone()),
            _ => {
                *merged = Some((heads.to_vec(), new.clone()));
                Ok(new.clone())
            }
        }
    }

    fn merged_heads(&self) -> Result<MutexGuard<'_, Option<(Vec<OperationId>, OperationId)>>> {
        self.merged_heads
            .lock()
            .map_err(|e| anyhow!("merged heads lock: {e}"))
    }

    pub(super) fn load_repo_at(&self, op_id: &OperationId) -> Result<Arc<ReadonlyRepo>> {
        pollster::block_on(async {
            let operation = self.repo_loader.load_operation(op_id).await?;
            self.repo_loader.load_at(&operation).await
        })
        .map_err(|e| anyhow!("load repository at operation {}: {e}", op_id.hex()))
    }

    pub(super) fn op_head_ids(&self) -> Result<Vec<OperationId>> {
        let mut ids = pollster::block_on(self.op_heads_store.get_op_heads())
            .map_err(|e| anyhow!("read op heads: {e}"))?;
        ids.sort();
        Ok(ids)
    }

    /// The commit a bookmark names. A conflicted bookmark names several, and to
    /// use one of them would drop the others without a word.
    pub(super) fn bookmark_commit(
        &self,
        repo: &ReadonlyRepo,
        name: &str,
    ) -> Result<Option<Commit>> {
        let target = repo.view().get_local_bookmark(RefName::new(name));
        let Some(id) = target.as_resolved() else {
            let commits: Vec<_> = target.present_adds().map(|id| id.hex()).collect();
            return Err(Self::invalid_request(format!(
                "bookmark {name} is conflicted: it names {}. Set it to one of these commits, or \
                 to a merge of them, and try again",
                commits.join(" and ")
            )));
        };
        id.as_ref()
            .map(|id| {
                self.store
                    .get_commit(id)
                    .map_err(|e| anyhow!("read commit {}: {e}", id.hex()))
            })
            .transpose()
    }
}
