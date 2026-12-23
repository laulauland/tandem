//! Merges the operation heads that a group of publishes would leave.
//!
//! `RepoLoader::merge_operations` finds the base of each merge by a walk down
//! from the heads. While workspaces save at the same time, that walk has no end
//! before the root operation: some branch is always open. So its cost grows with
//! the history and, with each head, once more. The server knows which operations
//! are below the heads that the bucket has, so a walk down from a new head can
//! stop at the first of them.
//!
//! One case still has the cost of jj. A client that merged operations itself
//! meets the seen history in several places. The base is then the merge of
//! these, and jj makes it with its own walk: the reads grow with the history.

use anyhow::{anyhow, bail, Context as _, Result};
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::OperationId;
use jj_lib::operation::Operation;
use jj_lib::transaction::Transaction;
use std::collections::{BTreeMap, BTreeSet, HashSet};

use super::{by_end_time, order_op_heads, record, Repository};
use jj_tandem_protocol::hex::from_hex;
use jj_tandem_wal as wal;

const MERGE: &str = "reconcile divergent operations";

/// The operation heads around one group of publishes.
pub(super) struct HeadChange<'a> {
    /// The heads before the group.
    pub before: &'a [OperationId],
    /// The heads after it, not merged.
    pub after: &'a [OperationId],
    /// The operations of the group, in the order of their plans.
    pub arriving: &'a [OperationId],
}

/// The workspace records whose operation the heads have not seen: an older server
/// could stop between two writes. The record is then the only place that names
/// the operation. This server leaves no such record, so it looks for them one
/// time, and keeps what it found together with the heads.
#[derive(Default)]
pub(super) struct Unseen {
    /// Operations that can be published. They count as heads, and the next
    /// publish puts them below the published ones.
    pub lost: Vec<OperationId>,
    /// Workspaces whose operation this server cannot read, merge or store. As a
    /// head it would stop everybody, so only its workspace hears of it.
    pub unreadable: BTreeSet<String>,
}

/// The operations below the heads that are merged so far.
struct Seen<'a> {
    repository: &'a Repository,
    /// Those of them that the bucket does not have.
    unpublished: HashSet<OperationId>,
}

impl Seen<'_> {
    fn contains(&self, id: &OperationId) -> Result<bool> {
        Ok(self.unpublished.contains(id) || self.repository.is_operation_published(id)?)
    }

    /// Add `operation` and what is below it. Returns where its history meets the
    /// one that was seen before, which are its common ancestors with that.
    fn add(&mut self, operation: &Operation) -> Result<BTreeSet<OperationId>> {
        let mut meets = BTreeSet::new();
        let mut new = HashSet::from([operation.id().clone()]);
        let mut pending = vec![operation.clone()];
        while let Some(operation) = pending.pop() {
            for parent in operation.parent_ids() {
                if self.contains(parent)? {
                    meets.insert(parent.clone());
                } else if new.insert(parent.clone()) {
                    pending.push(self.repository.load_operation(parent)?);
                }
            }
        }
        self.unpublished.extend(new);
        Ok(meets)
    }
}

impl Repository {
    /// The heads of a group without divergence, as far as jj can merge them.
    /// Nothing is published: the caller does that, with the operations that they
    /// replace.
    pub(super) fn settle_heads(&self, change: &HeadChange) -> Vec<OperationId> {
        if change.after.len() <= 1 {
            return self.repair_placeholder_merges(change.after);
        }
        match self.reconcile_op_heads(change) {
            // Whoever made the merge, a head that settled a workspace on the
            // empty commit of an interrupted clone is repaired before it is
            // served. See `repair_merged_workspace_pointers`.
            Ok(settled) => self.repair_placeholder_merges(&[settled]),
            // Several op heads are a state that every jj client resolves on its
            // own.
            Err(error) => {
                tracing::warn!(
                    heads = change.after.len(),
                    error = %format!("{error:#}"),
                    "could not merge divergent operation heads; leaving them unmerged"
                );
                change.after.to_vec()
            }
        }
    }

