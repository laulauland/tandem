//! The one step between new operation heads and the bucket index.
//!
//! [`Repository::make_restorable`] takes the heads that somebody wants to
//! publish, asks [`closure`](super::closure) which objects the bucket does not
//! have yet, and writes them in WAL entries. Only its result can be given to
//! `publish_index`, so no path can commit a head without this step.
//!
//! What the bucket has is known from evidence only: the checkpoint, and the
//! WAL entries below heads that the index named. An object on the local disk,
//! or in an entry that no indexed operation reaches, proves nothing.

use anyhow::{anyhow, bail, Context as _, Result};
use jj_lib::backend::{BackendError, CommitId, Tree, TreeId};
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::{OpStoreError, OperationId, OperationMetadata};
use jj_lib::operation::Operation;
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use jj_lib::repo_path::RepoPath;
use jj_tandem_jj::ids::is_root_operation_hex;
use jj_tandem_protocol::hex::{from_hex, to_hex};
use jj_tandem_wal::{self as wal, RecordKind};
use std::collections::{BTreeSet, HashSet, VecDeque};
use std::sync::{Arc, RwLockReadGuard, RwLockWriteGuard};

use super::bucket::{self, encoded_record_len, object_kind_for_record, StagingBudget};
use super::closure::{CommitNode, Delta, ObjectGraph, ObjectKey, Walk};
use super::record::{git_parents, is_loss, missing};
use super::storage_v2::{catalog_kind, KIND_OPERATION};
use super::Repository;

/// How many WAL entries the check after opening reads at the same time. The
/// staging budget does not count these reads, and an entry takes up to 64 MB
/// encoded and as much decoded.
const ENTRY_READERS: usize = 4;

/// How many WAL entries a publish writes at the same time.
const ENTRY_WRITERS: usize = 16;
/// Object bytes that a publish collects before it writes them. The entry that
/// goes over it can be as large as the format allows.
const ENTRIES_BYTES: usize = 16 * 1024 * 1024;

/// Operation heads whose complete contents are in WAL entries or a checkpoint.
/// They become evidence when the index names them, not earlier.
#[derive(Default)]
pub(super) struct RestorableHeads {
    heads: Vec<String>,
    operations: Vec<OperationId>,
    objects: Vec<ObjectKey>,
    /// Objects that got a good record in the place of a lossy or missing one.
    repaired: HashSet<ObjectKey>,
}

impl RestorableHeads {
    /// The heads to index, sorted.
    pub(super) fn heads(&self) -> &[String] {
        &self.heads
    }
}

/// What the checkpoint proves.
enum CheckpointEvidence {
    /// It says for each of its objects if the bucket has all that it names.
    Complete,
    /// It is from an old release and does not say that. These are the
    /// repositories at its heads.
    Old(Vec<Arc<ReadonlyRepo>>),
}

/// What the bucket is known to hold.
pub(super) struct Evidence {
    /// The checkpoint this evidence starts from. A new checkpoint covers all
    /// that the sets below hold, so the evidence starts again.
    checkpoint_id: Option<String>,
    checkpoint: CheckpointEvidence,
    operations: HashSet<OperationId>,
    /// Objects of these operations. The bucket has them with all that they
    /// name, so a commit that is written again costs only what changed.
    objects: HashSet<ObjectKey>,
    /// Objects that count as known, but that the bucket cannot write again: it
    /// has a lossy record or none. A new conflicted commit cannot lean on them.
    unreplayable: HashSet<ObjectKey>,
    /// Objects that indexed operations need, that the bucket does not have, and
    /// that this disk does. The next publish writes them.
    unwritten: Vec<ObjectKey>,
}

/// Host staging bytes held for as long as this value lives.
struct Reservation {
    budget: Arc<StagingBudget>,
    bytes: usize,
}

