//! The bucket half of the server: WAL entries and the index object.
//!
//! The bucket is the durable source of truth.
//! Everything in this file exists
//! to keep one ordering: a WAL entry, then the index compare-and-swap, and only
//! then any local state — so a crash anywhere in between leaves the bucket
//! ahead of the repo, which `recover_from_bucket` replays on the next start,
//! or [`publish`](super::publish) before the next publish of a running server.
//!
//! The rest of `Repository` — the RPC surface and the local jj repo — lives in the
//! parent module and is reached only through a handful of its methods:
//! `read_jj_op_heads`, the heads-metadata pair, the object/operation/view
//! accessors, and the bucket fields themselves.

use anyhow::{anyhow, bail, Context, Result};
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::{Operation, OperationId};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use super::closure::ObjectKey;
use super::publish::LocalHeads;
use super::record::{is_loss, missing};
use super::storage_v2::KIND_OPERATION;
use super::HostBusy;
use super::{from_hex, to_hex, HeadsMetadata, Repository};
use jj_tandem_jj::git_object::{self, Kind};
use jj_tandem_jj::ids::{self, is_root_operation_hex};
use jj_tandem_storage::BucketUnavailable;
use jj_tandem_wal as wal;
use prost::Message as _;

pub(super) fn object_kind_for_record(kind: wal::RecordKind) -> Option<&'static str> {
    match kind {
        wal::RecordKind::File => Some("file"),
        wal::RecordKind::Tree => Some("tree"),
        wal::RecordKind::Commit => Some("commit"),
        wal::RecordKind::Symlink => Some("symlink"),
        wal::RecordKind::Operation | wal::RecordKind::View => None,
    }
}

pub(super) fn is_metadata(kind: wal::RecordKind) -> bool {
    matches!(kind, wal::RecordKind::View | wal::RecordKind::Operation)
}

/// Check an entry before its write and before a replay trusts its ancestry. A
/// decodable frame alone is not a consistent jj operation.
pub(super) fn validate_wal_entry(op_hex: &str, entry: &wal::WalEntry) -> Result<()> {
    anyhow::ensure!(
        op_hex == to_hex(&entry.op_id),
        "WAL operation ID does not match its key"
    );
    let [blobs @ .., view_record, operation_record] = entry.records.as_slice() else {
        bail!("WAL entry must end with one view and one operation");
    };
    anyhow::ensure!(
        view_record.kind == wal::RecordKind::View
            && operation_record.kind == wal::RecordKind::Operation
            && blobs
                .iter()
                .all(|record| object_kind_for_record(record.kind).is_some()),
        "WAL records must be blobs followed by exactly one view and one operation"
    );
    let (operation_id, operation) = ids::operation_with_id(&operation_record.data)?;
    anyhow::ensure!(
        operation_record.id == entry.op_id && operation_id == entry.op_id,
        "WAL operation content and record ID do not match its header"
    );
    anyhow::ensure!(
        entry
            .parents
            .iter()
            .map(Vec::as_slice)
            .eq(operation.parents.iter().map(|id| id.as_bytes())),
        "WAL parent IDs do not match its operation parents"
    );
    let (view_id, _) = ids::view_with_id(&view_record.data)?;
    anyhow::ensure!(
        view_record.id == operation.view_id.as_bytes() && view_id == view_record.id,
        "WAL view content and record ID do not match its operation view"
    );
    Ok(())
}

// ─── Boot-time replay ─────────────────────────────────────────────────────────

/// What materializing the repo from the bucket cost at startup.
///
/// A server whose disk is a cache boots by reading history it does not have, so
/// how much of it had to come back is the one number that tells an operator
/// whether this start was a warm restart or a rebuild from nothing.
#[derive(Debug, Clone, Default)]
pub(super) struct BootReplay {
    /// Op heads the bucket named that the local repo did not have.
    pub heads: u64,
    /// WAL entries fetched and applied, ancestors included.
    pub entries: u64,
    /// How long the whole recovery took.
    pub millis: u64,
    /// Whether startup installed a Storage v2 checkpoint catalog.
    pub checkpoint_loaded: bool,
}

/// How much decoded WAL the replay may hold between reading an entry and
/// applying it. Commits and views add up over a long history, so an unbounded
/// cache means a cold boot holds all of them in memory.
const REPLAY_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;

/// Files, symlinks and trees: what replay writes before any commit.
fn is_content_record(kind: wal::RecordKind) -> bool {
    kind != wal::RecordKind::Commit && object_kind_for_record(kind).is_some()
}

/// An entry without its contents, and without the room they took.
fn without_contents(mut entry: wal::WalEntry) -> wal::WalEntry {
    entry
        .records
        .retain(|record| !is_content_record(record.kind));
    entry.records.shrink_to_fit();
    entry
}

/// The commits among `records`, parents first. Entries are ordered by object
/// ID or by time of upload, so a child may come before its parent. A record
/// that cannot be decoded has no parents here; the replay refuses it.
pub(super) fn commits_parents_first(records: &[wal::WalRecord]) -> Result<Vec<&wal::WalRecord>> {
    let mut commits = BTreeMap::new();
    for record in records {
        if record.kind == wal::RecordKind::Commit {
            let parents = commit_parents(record).unwrap_or_default();
            commits.insert(&record.id[..], (record, parents));
        }
    }
    jj_lib::dag_walk::topo_order_forward(
        commits.values(),
        |(record, _)| &record.id[..],
        |(_, parents)| parents.iter().filter_map(|id| commits.get(&id[..])),
        |(record, _)| anyhow!("commit {} is its own ancestor", to_hex(&record.id)),
    )
    .map(|commits| commits.into_iter().map(|(record, _)| *record).collect())
}