    /// Merge the heads that a group leaves into one.
    ///
    /// ── Ancestors are not merged ──
    ///
    /// An operation that another one has seen is not a branch; it is the same
    /// branch seen earlier. A merge of the two would take a base that is older
    /// than the rewrites of the descendant. Then a commit that the descendant
    /// replaced comes back beside its replacement: two commits, one change ID, a
    /// divergent change.
    ///
    /// ── The first head is the base ──
    ///
    /// When both sides move the working-copy pointer of a workspace that their
    /// common ancestor does not know, jj keeps the answer of the base side
    /// (`MutableRepo::merge_wc_commit`). So the base decides who a workspace
    /// belongs to. What was settled is the base. The heads that only a workspace
    /// record names merge onto it first, then the operations of the group in
    /// their order, not in the order of the clocks of their clients. With another
    /// order, the leftover of a clone that died between its two operations could
    /// replace the last snapshot of a workspace with an empty tree. See
    /// `tests/integration/clone.rs::
    /// a_clone_killed_between_its_two_operations_does_not_cost_the_next_one_its_files`.
    fn reconcile_op_heads(&self, change: &HeadChange) -> Result<OperationId> {
        // The degrade of the caller, on demand. What a test looks at is the
        // state that it leaves, not which of the real causes produced it.
        if self.faults.take_reconcile_failure() {
            bail!("injected reconcile failure");
        }

        let mut seen = Seen {
            repository: self,
            unpublished: HashSet::new(),
        };
        let mut settled = self.load_operations(change.before)?;
        if settled.is_empty() {
            settled.push(pollster::block_on(self.repo_loader.root_operation()));
        }
        for operation in &settled {
            seen.add(operation)?;
        }
        let position = |id: &OperationId| change.arriving.iter().position(|new| new == id);
        let mut added = self.load_operations(change.after)?;
        added.sort_by_key(|operation| (position(operation.id()), by_end_time(operation)));

        tracing::debug!(
            before = settled.len(),
            heads = added.len(),
            "reconciling divergent operation heads"
        );
        let mut merge: Option<Transaction> = None;
        for operation in added {
            if seen.contains(operation.id())? {
                continue;
            }
            let meets = seen.add(&operation)?;
            let has_seen_all = settled.iter().all(|head| meets.contains(head.id()));
            if merge.is_none() && has_seen_all {
                settled = vec![operation];
                continue;
            }
            let transaction = match &mut merge {
                Some(transaction) => transaction,
                None => merge.insert(self.start_merge(std::mem::take(&mut settled))?),
            };
            let base = self.merge_with_jj(self.load_operations(&meets)?)?;
            pollster::block_on(transaction.merge_operation(&base, &operation))?;
            pollster::block_on(transaction.repo_mut().rebase_descendants())?;
        }
        let settled = match merge {
            Some(transaction) => pollster::block_on(transaction.write(MERGE))?
                .leave_unpublished()
                .operation()
                .clone(),
            None => self.merge_with_jj(settled)?,
        };
        Ok(settled.id().clone())
    }