/// A WAL entry that is not in the bucket yet.
struct Entry {
    op_hex: String,
    entry: wal::WalEntry,
    /// The objects in it, apart from the operation and its view.
    keys: Vec<ObjectKey>,
    reservation: Reservation,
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

fn found_in_op_store<T>(
    result: Result<T, OpStoreError>,
    kind: RecordKind,
    id: Vec<u8>,
) -> Result<T> {
    result.map_err(|error| match error {
        OpStoreError::ObjectNotFound { .. } => missing(&(kind, id)),
        error => anyhow!("read {} to publish it: {error}", to_hex(&id)),
    })
}

/// Whether a head of the view has this commit below it. An old compaction packed
/// these commits with all that they name, or failed. The index knows more: the
/// predecessors, which it packed also when a part was missing.
fn is_visible(repo: &ReadonlyRepo, id: &CommitId) -> jj_lib::index::IndexResult<bool> {
    let index = repo.index();
    if !pollster::block_on(index.has_id(id))? {
        return Ok(false);
    }
    for head in repo.view().heads() {
        if pollster::block_on(index.is_ancestor(id, head))? {
            return Ok(true);
        }
    }
    Ok(false)
}

impl ObjectGraph for Repository {
    fn commit(&self, id: &CommitId) -> Result<Option<CommitNode>> {
        let commit = self.found(self.store.get_commit(id), id.as_bytes())?;
        Ok(commit.map(|commit| CommitNode {
            parents: commit.parent_ids().to_vec(),
            trees: commit.tree_ids().iter().cloned().collect(),
        }))
    }

