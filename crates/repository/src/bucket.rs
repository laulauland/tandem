//! The bucket half of the server: WAL entries and the index object.
//!
//! The bucket is the durable source of truth.
//! Everything in this file exists
//! to keep one ordering: a WAL entry, then the index compare-and-swap, and only
//! then any local state — so a crash anywhere in between leaves the bucket
//! ahead of the repo, which `recover_from_bucket` replays on the next start.
//!
//! The rest of `Repository` — the RPC surface and the local jj repo — lives in the
//! parent module and is reached only through a handful of its methods:
//! `read_jj_op_heads`, the heads-metadata pair, the object/operation/view
//! accessors, and the bucket fields themselves.

use anyhow::{anyhow, bail, Context, Result};
use jj_lib::backend::{CommitId, TreeId, TreeValue};
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::{Operation, OperationId};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

use super::storage_v2::{raw_git_commit_parents, KIND_OPERATION};
use super::{
    from_hex, head_ids_for_wire, to_hex, write_bytes_if_missing, HeadsMetadata, Repository,
    UpdateResult, RAW_GIT_COMMIT_MAGIC,
};
use jj_tandem_jj::ids::{self, is_root_operation_hex};
use jj_tandem_storage::CasError;
use jj_tandem_wal as wal;
use prost::Message as _;

pub(super) fn record_kind_for_object(kind: &str) -> Option<wal::RecordKind> {
    match kind {
        "file" => Some(wal::RecordKind::File),
        "tree" => Some(wal::RecordKind::Tree),
        "commit" => Some(wal::RecordKind::Commit),
        "symlink" => Some(wal::RecordKind::Symlink),
        _ => None,
    }
}

pub(super) fn object_kind_for_record(kind: wal::RecordKind) -> Option<&'static str> {
    match kind {
        wal::RecordKind::File => Some("file"),
        wal::RecordKind::Tree => Some("tree"),
        wal::RecordKind::Commit => Some("commit"),
        wal::RecordKind::Symlink => Some("symlink"),
        wal::RecordKind::Operation | wal::RecordKind::View => None,
    }
}

/// Validate before trusting ancestry or writing the operation-file replay
/// sentinel. A decodable frame alone is not a consistent jj operation.
fn validate_wal_entry(op_hex: &str, entry: &wal::WalEntry) -> Result<()> {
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
/// ID or by time of upload, so a child may come before its parent.
fn commits_parents_first(records: &[wal::WalRecord]) -> Result<Vec<&wal::WalRecord>> {
    let mut commits = HashMap::new();
    for record in records {
        if record.kind == wal::RecordKind::Commit {
            commits.insert(&record.id[..], (record, commit_parents(record)?));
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

fn commit_parents(record: &wal::WalRecord) -> Result<Vec<Vec<u8>>> {
    if let Some(raw) = record.data.strip_prefix(RAW_GIT_COMMIT_MAGIC) {
        let parents = raw_git_commit_parents(raw);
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

// ─── Staging buffers ──────────────────────────────────────────────────────────

/// How many operation ids the durable-WAL-entry cache remembers. It is only a
/// cache: a miss costs one extra conditional put, which the bucket rejects as
/// already-present, so the memory ceiling is worth more than the perfect recall.
const DURABLE_OPS_CAPACITY: usize = 4096;

/// Operation ids whose WAL entry this process has already put in the bucket,
/// kept to a fixed size in insertion order.
#[derive(Default)]
pub(super) struct DurableOps {
    seen: HashSet<String>,
    order: VecDeque<String>,
}

impl DurableOps {
    fn contains(&self, op_hex: &str) -> bool {
        self.seen.contains(op_hex)
    }

    fn insert(&mut self, op_hex: &str) {
        if !self.seen.insert(op_hex.to_string()) {
            return;
        }
        self.order.push_back(op_hex.to_string());
        while self.order.len() > DURABLE_OPS_CAPACITY {
            if let Some(evicted) = self.order.pop_front() {
                self.seen.remove(&evicted);
            }
        }
    }
}

/// Objects written since the last publish, waiting to be folded into the next
/// WAL entry. Objects are content-addressed, so the same id staged twice is the
/// same bytes twice: stage it once and keep the buffer proportional to distinct
/// content rather than to request count.
pub(super) struct PendingBlobs {
    records: Vec<wal::WalRecord>,
    staged: HashSet<(u8, Vec<u8>)>,
    bytes: usize,
    encoded_bytes: usize,
    encoded_limit: usize,
    host_budget: Arc<StagingBudget>,
}

fn record_kind_key(kind: wal::RecordKind) -> u8 {
    match kind {
        wal::RecordKind::File => 1,
        wal::RecordKind::Symlink => 2,
        wal::RecordKind::Tree => 3,
        wal::RecordKind::Commit => 4,
        wal::RecordKind::View => 5,
        wal::RecordKind::Operation => 6,
    }
}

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
                anyhow!(
                    "the host is holding {current} bytes of staged objects (limit {})",
                    self.limit
                )
            })
    }

    pub(super) fn release(&self, bytes: usize) {
        self.bytes.fetch_sub(bytes, Ordering::AcqRel);
    }

    /// Bytes on this host that no publish has stored yet: from uploads, and from
    /// a land or bookmark change while it runs.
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

impl Default for PendingBlobs {
    fn default() -> Self {
        Self::new(Arc::new(StagingBudget::default()))
    }
}

impl PendingBlobs {
    pub(super) fn new(host_budget: Arc<StagingBudget>) -> Self {
        Self {
            records: Vec::new(),
            staged: HashSet::new(),
            bytes: 0,
            encoded_bytes: 0,
            encoded_limit: PENDING_BLOBS_MAX_BYTES,
            host_budget,
        }
    }
}

impl Drop for PendingBlobs {
    fn drop(&mut self) {
        self.host_budget.release(self.bytes);
    }
}

/// The staging buffer holds objects until the next publish, so its size is set
/// by how much a client writes before it commits. Past this much, say so once:
/// a silent buffer is worse than a loud one.
const PENDING_BLOBS_WARN_BYTES: usize = 48 * 1024 * 1024;

/// And past this much, refuse. A client that writes without ever publishing —
/// or a bucket outage that makes every publish fail and restage — otherwise
/// grows the server's memory without limit. Refusing the write is backpressure
/// the client can act on; running the server out of memory is not.
const WAL_MAX_BYTES: usize = 64 * 1024 * 1024;
// Leave room for framing plus the operation and view. Without a reserve, a
// single accepted 64 MiB blob can never be published even with the smallest
// possible operation, permanently wedging that repository's staging buffer.
// lib.rs bounds the encoded operation, view, parent count, and total parent ID
// bytes. Eight MiB covers those complete bounds plus record/entry framing.
const WAL_METADATA_RESERVE_BYTES: usize = 8 * 1024 * 1024;
const PENDING_BLOBS_MAX_BYTES: usize = WAL_MAX_BYTES - WAL_METADATA_RESERVE_BYTES;

/// What a record adds to a WAL entry: a kind byte, then the ID and the data,
/// each behind a four-byte length.
pub(super) fn encoded_record_len(record: &wal::WalRecord) -> usize {
    1 + 4 + record.id.len() + 4 + record.data.len()
}

fn checked_wal_size(entry: &wal::WalEntry) -> Result<usize> {
    let encoded_len = entry.encoded_len()?;
    if encoded_len > WAL_MAX_BYTES {
        bail!(
            "WAL entry needs {encoded_len} encoded bytes (limit {WAL_MAX_BYTES}); publish less staged data"
        );
    }
    Ok(encoded_len)
}

impl PendingBlobs {
    #[cfg(test)]
    fn with_encoded_limit(host_budget: Arc<StagingBudget>, encoded_limit: usize) -> Self {
        let mut pending = Self::new(host_budget);
        pending.set_encoded_limit(encoded_limit);
        pending
    }

    #[cfg(test)]
    pub(super) fn set_encoded_limit(&mut self, encoded_limit: usize) {
        self.encoded_limit = encoded_limit;
    }

    pub(super) fn host_budget(&self) -> Arc<StagingBudget> {
        self.host_budget.clone()
    }

    /// How many encoded bytes of objects one publish may carry.
    pub(super) fn encoded_limit(&self) -> usize {
        self.encoded_limit
    }

    /// Accept a newly written object. Fails once the buffer is over its cap.
    pub(super) fn stage(&mut self, record: wal::WalRecord) -> Result<()> {
        let key = (record_kind_key(record.kind), record.id.clone());
        if self.staged.contains(&key) {
            return Ok(());
        }
        let encoded_bytes = encoded_record_len(&record);
        if self
            .encoded_bytes
            .checked_add(encoded_bytes)
            .is_none_or(|next| next > self.encoded_limit)
        {
            bail!(
                "the server is holding {} encoded bytes of objects that no publish has made durable yet \
                 (limit {}); commit an operation to flush them",
                self.encoded_bytes,
                self.encoded_limit
            );
        }
        self.host_budget.reserve(record.data.len())?;
        self.encoded_bytes += encoded_bytes;
        self.accept(record);
        Ok(())
    }

    fn accept(&mut self, record: wal::WalRecord) {
        let key = (record_kind_key(record.kind), record.id.clone());
        if !self.staged.insert(key) {
            return;
        }
        let before = self.bytes;
        self.bytes += record.data.len();
        self.records.push(record);
        if before <= PENDING_BLOBS_WARN_BYTES && self.bytes > PENDING_BLOBS_WARN_BYTES {
            tracing::warn!(
                bytes = self.bytes,
                objects = self.records.len(),
                "staged objects are large and not yet durable; no publish has drained them"
            );
        }
    }

    fn take(&mut self) -> Vec<wal::WalRecord> {
        // The publish owns the records, but their IDs and bytes stay charged
        // until its index commits. Uploads may arrive while the bucket writes.
        std::mem::take(&mut self.records)
    }

    /// Put objects back at the front, so a publish that could not carry them
    /// leaves them ahead of anything written since.
    ///
    /// IDs and bytes remained charged while the publish held the records, so
    /// restoring them neither consumes capacity nor runs deduplication again.
    fn restage(&mut self, mut records: Vec<wal::WalRecord>) {
        let tail = self.take();
        records.extend(tail);
        self.records = records;
    }

    fn committed(&mut self, records: &[wal::WalRecord]) {
        for record in records {
            let key = (record_kind_key(record.kind), record.id.clone());
            if object_kind_for_record(record.kind).is_some() && self.staged.remove(&key) {
                self.bytes -= record.data.len();
                self.encoded_bytes -= encoded_record_len(record);
                self.host_budget.release(record.data.len());
            }
        }
    }
}

/// Owns the drained records until the index makes their WAL replayable.
/// Every earlier return restores them, including CAS loss and failed reads.
pub(super) struct PendingPublish<'a> {
    pending: &'a std::sync::Mutex<PendingBlobs>,
    entry: wal::WalEntry,
    committed: bool,
}

impl PendingPublish<'_> {
    pub(super) fn mark_index_committed(mut self) -> Result<()> {
        self.pending
            .lock()
            .map_err(|e| anyhow!("pending blobs lock: {e}"))?
            .committed(&self.entry.records);
        self.committed = true;
        Ok(())
    }
}

impl Drop for PendingPublish<'_> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let records = std::mem::take(&mut self.entry.records)
            .into_iter()
            .filter(|record| object_kind_for_record(record.kind).is_some())
            .collect();
        match self.pending.lock() {
            Ok(mut pending) => pending.restage(records),
            Err(err) => {
                tracing::error!(error = %err, "cannot restore objects after an uncommitted publish")
            }
        }
    }
}

