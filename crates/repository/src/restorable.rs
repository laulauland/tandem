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

use anyhow::{anyhow, bail, ensure, Context as _, Result};
use jj_lib::backend::{BackendError, CommitId, Tree, TreeId};
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::{OpStoreError, OperationId, OperationMetadata};
use jj_lib::operation::Operation;
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use jj_lib::repo_path::RepoPath;
use jj_tandem_jj::ids::is_root_operation_hex;
use jj_tandem_protocol::hex::{from_hex, to_hex};
use jj_tandem_wal::{self as wal, RecordKind};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, RwLockReadGuard, RwLockWriteGuard};

use super::bucket::{self, encoded_record_len, object_kind_for_record, StagingBudget};
use super::checkpoint::Checkpoint;
use super::closure::{objects_in_commit, CommitNode, Delta, ObjectGraph, ObjectKey, Walk};
use super::compaction_turns::{Event, Tail};
use super::parallel::read_all;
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
    /// Each with the size of its entry.
    operations: Vec<(OperationId, u64)>,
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
#[derive(Default)]
enum CheckpointEvidence {
    /// It says for each of its objects if the bucket has all that it names.
    #[default]
    Complete,
    /// It is from an old release and does not say that, or something below its
    /// heads is lost. The commits that these heads show count as known, so that
    /// work which does not touch a lost object can go on.
    Gaps(Vec<Arc<ReadonlyRepo>>),
}

/// What the bucket is known to hold.
#[derive(Default)]
pub(super) struct Evidence {
    /// The checkpoint below the sets of this evidence.
    checkpoint_id: Option<String>,
    checkpoint: CheckpointEvidence,
    /// The operations after the checkpoint, with the size of each entry.
    operations: HashMap<OperationId, u64>,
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

impl Evidence {
    /// Whether the bucket has all of each object that counts as known, in a form
    /// that comes back.
    fn is_whole(&self) -> bool {
        matches!(self.checkpoint, CheckpointEvidence::Complete)
            && self.unreplayable.is_empty()
            && self.unwritten.is_empty()
    }

    fn tail(&self) -> Tail {
        Tail {
            entries: self.operations.len(),
            bytes: self.operations.values().sum(),
        }
    }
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

/// Whether a head of the view has this commit below it. The index knows more: the
/// predecessors, and nobody may build on one of them that lacks a part.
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
        // Not from the store of jj, which remembers what a damaged file gave
        // before its repair.
        let commit = pollster::block_on(self.store.backend().read_commit(id));
        let commit = self.found(commit, id.as_bytes())?;
        Ok(commit.map(|commit| CommitNode {
            parents: commit.parents,
            trees: commit.root_tree.into_iter().collect(),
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
                let bytes: usize = entries.iter().map(|entry| entry.reservation.bytes).sum();
                if entries.len() == ENTRY_WRITERS || bytes >= ENTRIES_BYTES {
                    let entries = std::mem::take(&mut entries);
                    let sizes = self.write_entries(entries, &mut queue)?;
                    result.operations.extend(sizes);
                }
            }
            let sizes = self.write_entries(entries, &mut queue)?;
            result.operations.extend(sizes);

            let mut tip_id = head_id;
            while !queue.is_empty() {
                let next = self.continue_operation(&self.operation(&tip_id)?)?;
                tip_id = next.id().clone();
                let entry = self.fill_entry(&tip_id, &mut queue)?;
                let sizes = self.write_entries(vec![entry], &mut queue)?;
                result.operations.extend(sizes);
            }
            result.heads.push(tip_id.hex());
        }
        result.heads.sort();
        result.heads.dedup();
        Ok(result)
    }