    fn tree(&self, id: &TreeId) -> Result<Option<Tree>> {
        self.found(
            pollster::block_on(self.store.backend().read_tree(RepoPath::root(), id)),
            id.as_bytes(),
        )
    }
}

impl Repository {
    /// A damaged copy counts as no copy.
    fn found<T>(&self, result: Result<T, BackendError>, id: &[u8]) -> Result<Option<T>> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(BackendError::ObjectNotFound { .. }) => Ok(None),
            Err(_) if self.has_damaged_copy(id) => Ok(None),
            Err(error) => Err(anyhow!("read {} to publish it: {error}", to_hex(id))),
        }
    }

    /// Write what the bucket needs to restore `heads`, and nothing that it is
    /// known to have. The caller holds the repository lock.
    ///
    /// Every operation gets its own WAL entry with the objects that it adds to
    /// its ancestors. Objects that do not fit continue in further operations
    /// on top, which change nothing in the view; these replace the head. The
    /// first of the heads also gets what the bucket lacks of older ones. The
    /// entries go out together: only the index decides what counts, so their
    /// order does not matter.
    pub(super) fn make_restorable(&self, heads: &[String]) -> Result<RestorableHeads> {
        let slot = self.current_evidence()?;
        let evidence = slot.as_ref().context("evidence was just built")?;
        let mut unwritten = evidence.unwritten.clone();
        let mut result = RestorableHeads {
            repaired: evidence.unwritten.iter().cloned().collect(),
            ..Default::default()
        };

        for head in heads {
            if is_root_operation_hex(head) {
                result.heads.push(head.clone());
                continue;
            }
            let head_id = OperationId::new(from_hex(head)?);
            let mut queue = VecDeque::from(std::mem::take(&mut unwritten));
            let mut entries = Vec::new();
            let operations = self.operations_below(&head_id, |id| self.is_covered(id, evidence))?;
            for (operation, delta) in self.deltas(&operations, evidence)? {
                if let Some(key) = delta.missing.first() {
                    return Err(self.why_missing(key));
                }
                let repairs = self.repairs_for(&delta.objects, evidence, &result.repaired)?;
                let objects = delta.objects.iter();
                let unpacked = objects.filter(|key| !self.is_packed(key));
                queue.extend(repairs.iter().chain(unpacked).cloned());
                result.objects.extend(delta.objects);
                result.repaired.extend(repairs);
                entries.push(self.fill_entry(operation.id(), &mut queue)?);
                result.operations.push(operation.id().clone());
                let bytes: usize = entries.iter().map(|entry| entry.reservation.bytes).sum();
                if entries.len() == ENTRY_WRITERS || bytes >= ENTRIES_BYTES {
                    self.write_entries(std::mem::take(&mut entries), &mut queue)?;
                }
            }
            self.write_entries(entries, &mut queue)?;

            let mut tip_id = head_id;
            while !queue.is_empty() {
                let next = self.continue_operation(&self.operation(&tip_id)?)?;
                tip_id = next.id().clone();
                let entry = self.fill_entry(&tip_id, &mut queue)?;
                self.write_entries(vec![entry], &mut queue)?;
                result.operations.push(tip_id.clone());
            }
            result.heads.push(tip_id.hex());
        }
        result.heads.sort();
        result.heads.dedup();
        Ok(result)
    }

    /// What each of `operations`, which come parents first, adds to its
    /// ancestors. An entry may lean on its ancestors only, not on a sibling.
    fn deltas<'a>(
        &self,
        operations: &'a [Operation],
        evidence: &Evidence,
    ) -> Result<Vec<(&'a Operation, Delta)>> {
        let mut deltas: Vec<(&Operation, Delta)> = Vec::new();
        let mut walk = self.walk_from(evidence);
        let ids: HashSet<&OperationId> = operations.iter().map(Operation::id).collect();
        for operation in operations {
            let mut parents = operation.parent_ids().iter().filter(|id| ids.contains(id));
            let last = deltas.last().map(|(last, _)| last.id());
            // The walk goes on where it is if that is the only parent.
            if parents.next() != last || parents.next().is_some() {
                let mut ancestors: HashSet<&OperationId> = operation.parent_ids().iter().collect();
                walk = self.walk_from(evidence);
                for (other, delta) in deltas.iter().rev() {
                    if ancestors.contains(other.id()) {
                        ancestors.extend(other.parent_ids());
                        walk.skip(&delta.objects);
                    }
                }
            }
            deltas.push((operation, walk.extend(self.commits_named_by(operation)?)?));
        }
        Ok(deltas)
    }

    /// What the bucket has to be able to replay for `objects`, cannot replay
    /// now, and can get from this disk. It got the tree of a parent long ago, so
    /// the walk does not name that; but a conflicted commit replays only after
    /// its first side, and jj reads a commit that came from Git only with its
    /// parents. Fails if the bucket cannot get these.
    fn repairs_for(
        &self,
        objects: &[ObjectKey],
        evidence: &Evidence,
        repaired: &HashSet<ObjectKey>,
    ) -> Result<Vec<ObjectKey>> {
        let is_lossy =
            |key: &ObjectKey| evidence.unreplayable.contains(key) && !repaired.contains(key);
        if evidence.unreplayable.is_empty() {
            return Ok(Vec::new());
        }
        let mut lossy = HashSet::new();
        let mut needed = Vec::new();
        let mut pending: Vec<ObjectKey> = objects.to_vec();
        while let Some(key) = pending.pop() {
            let is_new = !is_lossy(&key);
            if !is_new && !lossy.insert(key.clone()) {
                continue;
            }
            if key.0 != RecordKind::Commit {
                continue;
            }
            let node = self.commit(&CommitId::new(key.1.clone()))?;
            let trees = node.map(|node| node.trees).unwrap_or_default();
            let trees: Vec<ObjectKey> = trees
                .iter()
                .map(|tree| (RecordKind::Tree, tree.to_bytes()))
                .collect();
            let is_conflict = trees.len() > 1;
            let record = self.usable_record(&key)?;
            let above = record.as_ref().map(git_parents).transpose()?;
            let above = above.unwrap_or_default();
            pending.extend(
                trees
                    .iter()
                    .chain(&above)
                    .filter(|key| is_lossy(key))
                    .cloned(),
            );
            if is_new {
                let first_side = trees.into_iter().take_while(|_| is_conflict).take(1);
                needed.extend(first_side.chain(above).filter(is_lossy));
            }
        }
        let repairs = self.repairable(&lossy, |record| self.fits_an_entry(record))?;
        match needed.iter().find(|key| !repairs.contains(key)) {
            Some(key) => Err(self.why_missing(key)),
            None => Ok(repairs),
        }
    }

    /// The same for one commit that is to be saved outside of the history.
    pub(super) fn repairs_for_commit(&self, commit: &ObjectKey) -> Result<Vec<ObjectKey>> {
        let slot = self.current_evidence()?;
        let evidence = slot.as_ref().context("evidence was just built")?;
        self.repairs_for(std::slice::from_ref(commit), evidence, &HashSet::new())
    }

    /// How many objects a publish has to keep in mind since the checkpoint.
    #[cfg(test)]
    pub(super) fn evidence_objects(&self) -> usize {
        let slot = self.evidence.read().unwrap();
        slot.as_ref().map_or(0, |evidence| evidence.objects.len())
    }

    /// Record that the index names `published`.
    pub(super) fn mark_restorable(&self, published: &RestorableHeads) -> Result<()> {
        if let Some(evidence) = self.evidence_mut()?.as_mut() {
            if !published.operations.is_empty() {
                let operations = published.operations.iter().cloned();
                evidence.operations.extend(operations);
                evidence.objects.extend(published.objects.iter().cloned());
                evidence.unwritten.clear();
                for key in &published.repaired {
                    evidence.unreplayable.remove(key);
                }
            }
        }
        Ok(())
    }

    /// Whether the bucket already holds this operation below heads that the
    /// index names.
    pub(super) fn is_operation_published(&self, id: &OperationId) -> Result<bool> {
        if id == self.repo_loader.op_store().root_operation_id() {
            return Ok(true);
        }
        let slot = self.current_evidence()?;
        let evidence = slot.as_ref().context("evidence was just built")?;
        Ok(self.is_covered(id, evidence))
    }

    /// Whether the bucket can restore this commit with its history. That jj
    /// finds a commit in its index says nothing about the bucket.
    pub(super) fn is_commit_restorable(&self, id: &CommitId) -> Result<bool> {
        let slot = self.current_evidence()?;
        let evidence = slot.as_ref().context("evidence was just built")?;
        self.is_known(&(RecordKind::Commit, id.to_bytes()), evidence)
    }

    /// Whether published history lacks an object that the next publish writes.
    pub(super) fn has_gap_to_fill(&self) -> Result<bool> {
        let slot = self.current_evidence()?;
        Ok(slot
            .as_ref()
            .is_some_and(|evidence| !evidence.unwritten.is_empty()))
    }

    fn is_covered(&self, id: &OperationId, evidence: &Evidence) -> bool {
        evidence.operations.contains(id) || self.catalog.contains(KIND_OPERATION, id.as_bytes())
    }

    // ─── Evidence ─────────────────────────────────────────────────────────────

    fn evidence_mut(&self) -> Result<RwLockWriteGuard<'_, Option<Evidence>>> {
        self.evidence
            .write()
            .map_err(|e| anyhow!("evidence lock: {e}"))
    }

    /// The evidence, first brought up to the heads that the index names. A
    /// publish holds it during its bucket writes, and others may read it then.
    fn current_evidence(&self) -> Result<RwLockReadGuard<'_, Option<Evidence>>> {
        loop {
            let slot = self
                .evidence
                .read()
                .map_err(|e| anyhow!("evidence lock: {e}"))?;
            if let Some(evidence) = slot.as_ref() {
                if self.unverified_heads(evidence)?.is_empty() {
                    return Ok(slot);
                }
            }
            drop(slot);
            self.refresh_evidence()?;
        }
    }

    /// The indexed heads that this evidence does not cover. All of them, if the
    /// evidence is from before the present checkpoint.
    fn unverified_heads(&self, evidence: &Evidence) -> Result<Vec<OperationId>> {
        let old = evidence.checkpoint_id != self.catalog.checkpoint_id();
        let mut heads = Vec::new();
        for head in self.indexed_heads()? {
            let id = OperationId::new(from_hex(&head)?);
            if old || !(is_root_operation_hex(&head) || self.is_covered(&id, evidence)) {
                heads.push(id);
            }
        }
        Ok(heads)
    }

    fn refresh_evidence(&self) -> Result<()> {
        let mut slot = self.evidence_mut()?;
        let checkpoint_id = self.catalog.checkpoint_id();
        let evidence = match slot.take_if(|old| old.checkpoint_id == checkpoint_id) {
            Some(evidence) => evidence,
            None => self.checkpoint_evidence(checkpoint_id)?,
        };
        let evidence = slot.insert(evidence);
        for head in self.unverified_heads(evidence)? {
            self.verify_indexed(&head, evidence)
                .with_context(|| format!("verify indexed op head {}", head.hex()))?;
        }
        Ok(())
    }

    fn checkpoint_evidence(&self, checkpoint_id: Option<String>) -> Result<Evidence> {
        let checkpoint = if checkpoint_id.is_none() || self.catalog.knows_completeness() {
            CheckpointEvidence::Complete
        } else {
            let heads = self.catalog.op_heads();
            let load = |head: &String| self.load_repo_at(&OperationId::new(from_hex(head)?));
            let repos = heads.iter().map(load).collect::<Result<_>>();
            CheckpointEvidence::Old(repos.context("load the heads of the checkpoint")?)
        };
        let unreplayable = HashSet::clone(&*self.lossy_objects()?);
        let unwritten = self.repairable(&unreplayable, |record| self.fits_an_entry(record))?;
        Ok(Evidence {
            checkpoint_id,
            checkpoint,
            operations: HashSet::new(),
            objects: HashSet::new(),
            unreplayable,
            unwritten,
        })
    }

    /// Check the operations between the checkpoint and an indexed head: the
    /// ones that this process did not write itself. This reads their entries
    /// once, after opening or after another writer moved the index.
    ///
    /// An old release could index a head with objects missing. What this disk
    /// still has is kept for the next publish to write. What nobody has is
    /// only reported: its commits count as known, so that work which does not
    /// touch the lost object can go on.
    fn verify_indexed(&self, head: &OperationId, evidence: &mut Evidence) -> Result<()> {
        let operations = self.operations_below(head, |id| self.is_covered(id, evidence))?;
        if operations.is_empty() {
            return Ok(());
        }
        let started = std::time::Instant::now();
        let written = self.objects_in_entries(&operations)?;
        let mut objects = Vec::new();
        let mut unwritten = Vec::new();
        let mut lost = HashSet::new();
        {
            let mut walk = self.walk_from(evidence);
            for operation in &operations {
                let delta = walk.extend(self.commits_named_by(operation)?)?;
                for key in delta.objects.into_iter().chain(delta.missing) {
                    objects.push(key.clone());
                    if written.contains(&key) || self.is_packed(&key) {
                        continue;
                    }
                    let op_id = operation.id().hex();
                    let record = match self.read_record(&key) {
                        Err(error) if is_loss(&error) => {
                            tracing::warn!(error = format!("{error:#}"), "cannot repair an entry");
                            None
                        }
                        result => result?,
                    };
                    match record {
                        Some(record) if self.fits_an_entry(&record) => {
                            unwritten.push(key);
                        }
                        Some(_) => {
                            tracing::warn!(
                                object = %to_hex(&key.1),
                                %op_id,
                                "only a compaction can store this object; it is too large for a WAL entry"
                            );
                            lost.insert(key);
                        }
                        None => {
                            tracing::warn!(
                                object = %to_hex(&key.1),
                                kind = ?key.0,
                                %op_id,
                                "indexed history has lost an object"
                            );
                            lost.insert(key);
                        }
                    }
                }
            }
        }
        tracing::info!(
            verified_operations = operations.len(),
            unwritten = unwritten.len(),
            millis = started.elapsed().as_millis() as u64,
            "verified the operations after the checkpoint"
        );
        // Any of these trees can be above a lost object. A commit that names it
        // again has to walk down to it and fail.
        objects.retain(|key| match key.0 {
            RecordKind::Tree => lost.is_empty(),
            _ => !lost.contains(key),
        });
        evidence.objects.extend(objects);
        evidence.unreplayable.retain(|key| !written.contains(key));
        evidence.unreplayable.extend(lost);
        evidence.unwritten.retain(|key| !written.contains(key));
        evidence.unwritten.extend(unwritten);
        evidence
            .operations
            .extend(operations.iter().map(|operation| operation.id().clone()));
        Ok(())
    }

    /// The objects that the WAL entries of indexed operations give back. A
    /// record that does not replay is a gap like a record that is not there.
    pub(super) fn objects_in_entries(
        &self,
        operations: &[Operation],
    ) -> Result<HashSet<ObjectKey>> {
        let read = |operation: &Operation| -> Result<Vec<ObjectKey>> {
            let hex = operation.id().hex();
            let Some(entry) = self.read_wal_entry(&wal::wal_key(&hex), &hex)? else {
                // The operation is indexed, so an entry has to be there.
                tracing::warn!(op_id = %hex, "indexed operation has no WAL entry; writing it");
                let mut queue = VecDeque::new();
                let entry = self.fill_entry(operation.id(), &mut queue)?;
                self.write_entries(vec![entry], &mut queue)?;
                return Ok(Vec::new());
            };
            self.replayable_objects(entry)
        };
        let share = operations.len().div_ceil(ENTRY_READERS);
        std::thread::scope(|scope| {
            let readers: Vec<_> = operations
                .chunks(share)
                .map(|chunk| {
                    scope.spawn(move || chunk.iter().map(read).collect::<Result<Vec<_>>>())
                })
                .collect();
            let mut keys = HashSet::new();
            for reader in readers {
                let entries = reader
                    .join()
                    .map_err(|_| anyhow!("a WAL entry reader panicked"))??;
                keys.extend(entries.into_iter().flatten());
            }
            Ok(keys)
        })
    }

    /// The objects that a replay of `entry` gives back.
    fn replayable_objects(&self, entry: wal::WalEntry) -> Result<Vec<ObjectKey>> {
        let mut keys = Vec::new();
        for record in entry.records {
            if object_kind_for_record(record.kind).is_none() {
                continue;
            }
            match self.check_record(&record) {
                Ok(()) => keys.push((record.kind, record.id)),
                Err(error) if is_loss(&error) => tracing::warn!(
                    op_id = %to_hex(&entry.op_id),
                    object = %to_hex(&record.id),
                    error = format!("{error:#}"),
                    "a WAL record does not replay"
                ),
                Err(error) => return Err(error),
            }
        }
        Ok(keys)
    }

    pub(super) fn is_packed(&self, (kind, id): &ObjectKey) -> bool {
        self.catalog.contains(catalog_kind(*kind), id)
    }

    fn walk_from<'a>(
        &'a self,
        evidence: &'a Evidence,
    ) -> Walk<'a, Self, impl Fn(&ObjectKey) -> Result<bool> + 'a> {
        Walk::new(self, move |key| self.is_known(key, evidence))
    }

    /// Whether the evidence shows that the bucket has this object with all that
    /// it names, or that nobody has the rest.
    fn is_known(&self, key: &ObjectKey, evidence: &Evidence) -> Result<bool> {
        if evidence.objects.contains(key) || self.is_complete(key) {
            return Ok(true);
        }
        let CheckpointEvidence::Old(repos) = &evidence.checkpoint else {
            return Ok(false);
        };
        if key.0 != RecordKind::Commit || !self.is_packed(key) {
            return Ok(false);
        }
        let id = CommitId::new(key.1.clone());
        for repo in repos {
            if is_visible(repo, &id)
                .map_err(|e| anyhow!("find commit {} in the checkpoint: {e}", id.hex()))?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether the segments have this object with all that it names. The root
    /// commit is in no segment and needs none.
    pub(super) fn is_complete(&self, key: &ObjectKey) -> bool {
        self.catalog.is_complete(key)
            || (key.0 == RecordKind::Commit && key.1 == self.store.root_commit_id().as_bytes())
    }

    // ─── Operations and entries ───────────────────────────────────────────────

    fn fits_an_entry(&self, record: &wal::WalRecord) -> bool {
        encoded_record_len(record) <= self.entry_limit()
    }

    /// `head` and its ancestors, parents first. The walk stops at each operation
    /// that `is_covered`.
    pub(super) fn operations_below(
        &self,
        head: &OperationId,
        is_covered: impl Fn(&OperationId) -> bool,
    ) -> Result<Vec<Operation>> {
        enum Step {
            Visit(OperationId),
            Take(Operation),
        }

        let mut seen = HashSet::new();
        let mut operations = Vec::new();
        let mut stack = vec![Step::Visit(head.clone())];
        while let Some(step) = stack.pop() {
            match step {
                Step::Visit(id) => {
                    if id == *self.repo_loader.op_store().root_operation_id()
                        || is_covered(&id)
                        || !seen.insert(id.clone())
                    {
                        continue;
                    }
                    let operation = self.operation(&id)?;
                    let parents = operation.parent_ids().to_vec();
                    stack.push(Step::Take(operation));
                    stack.extend(parents.into_iter().map(Step::Visit));
                }
                Step::Take(operation) => operations.push(operation),
            }
        }
        Ok(operations)
    }

    pub(super) fn operation(&self, id: &OperationId) -> Result<Operation> {
        found_in_op_store(
            pollster::block_on(self.repo_loader.load_operation(id)),
            RecordKind::Operation,
            id.to_bytes(),
        )
    }

    /// Every commit that jj reads to index `operation`.
    pub(super) fn commits_named_by(&self, operation: &Operation) -> Result<Vec<CommitId>> {
        let view = found_in_op_store(
            pollster::block_on(operation.view()),
            RecordKind::View,
            operation.view_id().to_bytes(),
        )?;
        // Sorted, because a view keeps its heads in no order: a repeated publish
        // has to fill its entries in the same way.
        let commits: BTreeSet<&CommitId> = view
            .all_referenced_commit_ids()
            .chain(operation.all_referenced_commit_ids())
            .collect();
        Ok(commits.into_iter().cloned().collect())
    }

    /// An operation on top of `last` with the same view, to carry objects that
    /// did not fit. A repeated publish makes the same operation again and thus
    /// finds the entry that an earlier attempt wrote.
    fn continue_operation(&self, last: &Operation) -> Result<Operation> {
        let metadata = last.metadata();
        let data = jj_lib::op_store::Operation {
            view_id: last.view_id().clone(),
            parents: vec![last.id().clone()],
            metadata: OperationMetadata {
                time: metadata.time.clone(),
                description: "store repository objects".to_string(),
                hostname: metadata.hostname.clone(),
                username: metadata.username.clone(),
                is_snapshot: false,
                workspace_name: None,
                attributes: Default::default(),
            },
            commit_predecessors: None,
        };
        let op_store = self.repo_loader.op_store().clone();
        let id = pollster::block_on(op_store.write_operation(&data))
            .map_err(|e| anyhow!("write a continuation operation: {e}"))?;
        Ok(Operation::new(op_store, id, data))
    }

    /// The entry of one operation with as many objects from the front of `queue`
    /// as fit.
    fn fill_entry(&self, id: &OperationId, queue: &mut VecDeque<ObjectKey>) -> Result<Entry> {
        let mut reservation = Reservation {
            budget: self.host.staging_budget.clone(),
            bytes: 0,
        };
        let limit = self.entry_limit();
        let mut encoded_bytes = 0;
        let mut objects = Vec::new();
        while let Some(key) = queue.pop_front() {
            let record = self.read_record(&key)?.ok_or_else(|| missing(&key))?;
            let record_len = encoded_record_len(&record);
            if record_len > limit {
                bail!(
                    "{:?} {} needs {record_len} encoded bytes and one WAL entry holds {limit}",
                    key.0,
                    to_hex(&key.1)
                );
            }
            if encoded_bytes + record_len > limit {
                queue.push_front(key);
                break;
            }
            reservation.grow(record.data.len())?;
            encoded_bytes += record_len;
            objects.push(record);
        }

        let hex = id.hex();
        let keys: Vec<ObjectKey> = objects
            .iter()
            .map(|record| (record.kind, record.id.clone()))
            .collect();
        let (tail, parents) = self.operation_records(&hex)?;
        objects.extend(tail);
        let entry = wal::WalEntry {
            op_id: id.to_bytes(),
            parents,
            records: objects,
        };
        bucket::validate_wal_entry(&hex, &entry).context("check a WAL entry before its write")?;
        Ok(Entry {
            op_hex: hex,
            entry,
            keys,
            reservation,
        })
    }

    /// Write all `entries`, at the same time. An attempt that never reached the
    /// index may have written one of them before. It cannot change, so what it
    /// does not hold goes back to `queue`.
    fn write_entries(&self, entries: Vec<Entry>, queue: &mut VecDeque<ObjectKey>) -> Result<()> {
        let write = |entry: Entry| -> Result<Vec<ObjectKey>> {
            let is_new = self.put_wal_entry(&entry.op_hex, &entry.entry)?;
            let (op_hex, mut keys) = (entry.op_hex, entry.keys);
            drop((entry.entry, entry.reservation));
            if is_new || keys.is_empty() {
                return Ok(Vec::new());
            }
            let held = self.replayable_objects(self.fetch_wal_entry(&op_hex)?)?;
            let held: HashSet<ObjectKey> = held.into_iter().collect();
            keys.retain(|key| !held.contains(key));
            Ok(keys)
        };
        let results: Vec<Result<Vec<ObjectKey>>> = std::thread::scope(|scope| {
            let mut entries = entries.into_iter();
            // One entry is the usual case, and needs no thread.
            let first = entries.next();
            let writers: Vec<_> = entries
                .map(|entry| scope.spawn(move || write(entry)))
                .collect();
            let first = first.map(write);
            let rest = writers.into_iter().map(|writer| {
                writer
                    .join()
                    .unwrap_or_else(|_| Err(anyhow!("a WAL entry writer panicked")))
            });
            first.into_iter().chain(rest).collect()
        });
        for keys in results.into_iter().rev() {
            for key in keys?.into_iter().rev() {
                queue.push_front(key);
            }
        }
        Ok(())
    }
}