// ─── Durable writes and recovery ──────────────────────────────────────────────

impl Repository {
    /// Take the objects written since the last publish.
    fn drain_pending_blobs(&self) -> Result<Vec<wal::WalRecord>> {
        Ok(self
            .pending_blobs
            .lock()
            .map_err(|e| anyhow!("pending blobs lock: {e}"))?
            .take())
    }

    fn wal_entry_already_written(&self, op_hex: &str) -> Result<bool> {
        Ok(self
            .durable_ops
            .lock()
            .map_err(|e| anyhow!("durable ops lock: {e}"))?
            .contains(op_hex))
    }

    fn remember_durable_wal_entry(&self, op_hex: &str) -> Result<()> {
        self.durable_ops
            .lock()
            .map_err(|e| anyhow!("durable ops lock: {e}"))?
            .insert(op_hex);
        Ok(())
    }

    /// Whether the bucket already holds this operation's WAL entry.
    ///
    /// The in-process cache answers first, because it is free. On a miss the
    /// bucket is asked, and a hit is cached: a fresh process starts with an
    /// empty cache, and without this the ancestry walk would descend to the
    /// root operation on the first publish after every restart and re-put an
    /// entry body for each operation in history.
    fn wal_entry_is_durable(&self, op_hex: &str) -> Result<bool> {
        if self.wal_entry_already_written(op_hex)? {
            return Ok(true);
        }
        let key = wal::wal_key(op_hex);
        let exists = self
            .bucket
            .exists(&key)
            .with_context(|| format!("check WAL entry {key}"))?;
        tracing::debug!(
            op_id = %op_hex,
            wal_bucket_calls = 1,
            wal_bucket_bytes = 0,
            exists,
            "checked WAL ancestry"
        );
        if !exists {
            return Ok(false);
        }
        self.remember_durable_wal_entry(op_hex)?;
        Ok(true)
    }

    /// An operation out of the local op store, by hex id.
    fn read_operation_by_hex(&self, op_hex: &str) -> Result<(OperationId, Operation)> {
        let op_id = OperationId::new(from_hex(op_hex)?);
        let operation = pollster::block_on(self.repo_loader.op_store().read_operation(&op_id))
            .map_err(|e| anyhow!("read operation {op_hex}: {e}"))?;
        Ok((op_id, operation))
    }