    /// Fail if [`Self::make_restorable`] would not find all that `head` needs.
    /// This writes nothing. It reads each new object, so it is for few operations.
    pub(super) fn check_publishable(&self, head: &OperationId) -> Result<()> {
        let slot = self.current_evidence()?;
        let evidence = slot.as_ref().context("evidence was just built")?;
        let repaired = evidence.unwritten.iter().cloned().collect();
        let operations = self.operations_below(head, |id| self.is_covered(id, evidence))?;
        for (operation, delta) in self.deltas(&operations, evidence)? {
            if let Some(key) = delta.missing.first() {
                return Err(self.why_missing(key));
            }
            self.checked_entry(operation.id(), Vec::new())?;
            self.repairs_for(&delta.objects, evidence, &repaired)?;
            // The walk above does not read files.
            for key in delta.objects.iter().filter(|key| !self.is_packed(key)) {
                let record = self.read_record(key)?.ok_or_else(|| missing(key))?;
                ensure!(self.fits_an_entry(&record), "an object is too large");
            }
        }
        Ok(())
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

    /// What a shard has to hold to bring this commit back, if the bucket can
    /// restore its parents: the objects that they do not have. The commit is the
    /// last one.
    ///
    /// Where the published history has lost something, a parent counts as
    /// restorable without being whole. Then this goes through the complete trees
    /// and leaves out only what the bucket has for certain.
    pub(super) fn objects_for_shard(
        &self,
        id: &CommitId,
        node: &CommitNode,
    ) -> Result<Vec<ObjectKey>> {
        let slot = self.current_evidence()?;
        let evidence = slot.as_ref().context("evidence was just built")?;
        let mut delta = if evidence.is_whole() {
            objects_in_commit(self, node, |key| self.is_known(key, evidence))?
        } else {
            let alone = CommitNode {
                parents: Vec::new(),
                trees: node.trees.clone(),
            };
            let mut delta = objects_in_commit(self, &alone, |_| Ok(false))?;
            delta.objects.retain(|key| !self.is_stored(key, evidence));
            delta
        };
        if let Some(key) = delta.missing.first() {
            return Err(self.why_missing(key));
        }
        let commit = (RecordKind::Commit, id.to_bytes());
        let mut repairs =
            self.repairs_for(std::slice::from_ref(&commit), evidence, &HashSet::new())?;
        let held: HashSet<_> = delta.objects.iter().chain([&commit]).cloned().collect();
        repairs.retain(|key| !held.contains(key));
        delta.objects.extend(repairs);
        delta.objects.push(commit);
        Ok(delta.objects)
    }

    /// Whether the bucket has a record of this object that replays. It says
    /// nothing about what the object names.
    fn is_stored(&self, key: &ObjectKey, evidence: &Evidence) -> bool {
        // Nobody has checked the files of an old checkpoint.
        let is_packed = self.catalog.checkpoint().knows_completeness() && self.is_packed(key);
        (is_packed || evidence.objects.contains(key))
            && !evidence.unreplayable.contains(key)
            && !evidence.unwritten.contains(key)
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
            self.turn(Event::Measured(evidence.tail()))?;
        }
        Ok(())
    }

    /// The published entries that the checkpoint does not cover.
    pub(super) fn uncompacted(&self) -> Result<Tail> {
        let slot = self.current_evidence()?;
        Ok(slot.as_ref().map(Evidence::tail).unwrap_or_default())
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
        evidence.operations.contains_key(id) || self.is_in_segments(id)
    }

    fn is_in_segments(&self, id: &OperationId) -> bool {
        self.catalog.contains(KIND_OPERATION, id.as_bytes())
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
            None => self.checkpoint_evidence(checkpoint_id, slot.take())?,
        };
        let evidence = slot.insert(evidence);
        for head in self.unverified_heads(evidence)? {
            self.verify_indexed(&head, evidence)
                .with_context(|| format!("verify indexed op head {}", head.hex()))?;
        }
        self.turn(Event::Measured(evidence.tail()))
    }

    /// The evidence for a checkpoint that is new here. What `old` says about the
    /// operations that this checkpoint does not cover stays true.
    fn checkpoint_evidence(
        &self,
        checkpoint_id: Option<String>,
        old: Option<Evidence>,
    ) -> Result<Evidence> {
        let checkpoint = self.catalog.checkpoint();
        let mut unreplayable = HashSet::clone(&*self.lossy_objects()?);
        let mut unwritten = self.repairable(&unreplayable, |record| self.fits_an_entry(record))?;
        if old.is_none() {
            unwritten.extend(self.absent_objects(&checkpoint)?);
        }
        let has_gaps =
            !checkpoint.knows_completeness() || checkpoint.unfinished_operations().next().is_some();
        let checkpoint = match checkpoint.manifest() {
            Some(manifest) if has_gaps => {
                let load = |head: &String| self.load_repo_at(&OperationId::new(from_hex(head)?));
                let repos = manifest.op_heads.iter().map(load).collect::<Result<_>>();
                CheckpointEvidence::Gaps(repos.context("load the heads of the checkpoint")?)
            }
            _ => CheckpointEvidence::Complete,
        };
        let old = old.unwrap_or_default();
        let is_unpacked = |key: &ObjectKey| !self.is_packed(key);
        let mut operations = old.operations;
        operations.retain(|id, _| !self.is_in_segments(id));
        let mut objects = old.objects;
        objects.retain(is_unpacked);
        unreplayable.extend(old.unreplayable.into_iter().filter(is_unpacked));
        unwritten.extend(old.unwritten.into_iter().filter(is_unpacked));
        Ok(Evidence {
            checkpoint_id,
            checkpoint,
            operations,
            objects,
            unreplayable,
            unwritten,
        })
    }