pub(super) fn commit_parents(record: &wal::WalRecord) -> Result<Vec<Vec<u8>>> {
    if let Some(raw) = git_object::raw_contents(Kind::Commit, &record.data) {
        let parents = git_object::raw_commit_parents(raw)?;
        return Ok(parents.into_iter().map(|id| id.to_bytes()).collect());
    }
    jj_tandem_jj::protos::simple_store::Commit::decode(&record.data[..])
        .map(|commit| commit.parents)
        .with_context(|| format!("decode commit {}", to_hex(&record.id)))
}

/// Entries held between the read that discovers an operation's parents and the
/// write that applies it.
///
/// The replay reads a child to learn its parents and applies it only after
/// them, so every entry is read some time before it is needed. The deepest
/// operation is applied first, which makes the most recently read entry the
/// next one wanted: evicting the oldest costs at most one extra read of an
/// entry that was not going to be applied for a while.
#[derive(Default)]
struct ReplayCache {
    entries: HashMap<String, wal::WalEntry>,
    order: VecDeque<String>,
    bytes: usize,
}

impl ReplayCache {
    fn size_of(entry: &wal::WalEntry) -> usize {
        entry
            .records
            .iter()
            .map(|record| std::mem::size_of_val(record) + record.id.len() + record.data.len())
            .sum()
    }

    fn insert(&mut self, op_hex: String, entry: wal::WalEntry) {
        self.bytes += Self::size_of(&entry);
        self.order.push_back(op_hex.clone());
        self.entries.insert(op_hex, entry);
        while self.bytes > REPLAY_CACHE_MAX_BYTES && self.order.len() > 1 {
            let Some(evicted) = self.order.pop_front() else {
                break;
            };
            if let Some(entry) = self.entries.remove(&evicted) {
                self.bytes -= Self::size_of(&entry);
            }
        }
    }
}

// ─── Limits ──────────────────────────────────────────────────────────

pub const HOST_STAGING_MAX_BYTES: usize = 512 * 1024 * 1024;

pub struct StagingBudget {
    bytes: AtomicUsize,
    limit: usize,
}

impl Default for StagingBudget {
    fn default() -> Self {
        Self {
            bytes: AtomicUsize::new(0),
            limit: HOST_STAGING_MAX_BYTES,
        }
    }
}

impl StagingBudget {
    pub(super) fn reserve(&self, bytes: usize) -> Result<()> {
        self.bytes
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                current
                    .checked_add(bytes)
                    .filter(|next| *next <= self.limit)
            })
            .map(|_| ())
            .map_err(|current| {
                anyhow::Error::new(HostBusy::BudgetFull(format!(
                    "nothing was published: other publishes hold {current} of {} bytes on this \
                     host; try again",
                    self.limit
                )))
            })
    }

    pub(super) fn release(&self, bytes: usize) {
        self.bytes.fetch_sub(bytes, Ordering::AcqRel);
    }

    /// Object bytes that the running publishes of this host hold in memory.
    pub fn used(&self) -> usize {
        self.bytes.load(Ordering::Acquire)
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    #[cfg(test)]
    fn with_limit(limit: usize) -> Self {
        Self {
            bytes: AtomicUsize::new(0),
            limit,
        }
    }
}

const WAL_MAX_BYTES: usize = 64 * 1024 * 1024;
/// Room for the largest operation and view, with framing.
const WAL_METADATA_RESERVE_BYTES: usize = 8 * 1024 * 1024;
const _: () = assert!(
    WAL_METADATA_RESERVE_BYTES
        > super::MAX_VIEW_BYTES + super::MAX_OPERATION_BYTES + super::MAX_OPERATION_PARENT_BYTES
);
/// How many encoded bytes of objects one WAL entry may carry.
pub(super) const ENTRY_OBJECT_LIMIT: usize = WAL_MAX_BYTES - WAL_METADATA_RESERVE_BYTES;

/// What a record adds to its data in a WAL entry: a kind byte, two lengths and
/// a 20-byte id.
pub(super) const RECORD_FRAME_BYTES: usize = 1 + 4 + 20 + 4;

pub(super) fn encoded_record_len(record: &wal::WalRecord) -> usize {
    1 + 4 + record.id.len() + 4 + record.data.len()
}

fn checked_wal_size(entry: &wal::WalEntry) -> Result<usize> {
    let encoded_len = entry.encoded_len()?;
    if encoded_len > WAL_MAX_BYTES {
        bail!(
            "WAL entry needs {encoded_len} encoded bytes (limit {WAL_MAX_BYTES}); publish smaller parts"
        );
    }
    Ok(encoded_len)
}

// ─── Durable writes and recovery ──────────────────────────────────────────────

impl Repository {
    /// An operation out of the local op store, by hex id.
    fn read_operation_by_hex(&self, op_hex: &str) -> Result<(OperationId, Operation)> {
        let op_id = OperationId::new(from_hex(op_hex)?);
        let operation = pollster::block_on(self.repo_loader.op_store().read_operation(&op_id))
            .map_err(|e| anyhow!("read operation {op_hex}: {e}"))?;
        Ok((op_id, operation))
    }

    /// The operation and its view, as the tail records of a WAL entry, plus
    /// the operation's parents.
    pub(super) fn operation_records(
        &self,
        op_hex: &str,
    ) -> Result<(Vec<wal::WalRecord>, Vec<Vec<u8>>)> {
        let (op_id, operation) = self.read_operation_by_hex(op_hex)?;
        let op_bytes = self
            .get_operation_sync(op_id.as_bytes())
            .with_context(|| format!("read operation {op_hex} for WAL entry"))?;
        let view_bytes = self
            .get_view_sync(operation.view_id.as_bytes())
            .with_context(|| format!("read view for operation {op_hex}"))?;

        // Order matters on replay: blobs, then the view, then the operation.
        let records = vec![
            wal::WalRecord {
                kind: wal::RecordKind::View,
                id: operation.view_id.as_bytes().to_vec(),
                data: view_bytes,
            },
            wal::WalRecord {
                kind: wal::RecordKind::Operation,
                id: op_id.as_bytes().to_vec(),
                data: op_bytes,
            },
        ];
        let parents = operation
            .parents
            .iter()
            .map(|id| id.as_bytes().to_vec())
            .collect();
        Ok((records, parents))
    }