    /// The operation and its view, as the tail records of a WAL entry, plus
    /// the operation's parents.
    fn operation_records(&self, op_hex: &str) -> Result<(Vec<wal::WalRecord>, Vec<Vec<u8>>)> {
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
    fn put_wal_entry(&self, op_hex: &str, entry: &wal::WalEntry) -> Result<bool> {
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
            bail!("injected bucket failure while writing WAL entry {key}");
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
        self.remember_durable_wal_entry(op_hex)?;
        Ok(stored)
    }

    /// Write the WAL entry for a publish: the operation, its view, and every
    /// object staged since the last publish.
    pub(super) fn write_publish_wal_entry(
        &self,
        op_hex: &str,
    ) -> Result<Option<PendingPublish<'_>>> {
        if is_root_operation_hex(op_hex) {
            // jj's root operation is synthetic: no stored operation, no view,
            // nothing to make durable. Staged objects stay staged.
            return Ok(None);
        }

        // A retried publish — the index CAS conflicted, the client came back
        // with the same operation. The entry for it is already in the bucket
        // and immutable, so it cannot take anything more. Objects staged since
        // the first attempt belong to whichever publish comes next; draining
        // them here would drop them into an entry that refuses them, and they
        // would be durable nowhere while a later head that reaches them gets
        // acknowledged.
        if self.wal_entry_is_durable(op_hex)? {
            tracing::debug!(
                op_id = %op_hex,
                "publish retried; keeping staged objects for the next publish"
            );
            return Ok(None);
        }

        // Any parent the bucket does not hold yet — a merge this server minted
        // while reconciling heads is the usual one — goes in first, so this
        // entry is never acknowledged over a gap in its own ancestry.
        for parent in self.operation_parent_hexes(op_hex)? {
            self.ensure_wal_entry(&parent)
                .with_context(|| format!("make parent of {op_hex} durable"))?;
        }

        let op_id = from_hex(op_hex)?;
        let mut publish = PendingPublish {
            pending: &self.pending_blobs,
            entry: wal::WalEntry {
                op_id,
                parents: Vec::new(),
                records: self.drain_pending_blobs()?,
            },
            committed: false,
        };
        let (tail, parents) = self.operation_records(op_hex)?;
        publish.entry.records.extend(tail);
        publish.entry.parents = parents;
        if !self.put_wal_entry(op_hex, &publish.entry)? {
            // Another writer, or an earlier life of this process, wrote this
            // entry. Its record list is not the one just built, and the entry
            // is immutable — so the drained objects went back on the staging
            // queue instead of being swallowed by the bucket's refusal to
            // overwrite.
            tracing::warn!(
                op_id = %op_hex,
                "WAL entry existed already; restaging this publish's objects"
            );
            return Ok(None);
        }
        Ok(Some(publish))
    }

    /// Write the WAL entry for an operation whose objects are all in `blobs`.
    /// Objects that clients have staged are not touched.
    pub(super) fn write_batch_wal_entry(
        &self,
        op_hex: &str,
        blobs: Vec<wal::WalRecord>,
    ) -> Result<()> {
        for parent in self.operation_parent_hexes(op_hex)? {
            self.ensure_wal_entry(&parent)
                .with_context(|| format!("make parent of {op_hex} durable"))?;
        }
        let (tail, parents) = self.operation_records(op_hex)?;
        let mut records = blobs;
        records.extend(tail);
        let entry = wal::WalEntry {
            op_id: from_hex(op_hex)?,
            parents,
            records,
        };
        if !self.put_wal_entry(op_hex, &entry)? {
            // The bucket client may have retried a put that did succeed. Any
            // other entry under this key cannot be trusted to hold the blobs.
            anyhow::ensure!(
                self.fetch_wal_entry(op_hex)? == entry,
                "the bucket already holds a different WAL entry for operation {op_hex}; retry"
            );
        }
        Ok(())
    }

    /// Ancestor entries contain their view and operation, without staged blobs.
    fn put_operation_wal_entry(&self, op_hex: &str) -> Result<bool> {
        let (records, parents) = self.operation_records(op_hex)?;
        let entry = wal::WalEntry {
            op_id: from_hex(op_hex)?,
            parents,
            records,
        };
        self.put_wal_entry(op_hex, &entry)
    }

    /// Make sure an operation has a WAL entry, writing one if this process has
    /// not already. Covers merge operations the server creates itself when it
    /// reconciles divergent heads.
    fn ensure_wal_entry(&self, op_hex: &str) -> Result<()> {
        // The whole missing ancestry, not just this operation. A reconcile
        // merge the server mints on its own never reaches a WAL entry through
        // a publish of its own: by the time the next operation is published,
        // the merge is no longer a head, so a head-only pass walks straight
        // past it. Its child names it as a parent, so replay would stop at an
        // operation the bucket never received.
        //
        // Parents are written before children, so an interrupted walk leaves a
        // shorter but still connected chain instead of an entry whose parent is
        // unreachable. The walk stops at the first ancestor the bucket already
        // holds — asked of the bucket, not only of this process's cache, so a
        // restart does not turn the first publish into a full history re-upload
        // — and the steady-state cost is one existence check.
        enum Step {
            Visit(String),
            Write(String),
        }

        let mut seen: HashSet<String> = HashSet::new();
        let mut written = 0usize;
        let mut stack = vec![Step::Visit(op_hex.to_string())];
        while let Some(step) = stack.pop() {
            match step {
                Step::Visit(hex) => {
                    if is_root_operation_hex(&hex) || !seen.insert(hex.clone()) {
                        continue;
                    }
                    if self.wal_entry_is_durable(&hex)? {
                        continue;
                    }
                    let parents = self.operation_parent_hexes(&hex)?;
                    stack.push(Step::Write(hex));
                    for parent in parents {
                        stack.push(Step::Visit(parent));
                    }
                }
                Step::Write(hex) => {
                    // No leading records: an ancestor's entry carries only the
                    // operation and its view. The blobs belong to the publish
                    // that drains them, not to this walk.
                    self.put_operation_wal_entry(&hex)?;
                    written += 1;
                }
            }
        }
        tracing::debug!(
            op_id = %op_hex,
            history_operations = seen.len(),
            wal_entries_written = written,
            "completed durable ancestry walk"
        );
        Ok(())
    }

    /// The parents of an operation, as hex ids.
    fn operation_parent_hexes(&self, op_hex: &str) -> Result<Vec<String>> {
        let (_, operation) = self.read_operation_by_hex(op_hex)?;
        Ok(operation.parents.iter().map(|id| id.hex()).collect())
    }

