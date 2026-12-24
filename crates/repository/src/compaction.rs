//! Compaction: pack what was published since the last checkpoint.
//!
//! 1. Under the repository lock, note which heads the index names: the cut.
//! 2. Without it, read what the cut adds to the checkpoint, and write that as
//!    segments, a run that says where their objects are, and new index files. All
//!    of these are immutable, and nobody reads them yet.
//! 3. Under the lock again, compare-and-swap the manifest that names them.
//! 4. Without it, delete what no checkpoint in use needs.
//!
//! A compaction that fails, or that loses the swap to another host, has changed
//! nothing. Its files stay behind, because another host may have written the
//! same ones and use them.

use anyhow::{anyhow, bail, ensure, Context as _, Result};
use jj_tandem_protocol::forge::CompactResponse;
use jj_tandem_storage::runs::{encode_run, run_key, runs_to_merge, Run};
use jj_tandem_storage::segments::blake2b_256_hex;
use jj_tandem_storage::CasError;
use jj_tandem_wal as wal;
use std::sync::Arc;

use super::checkpoint::{Checkpoint, Manifest, StoredManifest};
use super::compaction_delta::RunEntries;
use super::compaction_turns::{step, Effect, Event, Tail};
use super::faults::CrashWindow;
use super::storage_v2::MANIFEST_KEY;
use super::{from_hex, to_hex, Repository};

pub(super) const WAL_PREFIX: &str = "wal/";

impl Repository {
    /// Pack what the segments do not have yet, and write a checkpoint of the
    /// indexed heads. With `gc`, remove the WAL entries that it covers and the
    /// files that only the checkpoints before it needed.
    pub fn compact_sync(&self, gc: bool) -> Result<CompactResponse> {
        let _only_one = self
            .compaction_lock
            .lock()
            .map_err(|e| anyhow!("compaction lock: {e}"))?;
        self.turn(Event::Started)?;
        let result = self.compact(gc);
        let left = match &result {
            Ok(_) => self.uncompacted(),
            Err(_) => Err(anyhow!("the compaction failed")),
        };
        self.turn(left.map_or(Event::Failed, Event::Finished))?;
        result
    }

    /// Tell the decision when to compact what has happened, and do what it asks.
    pub(super) fn turn(&self, event: Event) -> Result<()> {
        let mut turns = self.lock_turns()?;
        let (next, effect) = step(*turns, event);
        *turns = next;
        match effect {
            Some(Effect::AskForTurn) => self.host.compaction_due.notify_one(),
            None => {}
        }
        Ok(())
    }

