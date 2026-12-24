//! What a compaction adds to the segments.
//!
//! No bytes go into a segment unless they give the id under which they go
//! there, because the compaction then deletes the entries that have other
//! copies. If the disk has a wrong copy, a segment or an entry of a new
//! operation gives the good one, and the disk gets it back. What nobody has does
//! not stop the rest: its operation is packed as unfinished, keeps its entry, and
//! is looked at again by each compaction.

use anyhow::{anyhow, ensure, Context as _, Result};
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::OperationId;
use jj_lib::operation::Operation;
use jj_tandem_jj::ids::{self, is_root_operation_hex};
use jj_tandem_storage::runs::Location;
use jj_tandem_storage::segments::{segment_key, SegmentBuilder};
use jj_tandem_wal::{self as wal, RecordKind, WalRecord};
use std::collections::{BTreeMap, BTreeSet, HashSet};

use super::checkpoint::{object_key, Checkpoint};
use super::closure::{ObjectKey, Walk};
use super::compaction::WAL_PREFIX;
use super::parallel::read_all;
use super::record::missing;
use super::storage_v2::catalog_kind;
use super::{from_hex, Repository};

/// How many WAL entries are in memory at the same time.
const ENTRY_READERS: usize = 4;

pub(super) type RunEntries = BTreeMap<(u8, Vec<u8>), Location>;

/// What the new segments and the new run have.
pub(super) struct Packed {
    pub(super) segments: Vec<String>,
    pub(super) objects: usize,
    pub(super) raw_bytes: u64,
    pub(super) compressed_bytes: u64,
    /// What is new or different in the index of the segments.
    pub(super) entries: RunEntries,
}

/// The objects that a checkpoint adds to `base`. Of their contents, only those
/// that do not fill a segment yet are in memory.
struct Delta<'a> {
    repository: &'a Repository,
    base: &'a Checkpoint,
    segment: SegmentBuilder,
    written: Packed,
    /// Objects that the segments then hold with all that they name.
    complete: HashSet<ObjectKey>,
    /// Objects that nobody can give a better record than the lossy one that
    /// the segments have.
    lossy: Vec<ObjectKey>,
    /// Objects with other contents in the segments of an old release.
    damaged: HashSet<ObjectKey>,
    /// Operations with something that nobody could give in a good form now.
    unfinished: HashSet<OperationId>,
}

impl<'a> Delta<'a> {
    fn new(repository: &'a Repository, base: &'a Checkpoint) -> Self {
        Self {
            repository,
            base,
            segment: SegmentBuilder::new(),
            written: Packed {
                segments: Vec::new(),
                objects: 0,
                raw_bytes: 0,
                compressed_bytes: 0,
                entries: RunEntries::new(),
            },
            complete: HashSet::new(),
            lossy: Vec::new(),
            damaged: HashSet::new(),
            unfinished: HashSet::new(),
        }
    }

    /// Add a record that passed [`Repository::check_record`].
    fn insert(&mut self, record: WalRecord) -> Result<()> {
        self.segment
            .insert(catalog_kind(record.kind), record.id, record.data);
        if self.segment.is_full() {
            self.write_segment()?;
        }
        Ok(())
    }

    /// Nobody reads the segment before a manifest names it.
    fn write_segment(&mut self) -> Result<()> {
        let segment = std::mem::take(&mut self.segment);
        let keys: Vec<_> = segment.keys().cloned().collect();
        let (id, bytes, raw_bytes) = segment.finish()?;
        let key = segment_key(&id);
        let bucket = &self.repository.bucket;
        bucket
            .put_immutable(&key, &bytes)
            .with_context(|| format!("write segment {key}"))?;
        let written = &mut self.written;
        written.objects += keys.len();
        written.raw_bytes += raw_bytes;
        written.compressed_bytes += bytes.len() as u64;
        for key in keys {
            let location = Location {
                segment: id.clone(),
                incomplete: false,
                lossy: false,
            };
            written.entries.insert(key, location);
        }
        written.segments.push(id);
        Ok(())
    }