    /// Returns whether this call stored the entry. `false` means the bucket
    /// already held an entry for this operation — immutable, so the records
    /// just built are not in it.
    pub(super) fn put_wal_entry(&self, op_hex: &str, entry: &wal::WalEntry) -> Result<bool> {
        let profile_started = std::time::Instant::now();
        checked_wal_size(entry)
            .with_context(|| format!("size WAL entry for operation {op_hex}"))?;
        let encoded = entry
            .encode_compressed()
            .with_context(|| format!("compress WAL entry for operation {op_hex}"))?;
        tracing::debug!(
            profile_phase = "wal_encode",
            duration_us = profile_started.elapsed().as_micros() as u64,
            "WAL encoding"
        );
        let key = wal::wal_key(op_hex);
        if self.faults.take_wal_write_failure() {
            return Err(anyhow!("injected failure while writing WAL entry {key}")
                .context(BucketUnavailable));
        }
        self.faults.hold_wal_write_if_armed();
        let stored = self
            .bucket
            .put_immutable(&key, &encoded)
            .with_context(|| format!("write WAL entry {key}"))?;
        if stored {
            tracing::debug!(
                op_id = %op_hex,
                wal_bucket_calls = 1,
                wal_bucket_bytes = encoded.len(),
                records = entry.records.len(),
                "wrote WAL entry"
            );
        } else {
            tracing::debug!(
                op_id = %op_hex,
                wal_bucket_calls = 1,
                wal_bucket_bytes = encoded.len(),
                "WAL entry was already in the bucket"
            );
        }
        Ok(stored)
    }

    /// Write the files, symlinks and trees of a WAL entry or workspace shard
    /// into the local store. They may go in any order, before anything else.
    ///
    /// Returns the objects whose record does not replay. That is no error yet:
    /// another entry can have a good record.
    pub(super) fn replay_contents(&self, records: &[wal::WalRecord]) -> Result<Vec<ObjectKey>> {
        self.replay_objects(
            records
                .iter()
                .filter(|record| is_content_record(record.kind)),
        )
    }

    /// Write the contents of `entry`, and give back what is left to apply. One
    /// entry can hold every file of the repository, so a caller that waits for
    /// the parents of many entries must not hold them whole.
    pub(super) fn replay_and_drop_contents(
        &self,
        entry: wal::WalEntry,
    ) -> Result<(wal::WalEntry, Vec<ObjectKey>)> {
        let refused = self.replay_contents(&entry.records)?;
        Ok((without_contents(entry), refused))
    }

    /// Write the commits of a WAL entry or workspace shard, and return those
    /// whose record does not replay.
    ///
    /// Writing a conflicted commit reads its trees. They may be in another
    /// entry, even one of an operation that is no ancestor, so the contents of
    /// everything in the same replay go first.
    pub(super) fn replay_commits(&self, records: &[wal::WalRecord]) -> Result<Vec<ObjectKey>> {
        self.replay_objects(commits_parents_first(records)?)
    }