    fn lock_turns(&self) -> Result<std::sync::MutexGuard<'_, super::compaction_turns::Turns>> {
        self.compaction_turns
            .lock()
            .map_err(|e| anyhow!("compaction turns lock: {e}"))
    }

    /// Woken when [`Self::is_compaction_due`] becomes true.
    pub fn compaction_due(&self) -> Arc<tokio::sync::Notify> {
        self.host.compaction_due.clone()
    }

    /// Whether so much was published that this repository wants a compaction
    /// before the timer of the host starts one.
    pub fn is_compaction_due(&self) -> bool {
        self.lock_turns().is_ok_and(|turns| turns.is_waiting())
    }

    /// The published WAL entries that no checkpoint covers, as this process last
    /// counted them. It does not count before the first publish.
    pub fn compaction_tail(&self) -> Tail {
        self.lock_turns()
            .map(|turns| turns.tail())
            .unwrap_or_default()
    }

    fn compact(&self, gc: bool) -> Result<CompactResponse> {
        self.faults.refuse_if_halted()?;
        // Read before the index, so the index can only be newer.
        let stored = self.bucket.get_with_etag(MANIFEST_KEY)?;
        self.load_new_checkpoint()?;
        let base = self.catalog.checkpoint();
        let base_id = stored
            .as_ref()
            .map(|(bytes, _)| StoredManifest::decode(bytes).map(|manifest| manifest.id(bytes)))
            .transpose()?;
        ensure!(base.id() == base_id.as_deref(), CHANGED);
        let mut retired = base
            .manifest()
            .map_or(Vec::new(), |old| old.retired.clone());
        let mut sweep_error = None;
        let mut swept_checkpoints = 0;
        if gc {
            // The checkpoint that needed them is not the newest since the last
            // compaction. A host that is still opening it reads the newest.
            let swept = self.note_failed_sweep(self.sweep_retired(&retired), &mut sweep_error)?;
            if let Some(swept) = swept {
                swept_checkpoints = swept;
                retired.clear();
            }
        }

        let cut = {
            let _guard = self.begin_publish("compact")?;
            self.follow_new_index()?
        };
        self.faults.hold_compaction_if_armed();

        let packed = self.pack_new_objects(&cut.op_heads, &base)?;
        let entries = packed.entries;
        let mut response = CompactResponse {
            checkpoint_id: String::new(),
            new_segment_ids: packed.segments,
            packed_objects: packed.objects,
            packed_raw_bytes: packed.raw_bytes,
            packed_compressed_bytes: packed.compressed_bytes,
            live_segments: 0,
            swept_wal_entries: 0,
            swept_segments: 0,
            swept_checkpoints,
            sweep_error: None,
        };
        let base_is_current = base.legacy_key().is_none();
        let is_new = !base_is_current
            || !entries.is_empty()
            || base.manifest().map(Manifest::cut).as_ref() != Some(&cut);

        if is_new {
            self.faults.stop_at(CrashWindow::AfterSegmentWrite)?;
            let etag = stored.as_ref().map(|(_, etag)| &etag[..]);
            self.write_checkpoint(cut, entries, retired, &base, etag)?;
        }
        let checkpoint = self.catalog.checkpoint();
        response.checkpoint_id = checkpoint.id().context("no checkpoint")?.to_string();
        response.live_segments = checkpoint.segments().len();
        if gc {
            let swept =
                self.note_failed_sweep(self.sweep_entries(&checkpoint), &mut sweep_error)?;
            response.swept_wal_entries = swept.unwrap_or(0);
        }
        response.sweep_error = sweep_error;
        Ok(response)
    }

    // ─── The swap ─────────────────────────────────────────────────────────────

    /// Write the files of the checkpoint that has `entries` on top of `base`,
    /// let the manifest name it, and serve from it.
    fn write_checkpoint(
        &self,
        cut: wal::IndexObject,
        entries: RunEntries,
        mut retired: Vec<String>,
        base: &Checkpoint,
        etag: Option<&str>,
    ) -> Result<()> {
        let mut manifest = Manifest::new(cut);
        let is_added = |(kind, id): &&(u8, Vec<u8>)| base.find(*kind, id).is_none();
        manifest.objects =
            base.manifest().map_or(0, |old| old.objects) + entries.keys().filter(is_added).count();

        let (merged, kept) = match base.legacy_key() {
            // Its run is in no bucket yet.
            Some(_) => (base.runs().len(), 0),
            None => {
                let sizes = base.runs().iter().map(|run| run.len());
                let merged = runs_to_merge(entries.len(), sizes);
                (merged, base.runs().len() - merged)
            }
        };
        let (superseded, kept) = base.runs().split_at(base.runs().len() - kept);
        debug_assert_eq!(superseded.len(), merged);
        let mut runs = kept.to_vec();
        if !entries.is_empty() || !superseded.is_empty() {
            let new = Run::open(encode_run(&entries)?)?;
            let newest_first = std::iter::once(&new).chain(superseded.iter().map(|run| &**run));
            let run = Run::open(Run::merge(&newest_first.collect::<Vec<_>>())?)?;
            let key = run_key(run.id());
            self.bucket
                .put_immutable(&key, run.bytes())
                .with_context(|| format!("write run {key}"))?;
            runs.insert(0, Arc::new(run));
        }
        manifest.runs = runs.iter().map(|run| run.id().to_string()).collect();

        let shared_index = self
            .build_shared_index(&manifest.op_heads, base)
            .context("index the commits of the checkpoint")?;
        let old_index = base.manifest().and_then(|old| old.index.as_ref());
        if let Some(index) = &shared_index {
            // The base in the key keeps a file that a later compaction deletes
            // apart from an equal one that another checkpoint has.
            let prefix = format!("jj-index/{}", base.id().unwrap_or("first"));
            manifest.index = Some(self.store_shared_index(index, old_index, &prefix)?);
        }

        let mut unused: Vec<String> = match base.legacy_key() {
            Some(key) => vec![key.to_string()],
            None => superseded.iter().map(|run| run_key(run.id())).collect(),
        };
        let old_files = old_index.iter().flat_map(|index| &index.files);
        let is_used = |key: &String| {
            let runs = manifest.runs.iter().any(|run| run_key(run) == *key);
            let mut files = manifest.index.iter().flat_map(|index| &index.files);
            runs || files.any(|file| file.key == *key)
        };
        unused.extend(old_files.map(|file| file.key.clone()));
        unused.retain(|key| !is_used(key));
        retired.extend(unused);
        manifest.retired = retired;

        self.faults.stop_at(CrashWindow::BeforeManifestWrite)?;
        let bytes = manifest.encode()?;
        let id = blake2b_256_hex(&bytes);
        let checkpoint = Checkpoint::new(id, manifest, runs, shared_index);

        let _guard = self.acquire_lock("compact")?;
        let _installing = self.lock_checkpoint()?;
        ensure!(
            self.catalog.checkpoint_id().as_deref() == base.id(),
            CHANGED
        );
        self.write_storage_manifest(&bytes, etag)?;
        self.faults.stop_at(CrashWindow::AfterManifestWrite)?;
        self.catalog.install(checkpoint);
        Ok(())
    }

    pub(super) fn write_storage_manifest(&self, bytes: &[u8], etag: Option<&str>) -> Result<()> {
        let error = match self.bucket.compare_and_put(MANIFEST_KEY, bytes, etag) {
            Ok(_) if !self.faults.take_lost_manifest_reply() => return Ok(()),
            Ok(_) => CasError::Other(anyhow!("the reply to the manifest write was lost")),
            Err(error) => error,
        };
        // The write may have arrived all the same, and a client that sends it
        // again then gets a conflict with itself.
        let stored = self.bucket.get(MANIFEST_KEY);
        if matches!(&stored, Ok(Some(stored)) if stored == bytes) {
            return Ok(());
        }
        match error {
            CasError::Conflict => bail!(CHANGED),
            CasError::Other(error) => Err(error.context("update storage manifest")),
        }
    }

    // ─── Garbage ──────────────────────────────────────────────────────────────

    /// Garbage that stays does no harm, so a failed sweep is only noted in
    /// `error`: a bucket that refuses deletes still gets its checkpoints.
    fn note_failed_sweep(
        &self,
        swept: Result<usize>,
        error: &mut Option<String>,
    ) -> Result<Option<usize>> {
        match swept {
            Ok(swept) => Ok(Some(swept)),
            Err(failure) => {
                self.faults.refuse_if_halted()?;
                error.get_or_insert(format!("{failure:#}"));
                Ok(None)
            }
        }
    }

    /// Returns how many of these files were still there.
    fn sweep_retired(&self, keys: &[String]) -> Result<usize> {
        let mut swept = 0;
        for key in keys {
            if self.bucket.exists(key)? {
                self.bucket
                    .delete(key)
                    .with_context(|| format!("delete the superseded file {key}"))?;
                swept += 1;
                self.faults.stop_at(CrashWindow::DuringSweep)?;
            }
        }
        Ok(swept)
    }

    /// Delete the entries of the operations that `checkpoint` covers, except its
    /// heads: a host that is behind reads these, and they are small.
    ///
    /// An entry of any other operation stays. Its publish may be on its way to
    /// the index.
    fn sweep_entries(&self, checkpoint: &Checkpoint) -> Result<usize> {
        let mut entries = self.bucket.list_prefix(WAL_PREFIX)?;
        entries.retain(|key| is_superseded(key, checkpoint));
        let delete = |entries: &[String]| {
            let deleted = self.bucket.delete_all(entries);
            deleted.context("delete superseded WAL entries")
        };
        if let Some((first, others)) = entries.split_first() {
            delete(std::slice::from_ref(first))?;
            self.faults.stop_at(CrashWindow::DuringSweep)?;
            // Not one at a time: the entries come faster than a distant bucket
            // answers.
            delete(others)?;
        }
        Ok(entries.len())
    }

    /// Whether a compaction has something to do. The host asks this before it
    /// starts one. Any other answer than yes is the end of the turn.
    pub fn needs_background_compaction(&self) -> Result<bool> {
        let needs = self.has_work();
        if !matches!(needs, Ok(true)) {
            self.give_up_turn()?;
        }
        needs
    }

    /// The host cannot use the turn that this repository asked for.
    pub fn give_up_turn(&self) -> Result<()> {
        self.turn(Event::Failed)
    }

    fn has_work(&self) -> Result<bool> {
        let manifest = match self.bucket.get(MANIFEST_KEY)? {
            Some(bytes) => Some(StoredManifest::decode(&bytes)?),
            None => None,
        };
        let index = match self.bucket.get(wal::INDEX_KEY)? {
            Some(bytes) => Some(wal::IndexObject::decode(&bytes).context("decode bucket index")?),
            None => None,
        };
        let Some(manifest) = manifest else {
            // An open has put its heads into the index.
            return Ok(true);
        };
        if index.is_some_and(|index| manifest.op_heads() != index.op_heads) {
            return Ok(true);
        }
        let checkpoint = self.catalog.checkpoint();
        let entries = self.bucket.list_prefix(WAL_PREFIX)?;
        if entries.iter().any(|key| is_superseded(key, &checkpoint)) {
            return Ok(true);
        }
        self.has_unpacked_workspace()
    }
}

const CHANGED: &str = "storage manifest changed during compaction; retry";

fn is_superseded(entry_key: &str, checkpoint: &Checkpoint) -> bool {
    let Some(hex) = entry_key.strip_prefix(WAL_PREFIX) else {
        return false;
    };
    let is_head = |manifest: &Manifest| manifest.op_heads.iter().any(|head| head == hex);
    let is_covered = |id: Vec<u8>| to_hex(&id) == hex && checkpoint.covers(&id);
    !checkpoint.manifest().is_some_and(is_head) && from_hex(hex).is_ok_and(is_covered)
}