    /// Publish an op-head set to the bucket index. Returns false on a CAS
    /// conflict, which the caller surfaces as a retryable version mismatch.
    pub(super) fn publish_index(
        &self,
        version: u64,
        op_heads: &[String],
        workspace_heads: &BTreeMap<String, String>,
    ) -> Result<bool> {
        for head in op_heads {
            self.ensure_wal_entry(head)?;
        }

        let index = wal::IndexObject {
            version,
            op_heads: op_heads.to_vec(),
            workspace_heads: workspace_heads.clone(),
        };
        let encoded = index.encode()?;

        if self.faults.take_index_write_failure() {
            bail!("injected bucket failure while writing the index object");
        }

        if !self.bucket_conditional_put {
            // No conditional put: this server's mutex is the only arbiter.
            let etag = self.bucket.put_overwrite(wal::INDEX_KEY, &encoded)?;
            self.set_index_etag(Some(etag))?;
            return Ok(true);
        }

        let expected = self.index_etag()?;
        match self
            .bucket
            .compare_and_put(wal::INDEX_KEY, &encoded, expected.as_deref())
        {
            Ok(etag) => {
                self.set_index_etag(Some(etag))?;
                tracing::debug!(version, heads = op_heads.len(), "index object updated");
                Ok(true)
            }
            Err(CasError::Conflict) => {
                tracing::debug!(version, "index object CAS conflict");
                Ok(false)
            }
            Err(CasError::Other(err)) => Err(err.context("update index object")),
        }
    }

    /// Publish a head set the server derived on its own — the merge operation a
    /// reconcile mints — and return the head set that may be acknowledged.
    ///
    /// This runs after the publish is durable in the bucket and applied to the
    /// local repo, so it cannot fail anything. A head is only acknowledged once
    /// the bucket holds the operation behind it, so if the merge operation's
    /// WAL entry cannot be written — one 500 from the bucket is enough — the
    /// answer is `already_durable`, the set the index has just committed, not
    /// an error. The merge is re-derivable from its parents, which are durable,
    /// and the next publish restates the settled head set at a higher version.
    /// Failing here instead would fail an RPC whose operation had already
    /// landed, and the client's retry would rewrite the same change.
    ///
    /// The index write that names the derived heads is best effort for the same
    /// reason.
    pub(super) fn publish_derived_heads(
        &self,
        version: u64,
        op_heads: &[String],
        already_durable: &[String],
        workspace_heads: &BTreeMap<String, String>,
    ) -> Vec<String> {
        for head in op_heads {
            let result = match self.faults.derived_head_wal_fault() {
                Some(err) => Err(err),
                None => self
                    .ensure_wal_entry(head)
                    .with_context(|| format!("make derived op head {head} durable")),
            };
            if let Err(err) = result {
                tracing::warn!(
                    op_id = %head,
                    error = %err,
                    "could not make a derived op head durable; acknowledging the head set the index already holds"
                );
                return already_durable.to_vec();
            }
        }
        self.mirror_reconciled_index(version, op_heads, workspace_heads);
        op_heads.to_vec()
    }