    fn has(&self, (kind, id): &ObjectKey) -> bool {
        let kind = catalog_kind(*kind);
        self.segment.contains(kind, id) || self.written.entries.contains_key(&(kind, id.clone()))
    }

    /// Whether neither the segments nor this have a good record of the object.
    fn needs(&self, key: &ObjectKey) -> bool {
        let is_packed = self.base.find(catalog_kind(key.0), &key.1).is_some();
        (!is_packed || self.damaged.contains(key)) && !self.has(key)
    }

    /// Whether an earlier compaction packed all of this operation.
    fn is_covered(&self, id: &OperationId) -> bool {
        self.base.legacy_key().is_none() && self.base.covers(id.as_bytes())
    }

    fn finish(mut self, operations: &[OperationId]) -> Result<Packed> {
        if !self.segment.is_empty() {
            self.write_segment()?;
        }
        let entries = &mut self.written.entries;
        for ((kind, id), location) in entries.iter_mut() {
            let key = object_key(*kind, id);
            location.incomplete = key.is_some_and(|key| !self.complete.contains(&key));
        }
        let mut change = |kind: RecordKind, id: &[u8], edit: &dyn Fn(&mut Location)| {
            let slot = (catalog_kind(kind), id.to_vec());
            let old = self.base.find(slot.0, id).map(Location::to_owned);
            let Some(old) = entries.get(&slot).cloned().or(old) else {
                return;
            };
            let mut new = old.clone();
            edit(&mut new);
            if new != old {
                entries.insert(slot, new);
            }
        };
        for (kind, id) in &self.complete {
            change(*kind, id, &|location| location.incomplete = false);
        }
        for (kind, id) in &self.lossy {
            change(*kind, id, &|location| location.lossy = true);
        }
        for id in operations {
            let is_unfinished = self.unfinished.contains(id);
            let mark = |location: &mut Location| location.lossy = is_unfinished;
            change(RecordKind::Operation, id.as_bytes(), &mark);
        }
        Ok(self.written)
    }
}

impl Repository {
    /// Pack what a checkpoint of `heads` has to add to `base`.
    ///
    /// The checkpoint of an old release does not prove that it has all records
    /// of the entries below it, or that its records are good, so the first
    /// compaction reads the full history.
    pub(super) fn pack_new_objects(&self, heads: &[String], base: &Checkpoint) -> Result<Packed> {
        let mut delta = Delta::new(self, base);
        if base.legacy_key().is_some() {
            delta.damaged = self.damaged_objects()?;
        }
        let heads: Vec<OperationId> = heads
            .iter()
            .filter(|head| !is_root_operation_hex(head))
            .map(|head| from_hex(head).map(OperationId::new))
            .collect::<Result<_>>()?;
        let operations = self.collect_operations(&heads, &mut delta)?;
        let ids: Vec<OperationId> = operations.iter().map(|op| op.id().clone()).collect();

        let mut shown: BTreeSet<CommitId> = BTreeSet::new();
        let mut others: BTreeSet<CommitId> = self.workspace_commits()?.into_iter().collect();
        for operation in &operations {
            let view_id = operation.view_id();
            if delta.needs(&(RecordKind::View, view_id.to_bytes())) {
                continue;
            }
            let view = pollster::block_on(operation.view())
                .map_err(|e| anyhow!("read view {} for compaction: {e}", view_id.hex()))?;
            shown.extend(view.store_view().head_ids.iter().cloned());
            others.extend(self.commits_named_by(operation)?);
        }
        let mut lost = self.collect_named(&shown, &others, &mut delta)?;
        while !lost.all.is_empty() && self.restore_copies(&lost.all, &ids)? {
            lost = self.collect_named(&shown, &others, &mut delta)?;
        }
        for key in &lost.all {
            let error = self.why_missing(key);
            tracing::warn!(
                error = format!("{error:#}"),
                "a compaction goes on without a lost object"
            );
            self.host.metrics.object_lost();
        }
        if lost.is_shown {
            // The next compaction looks again below the heads.
            delta.unfinished.extend(heads);
        }

        for key in &delta.damaged.clone() {
            if is_object(key.0) && delta.needs(key) {
                if let Some(record) = self.usable_record(key)? {
                    delta.insert(record)?;
                }
            }
        }
        self.collect_entries(&ids, &mut delta)?;
        let lossy = self.lossy_objects()?;
        for key in self.repairable(&lossy, |_| true)? {
            delta.insert(self.read_record(&key)?.ok_or_else(|| missing(&key))?)?;
        }
        let unrepaired = lossy.iter().chain(&delta.damaged);
        delta.lossy = unrepaired.filter(|key| !delta.has(key)).cloned().collect();
        delta.finish(&ids)
    }