    fn replay_objects<'a>(
        &self,
        records: impl IntoIterator<Item = &'a wal::WalRecord>,
    ) -> Result<Vec<ObjectKey>> {
        let mut refused = Vec::new();
        for record in records {
            match self.replay_record(record) {
                Ok(()) => {}
                Err(error) if is_loss(&error) => {
                    tracing::warn!(
                        kind = ?record.kind,
                        object = %to_hex(&record.id),
                        error = format!("{error:#}"),
                        "a record does not replay"
                    );
                    refused.push((record.kind, record.id.clone()));
                }
                Err(error) => {
                    let id = to_hex(&record.id);
                    return Err(error.context(format!("replay {:?} {id}", record.kind)));
                }
            }
        }
        Ok(refused)
    }

    /// Write a WAL entry's commits, view and operation into the local repo. Its
    /// contents are there already. Idempotent — everything it writes is
    /// content-addressed. Returns the commits whose record does not replay.
    fn apply_wal_entry(&self, entry: &wal::WalEntry) -> Result<Vec<ObjectKey>> {
        let refused = self.replay_commits(&entry.records)?;
        for record in &entry.records {
            if is_metadata(record.kind) {
                self.store_metadata(record)?;
            }
        }
        Ok(refused)
    }

    /// Make the operation of a WAL entry a head in the place of its parents.
    fn apply_op_head(&self, op_id: Vec<u8>, parents: Vec<Vec<u8>>) -> Result<()> {
        let op_id = OperationId::new(op_id);
        let parents: Vec<OperationId> = parents.into_iter().map(OperationId::new).collect();
        pollster::block_on(self.op_heads_store.update_op_heads(&parents, &op_id))
            .map_err(|e| anyhow!("replay op head {}: {e}", op_id.hex()))
    }

    /// The operations at and below the local heads, down to the checkpoint.
    ///
    /// These are complete, because an operation becomes a head only after all
    /// that is below it. A file in the operation store does not say that: a
    /// client can upload an operation and never publish it.
    fn operations_below_local_heads(&self) -> Result<HashSet<String>> {
        let mut found = HashSet::new();
        let mut stack = self.read_jj_op_heads()?;
        while let Some(hex) = stack.pop() {
            let id = from_hex(&hex)?;
            if is_root_operation_hex(&hex)
                || found.contains(&hex)
                || self.catalog.contains(KIND_OPERATION, &id)
            {
                continue;
            }
            // A damaged disk. The replay writes the file again.
            let Some(record) = self.local_metadata(&(wal::RecordKind::Operation, id))? else {
                continue;
            };
            let (_, operation) = ids::operation_with_id(&record.data)?;
            stack.extend(operation.parents.iter().map(|parent| parent.hex()));
            found.insert(hex);
        }
        Ok(found)
    }

    /// Whether the checkpoint holds this operation. Its local files are not
    /// needed then: DemandPagedOpStore serves them from the catalog. The replay
    /// stops here, so both identities are checked first.
    fn is_in_checkpoint(&self, op_hex: &str) -> Result<bool> {
        let id = from_hex(op_hex)?;
        if !self.catalog.contains(KIND_OPERATION, &id) {
            return Ok(false);
        }
        let read = |kind, object: &[u8]| {
            let key = (kind, object.to_vec());
            self.metadata_record(&key, &OperationId::new(id.clone()))?
                .ok_or_else(|| missing(&key))
                .with_context(|| format!("read checkpoint operation {op_hex}"))
        };
        let record = read(wal::RecordKind::Operation, &id)?;
        let (_, operation) = ids::operation_with_id(&record.data)?;
        read(wal::RecordKind::View, operation.view_id.as_bytes())?;
        Ok(true)
    }

    pub(super) fn read_wal_entry(&self, key: &str, op_hex: &str) -> Result<Option<wal::WalEntry>> {
        let Some(bytes) = self
            .bucket
            .get(key)
            .with_context(|| format!("read WAL entry {key}"))?
        else {
            return Ok(None);
        };
        tracing::debug!(op_id = %op_hex, bytes = bytes.len(), "reading a WAL entry");
        let entry =
            wal::WalEntry::decode(&bytes).with_context(|| format!("decode WAL entry {key}"))?;
        validate_wal_entry(op_hex, &entry).with_context(|| format!("validate WAL entry {key}"))?;
        Ok(Some(entry))
    }

    /// The entry of an operation as it is stored, for a caller that checks each
    /// record that it uses. The inner error says that it cannot be decoded.
    pub(super) fn unchecked_entry(
        &self,
        id: &OperationId,
    ) -> Result<Option<Result<wal::WalEntry>>> {
        let key = wal::wal_key(&id.hex());
        let bytes = self.bucket.get(&key);
        let bytes = bytes.with_context(|| format!("read WAL entry {key}"))?;
        Ok(bytes.map(|bytes| wal::WalEntry::decode(&bytes)))
    }

    /// Read one operation's WAL entry out of the bucket.
    pub(super) fn fetch_wal_entry(&self, op_hex: &str) -> Result<wal::WalEntry> {
        let key = wal::wal_key(op_hex);
        self.read_wal_entry(&key, op_hex)?.ok_or_else(|| {
            anyhow!(
                "WAL entry {key} is missing from the bucket, so the operation history has a \
                 gap the local repo cannot be rebuilt across"
            )
        })
    }

    /// Replay `heads` and every ancestor the local repo is missing. Returns how
    /// many WAL entries it applied.
    ///
    /// This is the mirror image of `make_restorable`: that walk makes an
    /// operation's ancestry durable in the bucket, this one brings it back. A
    /// WAL entry carries only what its operation adds to its ancestors, and
    /// jj-lib walks the operation DAG to the root the first time it builds an
    /// index over a repo with no index segment. Applying a head without its
    /// ancestors gives a repo that answers `getHeads` and fails everything
    /// else.
    ///
    /// There are two passes, because in old entries a commit may need a
    /// tree that arrived with a sibling operation. The walk writes the contents
    /// of each entry as it finds it. Only then are commits and operations
    /// applied, parents before children, so everything below a local head is
    /// there. Between the passes the cache holds entries without contents;
    /// one that it evicted is read again.
    ///
    /// A later entry can hold a good record of an object whose first one does
    /// not replay. So the heads move only after all entries, when each such
    /// object was found.
    ///
    /// The heads themselves are always applied, even when their operation is
    /// already on disk: that is exactly the crash window recovery exists for —
    /// the client wrote the operation before asking for the head update, and
    /// only the head pointer is missing.
    fn replay_ancestry(&self, heads: &[&String]) -> Result<usize> {
        enum Step {
            Visit(String),
            Leave(String),
        }

        if heads.is_empty() {
            return Ok(0);
        }
        let complete = self.operations_below_local_heads()?;
        let mut seen: HashSet<String> = HashSet::new();
        let mut cache = ReplayCache::default();
        let mut parents_first: Vec<String> = Vec::new();
        let mut refused: Vec<ObjectKey> = Vec::new();
        let mut stack: Vec<Step> = heads
            .iter()
            .rev()
            .map(|head| Step::Visit(head.to_string()))
            .collect();
        while let Some(step) = stack.pop() {
            match step {
                Step::Visit(hex) => {
                    if is_root_operation_hex(&hex) || !seen.insert(hex.clone()) {
                        continue;
                    }
                    if !heads.contains(&&hex)
                        && (complete.contains(&hex) || self.is_in_checkpoint(&hex)?)
                    {
                        continue;
                    }
                    let (entry, contents) = self
                        .replay_and_drop_contents(self.fetch_wal_entry(&hex)?)
                        .with_context(|| format!("replay the contents of WAL entry {hex}"))?;
                    refused.extend(contents);
                    let parents: Vec<String> = entry.parents.iter().map(|id| to_hex(id)).collect();
                    cache.insert(hex.clone(), entry);
                    stack.push(Step::Leave(hex));
                    for parent in parents {
                        stack.push(Step::Visit(parent));
                    }
                }
                Step::Leave(hex) => parents_first.push(hex),
            }
        }

        // Nothing is added from here on, so the order of eviction is no longer
        // of use.
        let mut entries = cache.entries;
        let mut moves = Vec::new();
        for hex in &parents_first {
            let entry = match entries.remove(hex) {
                Some(entry) => entry,
                None => self.fetch_wal_entry(hex)?,
            };
            let commits = self
                .apply_wal_entry(&entry)
                .with_context(|| format!("apply WAL entry {hex}"))?;
            refused.extend(commits);
            moves.push((entry.op_id, entry.parents));
            self.faults.hold_replay_apply_if_armed();
            if self.faults.take_replay_apply_failure() {
                anyhow::bail!("injected failure after applying replay entry {hex}");
            }
        }
        self.find_elsewhere(&refused)
            .context("an entry holds a bad record of an object, and there is no other")?;
        for (op_id, parents) in moves {
            self.apply_op_head(op_id, parents)?;
        }
        Ok(parents_first.len())
    }

    /// Rebuild every op head the index names that the local repo does not have,
    /// with the ancestry behind it. Returns how many heads were missing and how
    /// many WAL entries were applied.
    ///
    /// Idempotent: everything a WAL entry carries is content-addressed, and
    /// making an operation a head twice is a no-op.
    fn replay_index_heads(&self, index: &wal::IndexObject) -> Result<(usize, usize)> {
        let local_heads: HashSet<String> = self.read_jj_op_heads()?.into_iter().collect();
        let missing: Vec<&String> = index
            .op_heads
            .iter()
            .filter(|head| !local_heads.contains(*head))
            .collect();
        if missing.iter().any(|head| is_root_operation_hex(head)) {
            // Synthetic roots need a head marker, but no operation/view files
            // or WAL. This also anchors retirement of the boot's temporary init
            // head when the indexed repository is empty.
            pollster::block_on(
                self.op_heads_store
                    .update_op_heads(&[], self.repo_loader.op_store().root_operation_id()),
            )
            .map_err(|e| anyhow!("materialize the indexed root operation: {e}"))?;
        }
        let entries = self
            .replay_ancestry(&missing)
            .context("replay the ancestry of the indexed op heads")?;
        Ok((missing.len(), entries))
    }

    /// Take the bucket's index as local state: replay every op head it names,
    /// then record its version and workspace map. Returns how many heads and
    /// how many WAL entries the replay applied.
    ///
    /// The order is load-bearing. The heads go in first and the version is only
    /// recorded if they all landed, because every head set this server computes
    /// next comes from the local repo's heads: a version taken without the
    /// heads behind it lets the next write CAS a set that silently drops
    /// another writer's head. Concurrent heads must all stay until jj merges
    /// them.
    pub(super) fn adopt_index(&self, index: &wal::IndexObject) -> Result<(usize, usize)> {
        // Even an empty jj repository has a synthetic root operation. Reject
        // malformed roots before replay can mistake all-zero aliases for it.
        anyhow::ensure!(
            !index.op_heads.is_empty(),
            "bucket index has no operation heads"
        );
        let id_length = self
            .repo_loader
            .op_store()
            .root_operation_id()
            .as_bytes()
            .len();
        for head in &index.op_heads {
            let id = from_hex(head)?;
            anyhow::ensure!(
                id.len() == id_length && to_hex(&id) == *head,
                "indexed head must be a canonical {id_length}-byte operation ID: {head}"
            );
        }
        let _reads = self.lock_heads()?;
        let replayed = self.replay_index_heads(index)?;
        // Existing head markers are not proof that their operation and view
        // are materialized. Check every non-root indexed head before adopting
        // its version; the synthetic root needs only its head marker.
        for head in &index.op_heads {
            if is_root_operation_hex(head) {
                continue;
            }
            let expected = from_hex(head)?;
            let (id, operation) = ids::operation_with_id(&self.get_operation_sync(&expected)?)?;
            anyhow::ensure!(
                id == expected,
                "materialized operation does not match indexed head {head}"
            );
            let (view_id, _) =
                ids::view_with_id(&self.get_view_sync(operation.view_id.as_bytes())?)?;
            anyhow::ensure!(
                view_id == operation.view_id.as_bytes(),
                "materialized view does not match indexed head {head}"
            );
        }
        self.retire_bootstrap_heads(index)?;
        self.retire_ancestor_heads()?;
        self.write_heads_metadata(&HeadsMetadata {
            version: index.version,
            workspace_heads: index.workspace_heads.clone(),
        })?;
        Ok(replayed)
    }

    /// Keep only the local heads that no other one descends from. Replaying an
    /// index beside heads that it replaces leaves both.
    fn retire_ancestor_heads(&self) -> Result<()> {
        let operations = self
            .read_jj_op_heads()?
            .iter()
            .map(|head| {
                let id = OperationId::new(from_hex(head)?);
                pollster::block_on(self.repo_loader.load_operation(&id))
                    .map_err(|e| anyhow!("load operation head {head}: {e}"))
            })
            .collect::<Result<Vec<_>>>()?;
        let heads: Vec<String> = super::order_op_heads(operations, &[])?
            .iter()
            .map(|operation| operation.id().hex())
            .collect();
        self.set_op_heads_exact(&heads)
    }

    fn has_unretired_bootstrap_heads(&self) -> Result<bool> {
        Ok(!self
            .bootstrap_op_heads
            .lock()
            .map_err(|e| anyhow!("bootstrap heads lock: {e}"))?
            .is_empty())
    }

    /// Drop the operation local repo init minted, even on an earlier boot.
    ///
    /// Materializing on an empty disk starts by creating a colocated repo, and
    /// creating one mints an "initialize repo" operation whose id is new every
    /// time — its metadata carries a timestamp. Nothing in the bucket names it.
    /// Left alone it survives the replay as a second head: a fabricated one,
    /// against an empty repo, that no client ever published. jj would then
    /// merge the real history with nothing, two servers materialized from the
    /// same bucket would disagree about the head set, and the op log, which
    /// has to show who published what, would carry an entry that never
    /// happened.
    ///
    /// Only heads recorded at init are ever retired, and only once
    /// the bucket's own heads are on disk to take their place. A head that came
    /// from anywhere else is another writer's, and dropping one of those would
    /// lose the work of that writer.
    fn retire_bootstrap_heads(&self, index: &wal::IndexObject) -> Result<()> {
        let bootstrap_op_heads = self
            .bootstrap_op_heads
            .lock()
            .map_err(|e| anyhow!("bootstrap heads lock: {e}"))?;
        if bootstrap_op_heads.is_empty() {
            return Ok(());
        }
        let named: HashSet<&str> = index.op_heads.iter().map(String::as_str).collect();
        let stale: Vec<OperationId> = bootstrap_op_heads
            .iter()
            .filter(|hex| !named.contains(hex.as_str()))
            .map(|hex| from_hex(hex).map(OperationId::new))
            .collect::<Result<Vec<_>>>()?;
        drop(bootstrap_op_heads);
        if stale.is_empty() {
            return self.clear_bootstrap_heads();
        }

        // Retiring a head takes a head to retire it in favour of, and it has to
        // be one the replay actually landed: dropping the init operation before
        // the bucket's history is on disk would leave the repo with no head at
        // all.
        let local: HashSet<String> = self.read_jj_op_heads()?.into_iter().collect();
        let Some(anchor) = index.op_heads.iter().find(|head| local.contains(*head)) else {
            tracing::warn!(
                "no op head from the bucket landed locally; keeping the operation this boot's \
                 repo init minted so the repo still has a head"
            );
            return Ok(());
        };
        let anchor_id = OperationId::new(from_hex(anchor)?);
        pollster::block_on(self.op_heads_store.update_op_heads(&stale, &anchor_id))
            .map_err(|e| anyhow!("retire the repo-init op heads: {e}"))?;
        tracing::debug!(
            retired = stale.len(),
            "retired the operations this boot's repo init minted"
        );
        self.clear_bootstrap_heads()
    }

    pub(super) fn clear_bootstrap_heads(&self) -> Result<()> {
        let mut bootstrap_op_heads = self
            .bootstrap_op_heads
            .lock()
            .map_err(|e| anyhow!("bootstrap heads lock: {e}"))?;
        match std::fs::remove_file(self.tandem_dir.join("bootstrap-heads.json")) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err).context("remove retired repo-init head record"),
        }
        bootstrap_op_heads.clear();
        Ok(())
    }

    /// Materialize the local repo from the bucket at startup.
    ///
    /// Two shapes of the same job. On an empty disk the whole history comes
    /// back: the repo is a cache, and this is what makes it a disposable one.
    /// On a warm disk only the gap does — the server acknowledged nothing but
    /// did commit an index write before dying, so the bucket names an op head
    /// the repo has not applied. Both are the same walk; a warm boot stops at
    /// the first ancestor it already has.
    pub(super) fn recover_from_bucket(&self) -> Result<()> {
        self.with_newest_checkpoint(|| self.recover_above_checkpoint())
    }

    /// Run `read` with the checkpoint that the bucket names, and again if another
    /// host put a newer one there while it ran: the entries that `read` needs may
    /// be gone, and the newer checkpoint has what they held.
    pub(super) fn with_newest_checkpoint<T>(&self, read: impl Fn() -> Result<T>) -> Result<T> {
        self.load_new_checkpoint()?;
        loop {
            match read() {
                Err(error) if self.load_new_checkpoint()? => tracing::info!(
                    error = format!("{error:#}"),
                    "the bucket was compacted while this host read it; reading it again"
                ),
                result => return result,
            }
        }
    }

    fn recover_above_checkpoint(&self) -> Result<()> {
        let started = Instant::now();
        let mut local = self.read_heads_metadata()?;
        let mut replay = BootReplay::default();

        if let Some(manifest) = self.catalog.checkpoint().manifest() {
            replay.checkpoint_loaded = true;
            // A stale disk may be behind the oldest remaining WAL entry.
            // Never rewind a warm repo that already reached this checkpoint.
            let incomplete_bootstrap = self.bootstrapped || self.has_unretired_bootstrap_heads()?;
            if incomplete_bootstrap || manifest.version > local.version {
                self.set_op_heads_exact(&manifest.op_heads)?;
                self.clear_bootstrap_heads()?;
                self.write_heads_metadata(&HeadsMetadata {
                    version: manifest.version,
                    workspace_heads: manifest.workspace_heads.clone(),
                })?;
                local = self.read_heads_metadata()?;
            }
        }

        let mut index = self.reload_index()?;
        if index.is_none() {
            self.set_local(LocalHeads::InStep)?;
            if replay.checkpoint_loaded
                || !self
                    .bucket
                    .list_prefix(super::compaction::WAL_PREFIX)?
                    .is_empty()
            {
                tracing::error!(
                    "the bucket has the data of a repository, but no index of its heads"
                );
                self.host.metrics.object_lost();
            }
            if !replay.checkpoint_loaded {
                // A bucket without a repository gets the state of this one: a
                // new or imported one, or one that gets its first bucket.
                if self.republish_local_heads(&local)? {
                    self.clear_bootstrap_heads()?;
                } else {
                    tracing::warn!("another writer put its repository into the bucket first");
                    index = self.reload_index()?;
                }
            }
        }

        match index {
            // The version alone does not say that the heads are here: a merge
            // that the server makes is indexed at the version of the publish
            // before it, and a repo that was just created has version 0.
            Some(index) if index.version >= local.version => {
                let (heads, entries) = self.adopt_index(&index)?;
                replay.heads = heads as u64;
                replay.entries = entries as u64;
                self.set_local(LocalHeads::InStep)?;
                if entries > 0 {
                    tracing::info!(
                        heads,
                        entries,
                        from_version = local.version,
                        to_version = index.version,
                        bootstrapped = self.bootstrapped,
                        "materialized the local repo from the bucket"
                    );
                }
            }
            // The repo is ahead of the bucket — a crash before the index write
            // landed, or a repo that predates its bucket. Publish what is here.
            Some(index) => {
                tracing::info!(
                    index_version = index.version,
                    local_version = local.version,
                    "bucket index is behind the local repo; republishing local heads"
                );
                self.set_local(LocalHeads::InStep)?;
                if !self.republish_local_heads(&local)? {
                    tracing::warn!("could not republish local heads into the bucket index");
                }
            }
            None => {}
        }

        self.recover_workspace_shards()?;
        replay.millis = started.elapsed().as_millis() as u64;
        self.record_boot_replay(replay);
        Ok(())
    }

    /// Put an imported history into a bucket that must be empty. The import is
    /// durable when this returns.
    pub(super) fn seed_empty_bucket(&self) -> Result<()> {
        let occupied = self.reload_index()?.is_some()
            || self.bucket.get(super::storage_v2::MANIFEST_KEY)?.is_some();
        self.set_local(LocalHeads::InStep)?;
        anyhow::ensure!(
            !occupied && self.republish_local_heads(&self.read_heads_metadata()?)?,
            "cannot import into a bucket that already holds a repository"
        );
        self.clear_bootstrap_heads()
    }

    fn record_boot_replay(&self, replay: BootReplay) {
        match self.boot_replay.lock() {
            Ok(mut slot) => *slot = replay,
            Err(err) => tracing::warn!(error = %err, "cannot record what boot replay did"),
        }
    }

    /// What the boot-time replay did, for the status surface.
    pub(super) fn boot_replay(&self) -> BootReplay {
        self.boot_replay
            .lock()
            .map(|slot| slot.clone())
            .unwrap_or_default()
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_wal_entry() -> wal::WalEntry {
        let view = jj_tandem_jj::protos::simple_op_store::View::default().encode_to_vec();
        let (view_id, _) = ids::view_with_id(&view).unwrap();
        let parents = vec![vec![3; 64], vec![5; 64]];
        let operation = jj_tandem_jj::protos::simple_op_store::Operation {
            view_id: view_id.clone(),
            parents: parents.clone(),
            ..Default::default()
        }
        .encode_to_vec();
        let (op_id, _) = ids::operation_with_id(&operation).unwrap();
        wal::WalEntry {
            op_id: op_id.clone(),
            parents,
            records: vec![
                wal::WalRecord {
                    kind: wal::RecordKind::View,
                    id: view_id,
                    data: view,
                },
                wal::WalRecord {
                    kind: wal::RecordKind::Operation,
                    id: op_id,
                    data: operation,
                },
            ],
        }
    }

    #[test]
    fn wal_identity_validation_rejects_inconsistent_but_decodable_entries() {
        let valid = valid_wal_entry();
        validate_wal_entry(&to_hex(&valid.op_id), &valid).unwrap();
        assert!(
            validate_wal_entry(&to_hex(&vec![0; 64]), &valid).is_err(),
            "wrong key"
        );
        assert!(
            validate_wal_entry(&to_hex(&valid.op_id).to_uppercase(), &valid).is_err(),
            "uppercase key alias"
        );

        type Mutation = fn(&mut wal::WalEntry);
        let cases: &[(&str, Mutation)] = &[
            ("header ID", |entry| entry.op_id[0] ^= 1),
            ("operation record ID", |entry| entry.records[1].id[0] ^= 1),
            ("operation content", |entry| {
                let mut proto = jj_tandem_jj::protos::simple_op_store::Operation::decode(
                    entry.records[1].data.as_slice(),
                )
                .unwrap();
                proto.metadata = Some(jj_tandem_jj::protos::simple_op_store::OperationMetadata {
                    description: "altered".to_string(),
                    ..Default::default()
                });
                entry.records[1].data = proto.encode_to_vec();
            }),
            ("view record ID", |entry| entry.records[0].id[0] ^= 1),
            ("view content", |entry| {
                entry.records[0].data = jj_tandem_jj::protos::simple_op_store::View {
                    head_ids: vec![vec![1; 20]],
                    ..Default::default()
                }
                .encode_to_vec();
            }),
            ("operation view link", |entry| {
                let mut proto = jj_tandem_jj::protos::simple_op_store::Operation::decode(
                    entry.records[1].data.as_slice(),
                )
                .unwrap();
                proto.view_id = vec![9; 64];
                entry.records[1].data = proto.encode_to_vec();
                let (id, _) = ids::operation_with_id(&entry.records[1].data).unwrap();
                entry.records[1].id = id.clone();
                entry.op_id = id;
            }),
            ("parent ID", |entry| entry.parents[0][0] ^= 1),
            ("parent order", |entry| entry.parents.reverse()),
            ("missing operation", |entry| {
                entry.records.pop();
            }),
            ("missing view", |entry| {
                entry.records.remove(0);
            }),
            ("duplicate view", |entry| {
                entry.records.insert(0, entry.records[0].clone())
            }),
            ("duplicate operation", |entry| {
                entry.records.insert(0, entry.records[1].clone())
            }),
            ("tail order", |entry| entry.records.swap(0, 1)),
            ("blob after operation", |entry| {
                entry.records.push(blob(1, 1))
            }),
            ("malformed operation", |entry| {
                entry.records[1].data = vec![255]
            }),
            ("malformed view", |entry| entry.records[0].data = vec![255]),
            ("missing ref target value", |entry| {
                entry.records[0].data = jj_tandem_jj::protos::simple_op_store::View {
                    git_head: Some(Default::default()),
                    ..Default::default()
                }
                .encode_to_vec();
            }),
        ];
        for (name, mutate) in cases {
            let mut entry = valid.clone();
            mutate(&mut entry);
            assert!(
                validate_wal_entry(&to_hex(&entry.op_id), &entry).is_err(),
                "accepted {name}"
            );
        }
    }

    #[test]
    fn wal_identity_hashes_semantic_values_not_protobuf_bytes() {
        let mut entry = valid_wal_entry();
        for record in &mut entry.records {
            // Unknown field 127, varint 1: protobuf ignores it, jj IDs do too.
            record.data.extend_from_slice(&[0xf8, 0x07, 0x01]);
        }
        validate_wal_entry(&to_hex(&entry.op_id), &entry).unwrap();
    }

    fn blob(tag: u8, len: usize) -> wal::WalRecord {
        wal::WalRecord {
            kind: wal::RecordKind::File,
            id: vec![tag],
            data: vec![tag; len],
        }
    }

    #[test]
    fn the_length_of_a_record_is_what_it_adds_to_an_entry() {
        let mut entry = entry(1, 7);
        let before = entry.encoded_len().unwrap();
        let mut record = blob(2, 5);
        record.id = vec![2; 20];
        let len = encoded_record_len(&record);
        entry.records.push(record);
        assert_eq!(entry.encoded_len().unwrap() - before, len);
        assert_eq!(len, RECORD_FRAME_BYTES + 5);
    }

    #[test]
    fn the_largest_set_of_objects_fits_an_entry_with_its_metadata() {
        checked_wal_size(&entry(1, ENTRY_OBJECT_LIMIT)).unwrap();
        let error = checked_wal_size(&entry(1, WAL_MAX_BYTES)).unwrap_err();
        assert!(error.to_string().contains("smaller parts"), "{error}");
    }

    #[test]
    fn a_full_host_budget_refuses_with_a_retryable_error() {
        let budget = StagingBudget::with_limit(5);
        budget.reserve(3).unwrap();
        let error = budget.reserve(3).unwrap_err();
        assert!(error.is::<HostBusy>(), "{error}");
        assert!(error.to_string().contains("try again"), "{error}");
        assert_eq!(budget.used(), 3);
        budget.release(3);
        budget.reserve(5).unwrap();
    }

    fn entry(tag: u8, len: usize) -> wal::WalEntry {
        wal::WalEntry {
            op_id: vec![tag],
            parents: Vec::new(),
            records: vec![blob(tag, len)],
        }
    }

    /// A cold boot walks the whole history, and a WAL entry carries content.
    /// The cache has to give way rather than hold the repository in memory —
    /// and it has to give way at the oldest end, because the walk applies the
    /// newest entry first.
    #[test]
    fn the_replay_cache_evicts_the_entry_it_needs_last() {
        let mut cache = ReplayCache::default();
        let half = REPLAY_CACHE_MAX_BYTES / 2 - ReplayCache::size_of(&entry(0, 0));

        cache.insert("oldest".to_string(), entry(1, half));
        cache.insert("middle".to_string(), entry(2, half));
        assert_eq!(cache.bytes, REPLAY_CACHE_MAX_BYTES);
        assert_eq!(cache.entries.len(), 2, "two halves fit");
        for (name, tag) in [("newer", 3), ("newest", 4)] {
            cache.insert(name.to_string(), entry(tag, half));
        }

        let mut kept: Vec<_> = cache.entries.keys().collect();
        kept.sort();
        assert_eq!(kept, ["newer", "newest"], "the oldest are applied last");
        assert_eq!(
            cache.bytes, REPLAY_CACHE_MAX_BYTES,
            "an evicted entry must not still be charged"
        );
    }

    #[test]
    fn a_cached_entry_is_charged_for_records_ids_and_data() {
        let mut entry = entry(0, 0);
        entry.records = vec![blob(1, 10), blob(2, 20)];
        assert_eq!(
            ReplayCache::size_of(&entry),
            2 * std::mem::size_of::<wal::WalRecord>() + 2 + 30
        );
    }

    /// One entry larger than the whole budget must still be kept: dropping it
    /// as it goes in would make every apply re-read it.
    #[test]
    fn the_replay_cache_keeps_an_oversized_entry() {
        let mut cache = ReplayCache::default();
        cache.insert("huge".to_string(), entry(1, REPLAY_CACHE_MAX_BYTES * 2));
        assert!(cache.entries.contains_key("huge"));
    }

    /// The cache is charged for what it keeps, so what it drops must be free.
    #[test]
    fn an_entry_without_contents_holds_only_its_history() {
        let mut full = entry(0, 10);
        for tag in 1..=200 {
            full.records.push(blob(tag, 10));
        }
        let mut commit = blob(201, 10);
        commit.kind = wal::RecordKind::Commit;
        full.records.push(commit.clone());

        let kept = without_contents(full);
        assert_eq!(kept.records, vec![commit]);
        assert!(kept.records.capacity() < 10, "{}", kept.records.capacity());
    }

    #[test]
    fn commits_of_one_entry_replay_parents_first() {
        let commit = |id: u8, parents: &[u8]| wal::WalRecord {
            kind: wal::RecordKind::Commit,
            id: vec![id; 20],
            data: jj_tandem_jj::protos::simple_store::Commit {
                parents: parents.iter().map(|id| vec![*id; 20]).collect(),
                ..Default::default()
            }
            .encode_to_vec(),
        };
        // Imported history is stored as Git has it.
        let mut raw = commit(7, &[]);
        let who = "A <a@example.com> 1 +0000";
        let contents = format!(
            "tree {}\nparent {}\nauthor {who}\ncommitter {who}\nparent 99\n\nparent 99\n",
            "00".repeat(20),
            "05".repeat(20)
        );
        raw.data = git_object::raw_record(Kind::Commit, contents.as_bytes());
        // 9 is in no record: it came with an earlier entry.
        let mut records = vec![
            raw,
            commit(5, &[3, 4]),
            blob(8, 1),
            commit(3, &[2]),
            commit(4, &[2]),
            commit(2, &[9]),
        ];
        for _ in 0..2 {
            let order: Vec<_> = commits_parents_first(&records)
                .unwrap()
                .into_iter()
                .map(|record| record.id[0])
                .collect();
            assert_eq!(order.len(), 5);
            assert_eq!((order[0], &order[3..]), (2, &[5, 7][..]), "{order:?}");
            records.reverse();
        }

        commits_parents_first(&[commit(1, &[2]), commit(2, &[1])]).unwrap_err();
    }
}