    /// Mirror a head set the server derived on its own — a reconcile merge, or
    /// the head set after a publish settled — into the index. Best effort: the
    /// operations it names are already durable, and the next publish resyncs.
    fn mirror_reconciled_index(
        &self,
        version: u64,
        op_heads: &[String],
        workspace_heads: &BTreeMap<String, String>,
    ) {
        match self.publish_index(version, op_heads, workspace_heads) {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!(
                    version,
                    "index CAS conflict while mirroring reconciled heads"
                );
                // Keep the old etag. The next publish must conflict and adopt
                // the winner's heads before it can replace the index.
            }
            Err(err) => {
                tracing::warn!(version, error = %err, "could not mirror reconciled heads to the index");
            }
        }
    }

    /// The op-head set the pending update produces, computed before the local
    /// apply so the bucket can commit ahead of the repo.
    pub(super) fn prospective_op_heads(
        &self,
        old_ids: &[OperationId],
        new_id: &OperationId,
    ) -> Result<Vec<String>> {
        let retired: HashSet<String> = old_ids.iter().map(|id| id.hex()).collect();
        let mut heads: Vec<String> = self
            .read_jj_op_heads()?
            .into_iter()
            .filter(|head| !retired.contains(head))
            .collect();
        heads.push(new_id.hex());
        heads.sort();
        heads.dedup();
        Ok(heads)
    }

    /// The index moved under us. Resynchronize from the bucket and report the
    /// same retryable version mismatch a local version conflict reports, so
    /// the client's existing retry loop handles it unchanged.
    pub(super) fn index_conflict_result(&self, metadata: HeadsMetadata) -> Result<UpdateResult> {
        let mut version = metadata.version;
        let mut workspace_heads = metadata.workspace_heads;

        if let Some((bytes, etag)) = self.bucket.get_with_etag(wal::INDEX_KEY)? {
            let index = wal::IndexObject::decode(&bytes)?;
            if index.version > version {
                // If the adoption fails, do not take the version: reporting the
                // stale one costs another retry, and losing a head costs the
                // head. The client's retry recomputes the head set from the
                // local repo's heads, so a version adopted without the heads
                // behind it would let the retry CAS a set that silently drops
                // the other writer's head — last writer wins, against
                // invariant 6.
                let (heads, entries) = self
                    .adopt_index(&index)
                    .context("replay the bucket's op heads after an index CAS conflict")?;
                version = index.version;
                workspace_heads = index.workspace_heads.clone();
                tracing::debug!(
                    heads,
                    entries,
                    version,
                    "adopted the bucket index after a conflict"
                );
            }
            // Never authorize a retry against heads we failed to materialize.
            self.set_index_etag(Some(etag))?;
        }

        let heads = self.read_jj_op_heads()?;
        tracing::debug!(version, "index CAS conflict; asking the client to retry");
        Ok(UpdateResult {
            ok: false,
            heads: head_ids_for_wire(&heads),
            version,
            workspace_heads,
        })
    }

    /// Whether the fault seam wants this index write to look like a CAS
    /// conflict, so the retryable path can be exercised without a second
    /// writer.
    pub(super) fn inject_index_conflict(&self) -> bool {
        if !self.faults.take_index_cas_conflict() {
            return false;
        }
        self.stage_injected_object_during_conflict();
        true
    }

    /// The object a second client "wrote" between two attempts of a retried
    /// publish — the window in which a drained staging buffer can lose objects.
    fn stage_injected_object_during_conflict(&self) {
        let Some(content) = self.faults.object_for_index_conflict() else {
            return;
        };
        match self.put_object_sync("file", &content) {
            Ok((id, _)) => tracing::warn!(
                object = %to_hex(&id),
                "staged an injected object during an injected index conflict"
            ),
            Err(err) => {
                tracing::error!(error = %err, "could not stage the injected object")
            }
        }
    }

    fn index_etag(&self) -> Result<Option<String>> {
        Ok(self
            .index_etag
            .lock()
            .map_err(|e| anyhow!("index etag lock: {e}"))?
            .clone())
    }

    fn set_index_etag(&self, etag: Option<String>) -> Result<()> {
        *self
            .index_etag
            .lock()
            .map_err(|e| anyhow!("index etag lock: {e}"))? = etag;
        Ok(())
    }

    /// Re-read the index from the bucket, refreshing the cached etag.
    fn reload_index(&self) -> Result<Option<wal::IndexObject>> {
        match self.bucket.get_with_etag(wal::INDEX_KEY)? {
            Some((bytes, etag)) => {
                self.set_index_etag(Some(etag))?;
                Ok(Some(wal::IndexObject::decode(&bytes)?))
            }
            None => {
                self.set_index_etag(None)?;
                Ok(None)
            }
        }
    }

    /// Write the files, symlinks and trees of a WAL entry or workspace shard
    /// into the local store. They may go in any order, before anything else.
    pub(super) fn replay_contents(&self, records: &[wal::WalRecord]) -> Result<()> {
        self.replay_objects(
            records
                .iter()
                .filter(|record| is_content_record(record.kind)),
        )
    }

    /// Write the contents of `entry`, and give back what is left to apply. One
    /// entry can hold every file of the repository, so a caller that waits for
    /// the parents of many entries must not hold them whole.
    pub(super) fn replay_and_drop_contents(&self, entry: wal::WalEntry) -> Result<wal::WalEntry> {
        self.replay_contents(&entry.records)?;
        Ok(without_contents(entry))
    }

    /// Write the commits of a WAL entry or workspace shard.
    ///
    /// Writing a conflicted commit reads its trees. They may be in another
    /// entry, even one of an operation that is no ancestor, so the contents of
    /// everything in the same replay go first.
    pub(super) fn replay_commits(&self, records: &[wal::WalRecord]) -> Result<()> {
        self.replay_objects(commits_parents_first(records)?)
    }

    fn replay_objects<'a>(
        &self,
        records: impl IntoIterator<Item = &'a wal::WalRecord>,
    ) -> Result<()> {
        for record in records {
            let Some(kind) = object_kind_for_record(record.kind) else {
                continue;
            };
            let (id, _) = self
                .write_object_sync(kind, &record.data)
                .with_context(|| format!("replay {kind} object"))?;
            if id != record.id {
                bail!(
                    "replayed {kind} object hashed to {} but WAL recorded {}",
                    to_hex(&id),
                    to_hex(&record.id)
                );
            }
        }
        Ok(())
    }

    /// Write a WAL entry's commits, view and operation into the local repo and
    /// make the operation a head. Its contents are there already. Idempotent —
    /// everything it writes is content-addressed.
    fn apply_wal_entry(&self, entry: &wal::WalEntry) -> Result<()> {
        self.replay_commits(&entry.records)?;
        for record in &entry.records {
            let directory = match record.kind {
                wal::RecordKind::Operation => "operations",
                wal::RecordKind::View => "views",
                _ => continue,
            };
            let path = self.op_store_path.join(directory).join(to_hex(&record.id));
            write_bytes_if_missing(&path, &record.data)?;
        }

        let op_id = OperationId::new(entry.op_id.clone());
        let parents: Vec<OperationId> = entry
            .parents
            .iter()
            .cloned()
            .map(OperationId::new)
            .collect();
        pollster::block_on(self.op_heads_store.update_op_heads(&parents, &op_id))
            .map_err(|e| anyhow!("replay op head {}: {e}", op_id.hex()))?;
        Ok(())
    }

    /// Whether the local op store already holds this operation.
    ///
    /// This is the replay's stop condition, and it is asked of the disk rather
    /// than of the head set on purpose: an operation is only ever written after
    /// its own ancestry, so finding one means the history below it is there
    /// too. That makes the same walk serve a cold boot and a warm one — on a
    /// warm boot it stops at the first ancestor and costs nothing.
    fn operation_is_local(&self, op_hex: &str) -> bool {
        self.op_store_path.join("operations").join(op_hex).exists()
    }

    // Compacted ancestors need no local files. DemandPagedOpStore serves
    // them from the catalog, but verify both identities before stopping replay.
    fn operation_is_replay_boundary(&self, op_hex: &str) -> Result<bool> {
        if self.operation_is_local(op_hex) {
            return Ok(true);
        }
        let id = from_hex(op_hex)?;
        if !self.catalog.contains(KIND_OPERATION, &id) {
            return Ok(false);
        }
        let bytes = self
            .catalog
            .fetch(KIND_OPERATION, &id)?
            .with_context(|| format!("checkpoint is missing operation {op_hex}"))?;
        let (actual, operation) = ids::operation_with_id(&bytes)
            .with_context(|| format!("decode checkpoint operation {op_hex}"))?;
        anyhow::ensure!(actual == id, "checkpoint operation does not match {op_hex}");
        let view_id = operation.view_id.as_bytes();
        if view_id.iter().any(|&byte| byte != 0) {
            let (actual, _) = ids::view_with_id(&self.get_view_sync(view_id)?)
                .with_context(|| format!("decode view for checkpoint operation {op_hex}"))?;
            anyhow::ensure!(
                actual == view_id,
                "checkpoint view does not match operation {op_hex}"
            );
        }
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

    /// Read one operation's WAL entry out of the bucket.
    fn fetch_wal_entry(&self, op_hex: &str) -> Result<wal::WalEntry> {
        let key = wal::wal_key(op_hex);
        let entry = self.read_wal_entry(&key, op_hex)?.ok_or_else(|| {
            anyhow!(
                "WAL entry {key} is missing from the bucket, so the operation history has a \
                 gap the local repo cannot be rebuilt across"
            )
        })?;
        tracing::debug!(op_id = %op_hex, "replaying a WAL entry");
        Ok(entry)
    }

    /// Replay `heads` and every ancestor the local repo is missing. Returns how
    /// many WAL entries it applied.
    ///
    /// This is the mirror image of `ensure_wal_entry`: that walk makes an
    /// operation's ancestry durable in the bucket, this one brings it back. A
    /// WAL entry carries only the blobs staged since the previous publish, so
    /// the objects an operation makes reachable are spread across its whole
    /// ancestry, and jj-lib walks the operation DAG to the root the first time
    /// it builds an index over a repo with no index segment. Applying a head
    /// without its ancestors gives a repo that answers `getHeads` and fails
    /// everything else.
    ///
    /// There are two passes, because a commit may need a tree that arrived with
    /// a sibling operation. The walk writes the contents of each entry as it
    /// finds it. Only then are commits and operations applied, parents before
    /// children, so an operation on disk still means that everything below it
    /// is there. Between the passes the cache holds entries without contents;
    /// one that it evicted is read again.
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

        let mut seen: HashSet<String> = HashSet::new();
        let mut cache = ReplayCache::default();
        let mut parents_first: Vec<String> = Vec::new();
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
                    if !heads.contains(&&hex) && self.operation_is_replay_boundary(&hex)? {
                        continue;
                    }
                    let entry = self
                        .replay_and_drop_contents(self.fetch_wal_entry(&hex)?)
                        .with_context(|| format!("replay the contents of WAL entry {hex}"))?;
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
        for hex in &parents_first {
            let entry = match entries.remove(hex) {
                Some(entry) => entry,
                None => self.fetch_wal_entry(hex)?,
            };
            self.apply_wal_entry(&entry)
                .with_context(|| format!("apply WAL entry {hex}"))?;
            self.faults.hold_replay_apply_if_armed();
            if self.faults.take_replay_apply_failure() {
                anyhow::bail!("injected failure after applying replay entry {hex}");
            }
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
    /// another writer's head, against invariant 6.
    fn adopt_index(&self, index: &wal::IndexObject) -> Result<(usize, usize)> {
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
        self.write_heads_metadata(&HeadsMetadata {
            version: index.version,
            workspace_heads: index.workspace_heads.clone(),
        })?;
        Ok(replayed)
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
    /// same bucket would disagree about the head set, and the op log — the
    /// audit trail invariant 7 rests on — would carry an entry that never
    /// happened.
    ///
    /// Only heads recorded at init are ever retired, and only once
    /// the bucket's own heads are on disk to take their place. A head that came
    /// from anywhere else is another writer's, and dropping one of those is
    /// last-writer-wins, against invariant 6.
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

    /// Put the local repo's head set into the index at the version the local
    /// metadata records. Returns false on a CAS conflict; what that means is
    /// the caller's to say.
    fn republish_local_heads(&self, local: &HeadsMetadata) -> Result<bool> {
        let heads = self.read_jj_op_heads()?;
        self.publish_index(local.version, &heads, &local.workspace_heads)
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
        let started = Instant::now();
        let mut local = self.read_heads_metadata()?;
        let mut replay = BootReplay::default();

        if let Some(manifest_bytes) = self
            .bucket
            .get(super::storage_v2::MANIFEST_KEY)
            .context("read Storage v2 manifest")?
        {
            let manifest = super::storage_v2::StorageManifest::decode(&manifest_bytes)?;
            let payload = self.load_checkpoint_catalog(&manifest)?;
            replay.checkpoint_loaded = true;
            // A stale disk may be behind the oldest remaining WAL entry.
            // Never rewind a warm repo that already reached this checkpoint.
            let incomplete_bootstrap = self.bootstrapped || self.has_unretired_bootstrap_heads()?;
            if incomplete_bootstrap || payload.version > local.version {
                self.restore_from_checkpoint(&payload)?;
                local = self.read_heads_metadata()?;
            }
        }

        let Some(index) = self.reload_index()? else {
            if !replay.checkpoint_loaded {
                // Fresh bucket. Seed it from local state so the first publish has
                // something to compare against.
                self.seed_bucket_from_local(&local)?;
            }
            self.recover_workspace_shards()?;
            replay.millis = started.elapsed().as_millis() as u64;
            self.record_boot_replay(replay);
            return Ok(());
        };

        let incomplete_bootstrap = self.bootstrapped || self.has_unretired_bootstrap_heads()?;
        if index.version > local.version || (incomplete_bootstrap && !replay.checkpoint_loaded) {
            // A repo that was just created has no history at all, so its
            // version-0 metadata says nothing about what the bucket holds: the
            // comparison that guards a warm boot would read an empty disk as
            // up to date at version 0 and serve an empty repo over a bucket
            // full of history.
            let (heads, entries) = self.adopt_index(&index)?;
            replay.heads = heads as u64;
            replay.entries = entries as u64;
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
        } else if index.version < local.version {
            // The repo is ahead of the bucket — a crash before the index write
            // landed, or a repo that predates its bucket. Publish what is here.
            tracing::info!(
                index_version = index.version,
                local_version = local.version,
                "bucket index is behind the local repo; republishing local heads"
            );
            if !self.republish_local_heads(&local)? {
                tracing::warn!("could not republish local heads into the bucket index");
            }
        }

        self.recover_workspace_shards()?;
        replay.millis = started.elapsed().as_millis() as u64;
        self.record_boot_replay(replay);
        Ok(())
    }

    /// Put a brand-new repo's starting state into an empty bucket.
    ///
    /// `ensure_wal_entry` carries an operation and its view but no objects: on
    /// the ordinary path the objects were staged by the client writes that
    /// preceded the publish. A repo init has no such publish behind it — jj
    /// creates the working-copy commit and its tree through the backend
    /// directly — so unless they are staged here, the first entry in the WAL
    /// names a view whose commit exists on this disk and nowhere else, and a
    /// repo materialized from that bucket is missing the one object every
    /// later view still points at.
    fn seed_bucket_from_local(&self, local: &HeadsMetadata) -> Result<()> {
        let mut pending_publishes = Vec::new();
        // Only a repo this process just created gets its objects seeded. An
        // existing repo pointed at an empty bucket is a different job —
        // backfilling a whole history — and doing it here would read the
        // repo's entire tip tree into the staging buffer during boot. Seed the
        // head set and let the next publish carry its own objects.
        if self.bootstrapped {
            for head in self.read_jj_op_heads()? {
                if let Err(err) = self.stage_operation_objects(&head) {
                    tracing::warn!(
                        op_id = %head,
                        error = %err,
                        "could not stage the objects this repo starts from; a repo materialized \
                         from this bucket may be missing them"
                    );
                }
                if let Some(publish) = self
                    .write_publish_wal_entry(&head)
                    .with_context(|| format!("seed the bucket with op head {head}"))?
                {
                    pending_publishes.push(publish);
                }
            }
        }

        if !self.republish_local_heads(local)? {
            tracing::warn!("could not seed the bucket index; another writer got there first");
            if let Some(index) = self.reload_index()? {
                self.adopt_index(&index)?;
            }
        } else {
            for publish in pending_publishes {
                publish.mark_index_committed()?;
            }
            self.clear_bootstrap_heads()?;
        }
        Ok(())
    }

    /// Stage every object an operation's view reaches, so the next WAL entry
    /// carries them. Used only for state this server created on its own.
    fn stage_operation_objects(&self, op_hex: &str) -> Result<()> {
        if is_root_operation_hex(op_hex) {
            return Ok(());
        }
        let (_, operation) = self.read_operation_by_hex(op_hex)?;
        let view = pollster::block_on(self.repo_loader.op_store().read_view(&operation.view_id))
            .map_err(|e| anyhow!("read view for operation {op_hex}: {e}"))?;

        let mut commits: Vec<CommitId> = view.wc_commit_ids.values().cloned().collect();
        for target in view.local_bookmarks.values() {
            commits.extend(target.present_adds().cloned());
        }
        for commit_id in commits {
            self.stage_commit_objects(&commit_id)?;
        }
        Ok(())
    }

    /// Stage a commit, the trees under it, and their file and symlink content.
    ///
    /// Parents are deliberately not followed. This exists for state the server
    /// minted locally — one empty commit at repo init — and a walk that
    /// recursed through history would read a whole existing repo into the
    /// staging buffer on the first boot that names a bucket.
    fn stage_commit_objects(&self, commit_id: &CommitId) -> Result<()> {
        let backend = self.store.backend();
        if commit_id == backend.root_commit_id() {
            return Ok(());
        }
        let commit = pollster::block_on(backend.read_commit(commit_id))
            .map_err(|e| anyhow!("read commit {}: {e}", commit_id.hex()))?;
        self.stage_object("commit", commit_id.as_bytes())?;

        let mut seen: HashSet<Vec<u8>> = HashSet::new();
        let mut trees: Vec<TreeId> = commit.root_tree.iter().cloned().collect();
        while let Some(tree_id) = trees.pop() {
            if !seen.insert(tree_id.as_bytes().to_vec()) {
                continue;
            }
            let tree = pollster::block_on(
                backend.read_tree(jj_lib::repo_path::RepoPath::root(), &tree_id),
            )
            .map_err(|e| anyhow!("read tree {}: {e}", tree_id.hex()))?;
            self.stage_object("tree", tree_id.as_bytes())?;
            for entry in tree.entries() {
                match entry.value() {
                    TreeValue::File { id, .. } => self.stage_object("file", id.as_bytes())?,
                    TreeValue::Symlink(id) => self.stage_object("symlink", id.as_bytes())?,
                    TreeValue::Tree(id) => trees.push(id.clone()),
                    TreeValue::GitSubmodule(_) => {}
                }
            }
        }
        Ok(())
    }

    /// Seed an empty bucket from a freshly imported local Git repository.
    ///
    /// Unlike `seed_bucket_from_local`, this stages every reachable commit,
    /// tree, file, and symlink from the current view so cold recovery from an
    /// empty cache can rebuild the imported history without the source disk.
    pub(super) fn seed_imported_bucket(&self) -> Result<()> {
        let repo = pollster::block_on(self.repo_loader.load_at_head(None))
            .map_err(|e| anyhow!("load imported repository at head: {e}"))?;
        let mut pending_commits: Vec<CommitId> = Vec::new();
        {
            let view = repo.view();
            pending_commits.extend(view.wc_commit_ids().values().cloned());
            for (_, target) in view.local_bookmarks() {
                pending_commits.extend(target.present_adds().cloned());
            }
            pending_commits.extend(view.heads().iter().cloned());
        }
        // Every local operation's view is replayed on a cold boot, including
        // the initialization operation that preceded the import. Collect the
        // commits those views name too, so the replayed index never points at
        // an object the bucket did not carry.
        let mut seen_ops: HashSet<String> = HashSet::new();
        let mut pending_ops = self.read_jj_op_heads()?;
        while let Some(op_hex) = pending_ops.pop() {
            if is_root_operation_hex(&op_hex) || !seen_ops.insert(op_hex.clone()) {
                continue;
            }
            let (_, operation) = self.read_operation_by_hex(&op_hex)?;
            pending_ops.extend(operation.parents.iter().map(|id| id.hex()));
            let view =
                pollster::block_on(self.repo_loader.op_store().read_view(&operation.view_id))
                    .map_err(|e| anyhow!("read view for operation {op_hex}: {e}"))?;
            pending_commits.extend(view.wc_commit_ids.values().cloned());
            pending_commits.extend(view.head_ids.iter().cloned());
            for target in view.local_bookmarks.values() {
                pending_commits.extend(target.present_adds().cloned());
            }
            for target in view.local_tags.values() {
                pending_commits.extend(target.present_adds().cloned());
            }
            for remote_view in view.remote_views.values() {
                for target in remote_view.bookmarks.values() {
                    pending_commits.extend(target.target.present_adds().cloned());
                }
                for target in remote_view.tags.values() {
                    pending_commits.extend(target.target.present_adds().cloned());
                }
            }
            for target in view.git_refs.values().chain(view.git_heads.values()) {
                pending_commits.extend(target.present_adds().cloned());
            }
        }

        let root_commit_id = self.store.root_commit_id().clone();
        let mut seen_commits: HashSet<Vec<u8>> = HashSet::new();
        let mut seen_trees: HashSet<Vec<u8>> = HashSet::new();
        let mut staging_exceeded = false;

        while let Some(commit_id) = pending_commits.pop() {
            if commit_id == root_commit_id || !seen_commits.insert(commit_id.as_bytes().to_vec()) {
                continue;
            }
            let commit = self
                .store
                .get_commit(&commit_id)
                .map_err(|e| anyhow!("read commit {}: {e}", commit_id.hex()))?;
            for parent_id in commit.parent_ids() {
                if parent_id != &root_commit_id {
                    pending_commits.push(parent_id.clone());
                }
            }
            if !self.stage_imported_object("commit", commit_id.as_bytes())? {
                staging_exceeded = true;
                break;
            }

            let mut trees: Vec<TreeId> = commit.tree_ids().iter().cloned().collect();
            while let Some(tree_id) = trees.pop() {
                if !seen_trees.insert(tree_id.as_bytes().to_vec()) {
                    continue;
                }
                let tree = pollster::block_on(
                    self.store
                        .backend()
                        .read_tree(jj_lib::repo_path::RepoPath::root(), &tree_id),
                )
                .map_err(|e| anyhow!("read tree {}: {e}", tree_id.hex()))?;
                if !self.stage_imported_object("tree", tree_id.as_bytes())? {
                    staging_exceeded = true;
                    break;
                }
                for entry in tree.entries() {
                    let staged = match entry.value() {
                        TreeValue::File { id, .. } => {
                            self.stage_imported_object("file", id.as_bytes())?
                        }
                        TreeValue::Symlink(id) => {
                            self.stage_imported_object("symlink", id.as_bytes())?
                        }
                        TreeValue::Tree(id) => {
                            trees.push(id.clone());
                            true
                        }
                        TreeValue::GitSubmodule(_) => true,
                    };
                    if !staged {
                        staging_exceeded = true;
                        break;
                    }
                }
                if staging_exceeded {
                    break;
                }
            }
            if staging_exceeded {
                break;
            }
        }
        if staging_exceeded {
            tracing::warn!(
                "imported repository objects exceed the staging budget; seeding the bucket with \
                 the objects that fit"
            );
        }

        let local = self.read_heads_metadata()?;
        let mut pending_publishes = Vec::new();
        for head in self.read_jj_op_heads()? {
            if let Some(publish) = self
                .write_publish_wal_entry(&head)
                .with_context(|| format!("seed imported bucket with op head {head}"))?
            {
                pending_publishes.push(publish);
            }
        }
        if self.republish_local_heads(&local)? {
            for publish in pending_publishes {
                publish.mark_index_committed()?;
            }
        } else {
            tracing::warn!(
                "could not seed the imported bucket index; another writer got there first"
            );
            self.reload_index()?;
        }
        Ok(())
    }

    /// Stage one imported object, or report that it no longer fits the budget.
    fn stage_imported_object(&self, kind: &str, id: &[u8]) -> Result<bool> {
        let Some(record_kind) = record_kind_for_object(kind) else {
            return Ok(true);
        };
        let data = if kind == "commit" {
            let raw = self.raw_git_commit_bytes(&CommitId::new(id.to_vec()))?;
            let mut data = Vec::with_capacity(RAW_GIT_COMMIT_MAGIC.len() + raw.len());
            data.extend_from_slice(RAW_GIT_COMMIT_MAGIC);
            data.extend_from_slice(&raw);
            data
        } else {
            self.get_object_sync(kind, id)
                .with_context(|| format!("read {kind} {} to stage it", to_hex(id)))?
        };
        let mut pending = self
            .pending_blobs
            .lock()
            .map_err(|e| anyhow!("pending blobs lock: {e}"))?;
        match pending.stage(wal::WalRecord {
            kind: record_kind,
            id: id.to_vec(),
            data,
        }) {
            Ok(()) => Ok(true),
            Err(err) => {
                tracing::warn!(
                    kind,
                    id = %to_hex(id),
                    error = %err,
                    "imported object exceeds the staging budget; stopping object staging"
                );
                Ok(false)
            }
        }
    }

    /// Put one already-stored object into the staging buffer, in the same form
    /// a client write would have left it in.
    fn stage_object(&self, kind: &str, id: &[u8]) -> Result<()> {
        let Some(record_kind) = record_kind_for_object(kind) else {
            return Ok(());
        };
        let data = self
            .get_object_sync(kind, id)
            .with_context(|| format!("read {kind} {} to stage it", to_hex(id)))?;
        self.pending_blobs
            .lock()
            .map_err(|e| anyhow!("pending blobs lock: {e}"))?
            .stage(wal::WalRecord {
                kind: record_kind,
                id: id.to_vec(),
                data,
            })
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

    /// The staging buffer is a hard cap, not a warning. A client that writes
    /// and never publishes must be refused rather than grow the server's
    /// memory without limit.
    #[test]
    fn staging_refuses_writes_past_its_cap() {
        let mut pending = PendingBlobs::default();
        let per_record_framing = 10;
        let chunk = PENDING_BLOBS_MAX_BYTES / 4 - per_record_framing;

        for tag in 0..4u8 {
            pending
                .stage(blob(tag, chunk))
                .expect("staging under the cap must be accepted");
        }
        let in_flight = pending.take();
        pending
            .stage(blob(0, chunk))
            .expect("an identical retry needs no capacity, even during a publish");
        let err = pending
            .stage(blob(9, chunk))
            .expect_err("staging past the cap must be refused");
        assert!(
            err.to_string().contains("no publish has made durable"),
            "the refusal should say why: {err}"
        );
        pending.restage(in_flight);
        assert_eq!(
            pending.records.len(),
            4,
            "a refused write must not be buffered"
        );
        assert_eq!(pending.encoded_bytes, PENDING_BLOBS_MAX_BYTES);
        assert_eq!(pending.bytes, chunk * 4);
        let committed = pending.take();
        pending.committed(&committed);
        assert_eq!(pending.bytes, 0, "only an index commit releases capacity");
        assert!(pending.staged.is_empty());
    }

    #[test]
    fn host_staging_budget_counts_drained_records_until_commit() {
        let budget = Arc::new(StagingBudget::with_limit(5));
        let mut first = PendingBlobs::new(budget.clone());
        let mut second = PendingBlobs::new(budget.clone());
        first.stage(blob(1, 3)).unwrap();
        let publishing = first.take();
        assert_eq!(budget.used(), 3, "a publish in flight remains charged");
        let error = second.stage(blob(2, 3)).unwrap_err();
        assert!(error.to_string().contains("host is holding 3 bytes"));
        first.committed(&publishing);
        assert_eq!(budget.used(), 0);
        second.stage(blob(2, 3)).unwrap();
        assert_eq!(budget.used(), 3);
    }

    #[test]
    fn staging_limit_counts_each_records_id_and_framing() {
        let budget = Arc::new(StagingBudget::with_limit(100));
        let mut pending = PendingBlobs::with_encoded_limit(budget, 20);
        pending.stage(blob(1, 3)).unwrap(); // 1 tag + 4 + 1 id + 4 + 3 data = 13
        let error = pending.stage(blob(2, 3)).unwrap_err();
        assert!(error.to_string().contains("13 encoded bytes"));
        assert_eq!(pending.bytes, 3);
    }

    #[test]
    fn wal_refuses_a_sixty_four_mib_blob_before_encoding_it() {
        assert!(
            checked_wal_size(&entry(1, PENDING_BLOBS_MAX_BYTES)).is_ok(),
            "the largest accepted staging buffer needs a minimally framed escape path"
        );
        let entry = entry(1, WAL_MAX_BYTES);
        let error = checked_wal_size(&entry).unwrap_err();
        assert!(error.to_string().contains("publish less staged data"));
    }

    fn entry(tag: u8, len: usize) -> wal::WalEntry {
        wal::WalEntry {
            op_id: vec![tag],
            parents: Vec::new(),
            records: vec![blob(tag, len)],
        }
    }

    #[test]
    fn committing_a_batch_keeps_uploads_that_arrived_during_its_publish() {
        let mut pending = PendingBlobs::default();
        pending.stage(blob(1, 3)).unwrap();
        let published = pending.take();
        pending.stage(blob(1, 3)).unwrap();
        pending.stage(blob(2, 5)).unwrap();
        assert_eq!(pending.bytes, 8);

        pending.committed(&published);
        assert_eq!(pending.bytes, 5);
        assert_eq!(pending.encoded_bytes, 15);
        assert_eq!(pending.records, vec![blob(2, 5)]);
        assert_eq!(
            pending.staged,
            HashSet::from([(record_kind_key(wal::RecordKind::File), vec![2])])
        );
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
            id: vec![id],
            data: jj_tandem_jj::protos::simple_store::Commit {
                parents: parents.iter().map(|id| vec![*id]).collect(),
                ..Default::default()
            }
            .encode_to_vec(),
        };
        // Imported history is stored as Git has it.
        let mut raw = commit(7, &[]);
        raw.data = [
            RAW_GIT_COMMIT_MAGIC,
            b"tree 00\nparent 05\nauthor a\n\nparent 99\n",
        ]
        .concat();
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

    /// Restaging is not a new write. The objects were accepted already and the
    /// client has been told nothing about them, so dropping them at the cap
    /// would lose content a later head can reach.
    #[test]
    fn restaging_is_not_subject_to_the_cap() {
        let mut pending = PendingBlobs::default();
        let chunk = PENDING_BLOBS_MAX_BYTES / 2 - 10;

        pending.stage(blob(1, chunk)).expect("first stage");
        let drained = pending.take();
        pending.stage(blob(2, chunk)).expect("second stage");

        pending.restage(drained);
        assert_eq!(
            pending.records.len(),
            2,
            "restaged objects must survive even when the buffer is at its cap"
        );
        assert_eq!(
            pending.records[0].id,
            vec![1],
            "restaged objects go ahead of anything written since"
        );
    }
}