    /// Add the operations that `base` does not cover with their views. The heads
    /// have to be there: nobody can open the repository without them.
    fn collect_operations(
        &self,
        heads: &[OperationId],
        delta: &mut Delta<'_>,
    ) -> Result<Vec<Operation>> {
        let op_store = self.repo_loader.op_store();
        let mut lost: HashSet<OperationId> = HashSet::new();
        let mut seen: HashSet<OperationId> = HashSet::new();
        let mut operations = Vec::new();
        let mut pending = heads.to_vec();
        pending.extend(delta.base.unfinished_operations());
        while let Some(id) = pending.pop() {
            if id == *op_store.root_operation_id()
                || !seen.insert(id.clone())
                || delta.is_covered(&id)
            {
                continue;
            }
            let key = (RecordKind::Operation, id.to_bytes());
            let Some(record) = self.metadata_record(&key, &id)? else {
                ensure!(!heads.contains(&id), missing(&key));
                lost.insert(id);
                continue;
            };
            let (_, contents) = ids::operation_with_id(&record.data)?;
            if delta.needs(&key) {
                delta.insert(record)?;
            }
            let key = (RecordKind::View, contents.view_id.to_bytes());
            match self.metadata_record(&key, &id)? {
                Some(record) if delta.needs(&key) => delta.insert(record)?,
                Some(_) => {}
                None => {
                    ensure!(!heads.contains(&id), missing(&key));
                    delta.unfinished.insert(id.clone());
                }
            }
            pending.extend(contents.parents.iter().cloned());
            operations.push(Operation::new(op_store.clone(), id, contents));
        }
        for operation in &operations {
            if operation.parent_ids().iter().any(|id| lost.contains(id)) {
                delta.unfinished.insert(operation.id().clone());
            }
        }
        for id in lost {
            tracing::warn!(op_id = %id.hex(), "a compaction goes on without a lost operation");
            self.host.metrics.object_lost();
        }
        Ok(operations)
    }

    /// Add the records of the entries of `operations` that are nowhere else. An
    /// entry can hold more than its operation needs: what is left of a commit
    /// that has lost a part, and in old entries the uploads of other clients,
    /// which a later operation may refer to.
    fn collect_entries(&self, operations: &[OperationId], delta: &mut Delta<'_>) -> Result<()> {
        let mut operations = operations.to_vec();
        if delta.base.legacy_key().is_some() {
            // Below the checkpoint of an old release, most are swept.
            let stored: HashSet<String> =
                self.bucket.list_prefix(WAL_PREFIX)?.into_iter().collect();
            operations.retain(|id| stored.contains(&wal::wal_key(&id.hex())));
        }
        self.for_each_entry(&operations, |id, entry| {
            let Some(entry) = entry else {
                delta.unfinished.insert(id.clone());
                return Ok(());
            };
            for record in entry.records {
                if !delta.needs(&(record.kind, record.id.clone())) {
                    continue;
                }
                match self.usable_form(record)? {
                    Some(record) => delta.insert(record)?,
                    None => {
                        delta.unfinished.insert(id.clone());
                    }
                }
            }
            Ok(())
        })
    }