    /// What the workspace records name and `heads` have not seen. `slot` is the
    /// one of the heads lock. This publishes nothing. An error means that the
    /// bucket is away, and the next caller looks again.
    pub(super) fn unseen<'a>(
        &self,
        slot: &'a mut Option<Unseen>,
        heads: &[OperationId],
        workspace_heads: &BTreeMap<String, String>,
    ) -> Result<&'a Unseen> {
        let unseen = match slot.take() {
            Some(unseen) => unseen,
            None => self.find_unseen(heads, workspace_heads)?,
        };
        Ok(slot.insert(unseen))
    }

    fn find_unseen(
        &self,
        heads: &[OperationId],
        workspace_heads: &BTreeMap<String, String>,
    ) -> Result<Unseen> {
        let mut unseen = Unseen::default();
        let mut heads = heads.to_vec();
        for (workspace, hex) in workspace_heads {
            match self.lost_head(&heads, hex) {
                Ok(None) => {}
                Ok(Some(id)) => {
                    unseen.lost.push(id.clone());
                    heads.push(id);
                }
                Err(error) => {
                    self.check_bucket_answers(&error)?;
                    tracing::warn!(
                        %workspace,
                        op_id = %hex,
                        error = %format!("{error:#}"),
                        "cannot serve the last operation of a workspace"
                    );
                    unseen.unreadable.insert(workspace.clone());
                }
            }
        }
        Ok(unseen)
    }

    /// Before a workspace gets a new record: if this server could not read what
    /// the old one names, look again, because the client may have sent what was
    /// missing. Returns the operation if it then has to be a head too. The caller
    /// holds the repository lock.
    pub(super) fn recover_unreadable(
        &self,
        workspace: &str,
        heads: &[OperationId],
        workspace_heads: &BTreeMap<String, String>,
    ) -> Result<Option<OperationId>> {
        let mut slot = self.lock_heads()?;
        let unseen = slot.as_mut();
        let Some(unseen) = unseen.filter(|unseen| unseen.unreadable.contains(workspace)) else {
            return Ok(None);
        };
        let Some(hex) = workspace_heads.get(workspace) else {
            return Ok(None);
        };
        if let Err(error) = self.lost_head(heads, hex) {
            self.check_bucket_answers(&error)?;
            return Err(error.context(format!(
                "nothing was published: workspace {workspace} has saved operation {hex}, which \
                 this server cannot take in, and a new operation would replace the only record \
                 of it; use another workspace name"
            )));
        }
        unseen.unreadable.remove(workspace);
        let id = OperationId::new(from_hex(hex)?);
        // It can be a head of the draft that is not published yet.
        if self.is_operation_published(&id)? {
            return Ok(None);
        }
        unseen.lost.push(id.clone());
        Ok(Some(id))
    }

    /// The operation of a record, if the heads have not seen it and can take it
    /// in. Fails if this server cannot read, merge or store it.
    fn lost_head(&self, heads: &[OperationId], hex: &str) -> Result<Option<OperationId>> {
        let id = OperationId::new(from_hex(hex)?);
        if heads.contains(&id) || self.is_operation_published(&id)? {
            return Ok(None);
        }
        self.check_publishable(&id)?;
        // Intents load the merge of all heads, so one that jj cannot merge would
        // stop each of them.
        self.reconcile_op_heads(&HeadChange {
            before: heads,
            after: &[heads, std::slice::from_ref(&id)].concat(),
            arriving: &[],
        })?;
        Ok(Some(id))
    }

    /// Fail if `error` can come from a bucket that is away. jj gives its errors
    /// as text, so this asks the bucket.
    fn check_bucket_answers(&self, error: &anyhow::Error) -> Result<()> {
        if !record::is_loss(error) {
            self.bucket
                .get_with_etag(wal::INDEX_KEY)
                .with_context(|| format!("compare a workspace record with the heads: {error:#}"))?;
        }
        Ok(())
    }

    fn start_merge(&self, settled: Vec<Operation>) -> Result<Transaction> {
        let base = self.merge_with_jj(settled)?;
        let repo = pollster::block_on(self.repo_loader.load_at(&base))?;
        Ok(repo.start_transaction())
    }

    /// The merge of operations that can be related in any way.
    fn merge_with_jj(&self, operations: Vec<Operation>) -> Result<Operation> {
        if let [operation] = &operations[..] {
            return Ok(operation.clone());
        }
        let heads = order_op_heads(operations)?;
        let merged = self
            .repo_loader
            .merge_operations(heads, None, Some(MERGE), []);
        Ok(pollster::block_on(merged)?.0.operation().clone())
    }

    fn load_operations<'a>(
        &self,
        ids: impl IntoIterator<Item = &'a OperationId>,
    ) -> Result<Vec<Operation>> {
        ids.into_iter().map(|id| self.load_operation(id)).collect()
    }

    fn load_operation(&self, id: &OperationId) -> Result<Operation> {
        pollster::block_on(self.repo_loader.load_operation(id))
            .map_err(|error| anyhow!(error))
            .with_context(|| format!("load operation {}", id.hex()))
    }
}