    /// The objects below the heads of `checkpoint` that are not in its segments,
    /// but on this disk. The host that wrote it did not have them. It says only
    /// what is incomplete, so this walks down from there; a process does that
    /// once, and then keeps in mind what it found. The checkpoint of an old
    /// release does not even say that: its first compaction walks everything.
    fn absent_objects(&self, checkpoint: &Checkpoint) -> Result<Vec<ObjectKey>> {
        let Some(manifest) = checkpoint.manifest() else {
            return Ok(Vec::new());
        };
        if !checkpoint.knows_completeness() || checkpoint.unfinished_operations().next().is_none() {
            return Ok(Vec::new());
        }
        let mut commits = BTreeSet::new();
        for head in &manifest.op_heads {
            if !is_root_operation_hex(head) {
                let operation = self.operation(&OperationId::new(from_hex(head)?))?;
                commits.extend(self.commits_named_by(&operation)?);
            }
        }
        let found = Walk::new(self, |key: &ObjectKey| Ok(self.is_complete(key))).extend(commits)?;
        let mut absent = Vec::new();
        for key in found.objects {
            if !self.is_packed(&key) {
                let record = self.usable_record(&key)?;
                if record.is_some_and(|record| self.fits_an_entry(&record)) {
                    absent.push(key);
                }
            }
        }
        Ok(absent)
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
        let (sizes, written) = self.objects_in_entries(&operations)?;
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
        evidence.operations.extend(sizes);
        Ok(())
    }

    /// The sizes of the WAL entries of indexed operations, and the objects that
    /// they give back. A record that does not replay is a gap like a record that
    /// is not there.
    pub(super) fn objects_in_entries(
        &self,
        operations: &[Operation],
    ) -> Result<(HashMap<OperationId, u64>, HashSet<ObjectKey>)> {
        let read = |operation: &Operation| -> Result<(OperationId, u64, Vec<ObjectKey>)> {
            let id = operation.id().clone();
            let hex = id.hex();
            let Some(entry) = self.read_wal_entry(&wal::wal_key(&hex), &hex)? else {
                // Another host may have compacted it and swept the entry.
                self.load_new_checkpoint()?;
                if self.is_in_segments(&id) {
                    return Ok((id, 0, Vec::new()));
                }
                // The operation is indexed, so an entry has to be there.
                tracing::warn!(op_id = %hex, "indexed operation has no WAL entry; writing it");
                let mut queue = VecDeque::new();
                let entry = self.fill_entry(&id, &mut queue)?;
                let written = self.write_entries(vec![entry], &mut queue)?;
                let size = written.first().map_or(0, |(_, size)| *size);
                return Ok((id, size, Vec::new()));
            };
            let size = entry.encoded_len()? as u64;
            Ok((id, size, self.replayable_objects(entry)?))
        };
        let mut sizes = HashMap::new();
        let mut keys = HashSet::new();
        for (id, size, objects) in read_all(operations, ENTRY_READERS, read)? {
            sizes.insert(id, size);
            keys.extend(objects);
        }
        Ok((sizes, keys))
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
        let CheckpointEvidence::Gaps(repos) = &evidence.checkpoint else {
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
        self.catalog.checkpoint().is_complete(key)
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
        let entry = self.checked_entry(id, objects)?;
        Ok(Entry {
            op_hex: hex,
            entry,
            keys,
            reservation,
        })
    }

    fn checked_entry(
        &self,
        id: &OperationId,
        mut objects: Vec<wal::WalRecord>,
    ) -> Result<wal::WalEntry> {
        let hex = id.hex();
        let (tail, parents) = self.operation_records(&hex)?;
        objects.extend(tail);
        let entry = wal::WalEntry {
            op_id: id.to_bytes(),
            parents,
            records: objects,
        };
        bucket::validate_wal_entry(&hex, &entry).context("check a WAL entry before its write")?;
        Ok(entry)
    }

    /// Write all `entries`, at the same time, and return the size of each. An
    /// attempt that never reached the index may have written one of them before.
    /// It cannot change, so what it does not hold goes back to `queue`.
    fn write_entries(
        &self,
        entries: Vec<Entry>,
        queue: &mut VecDeque<ObjectKey>,
    ) -> Result<Vec<(OperationId, u64)>> {
        type Written = ((OperationId, u64), Vec<ObjectKey>);
        let write = |entry: Entry| -> Result<Written> {
            let id = OperationId::new(entry.entry.op_id.clone());
            let size = entry.entry.encoded_len()? as u64;
            let is_new = self.put_wal_entry(&entry.op_hex, &entry.entry)?;
            let (op_hex, mut keys) = (entry.op_hex, entry.keys);
            drop((entry.entry, entry.reservation));
            if is_new || keys.is_empty() {
                return Ok(((id, size), Vec::new()));
            }
            let stored = self.fetch_wal_entry(&op_hex)?;
            let size = stored.encoded_len()? as u64;
            let held = self.replayable_objects(stored)?;
            let held: HashSet<ObjectKey> = held.into_iter().collect();
            keys.retain(|key| !held.contains(key));
            Ok(((id, size), keys))
        };
        let results: Vec<Result<Written>> = std::thread::scope(|scope| {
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
        let mut sizes = Vec::new();
        for written in results.into_iter().rev() {
            let (size, keys) = written?;
            sizes.push(size);
            for key in keys.into_iter().rev() {
                queue.push_front(key);
            }
        }
        Ok(sizes)
    }
}