    /// Give `visit` the entry of each operation that has one, or `None` for one
    /// that cannot be decoded. Nothing says that its records are good.
    fn for_each_entry(
        &self,
        operations: &[OperationId],
        mut visit: impl FnMut(&OperationId, Option<wal::WalEntry>) -> Result<()>,
    ) -> Result<()> {
        for chunk in operations.chunks(ENTRY_READERS) {
            let entries = read_all(chunk, ENTRY_READERS, |id| self.unchecked_entry(id))?;
            for (id, entry) in chunk.iter().zip(entries) {
                match entry {
                    Some(Ok(entry)) => visit(id, Some(entry))?,
                    Some(Err(error)) => {
                        let error = format!("{error:#}");
                        tracing::warn!(op_id = %id.hex(), error, "a WAL entry is damaged");
                        self.host.metrics.object_lost();
                        visit(id, None)?;
                    }
                    // All that jj can reach is read without it.
                    None => tracing::warn!(op_id = %id.hex(), "a new operation has no WAL entry"),
                }
            }
        }
        Ok(())
    }

    fn collect_named(
        &self,
        shown: &BTreeSet<CommitId>,
        others: &BTreeSet<CommitId>,
        delta: &mut Delta<'_>,
    ) -> Result<Lost> {
        let mut all = self.collect_commits(shown.iter().cloned(), delta)?;
        let is_shown = !all.is_empty();
        // One at a time, so that a loss leaves only those incomplete that need
        // the lost object.
        for commit in others {
            all.extend(self.collect_commits([commit.clone()], delta)?);
        }
        Ok(Lost { all, is_shown })
    }

    /// Add `roots` with all that they need, and return what nobody has.
    fn collect_commits(
        &self,
        roots: impl IntoIterator<Item = CommitId>,
        delta: &mut Delta<'_>,
    ) -> Result<HashSet<ObjectKey>> {
        let complete = &delta.complete;
        let found = Walk::new(self, |key: &ObjectKey| {
            Ok(complete.contains(key) || self.is_complete(key))
        })
        .extend(roots)?;
        let mut lost: HashSet<ObjectKey> = found.missing.into_iter().collect();
        for key in &found.objects {
            if !delta.needs(key) {
                // The walk reads the disk first, and followed what it says.
                if self.has_damaged_copy(&key.1) {
                    lost.insert(key.clone());
                }
                continue;
            }
            match self.usable_record(key)? {
                Some(record) => delta.insert(record)?,
                None => {
                    lost.insert(key.clone());
                }
            }
        }
        if lost.is_empty() {
            delta.complete.extend(found.objects);
        }
        Ok(lost)
    }

    /// Write the good copies of `lost`, and of all that the entries of
    /// `operations` have, to the disk. Returns whether the disk now has more.
    fn restore_copies(
        &self,
        lost: &HashSet<ObjectKey>,
        operations: &[OperationId],
    ) -> Result<bool> {
        let mut has_more = false;
        for (kind, id) in lost {
            if let Some(data) = self.catalog.fetch_unchecked(catalog_kind(*kind), id)? {
                let (kind, id) = (*kind, id.clone());
                has_more |= self.restore_copy(&WalRecord { kind, id, data })?;
            }
        }
        self.for_each_entry(operations, |_, entry| {
            for record in entry.iter().flat_map(|entry| &entry.records) {
                if is_object(record.kind) {
                    has_more |= self.restore_copy(record)?;
                }
            }
            Ok(())
        })?;
        Ok(has_more)
    }
}

/// What nobody has a good copy of.
struct Lost {
    all: HashSet<ObjectKey>,
    /// Whether a head of a view needs one of them.
    is_shown: bool,
}

fn is_object(kind: RecordKind) -> bool {
    !matches!(kind, RecordKind::View | RecordKind::Operation)
}
