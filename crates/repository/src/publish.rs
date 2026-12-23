//! The one way to move the operation heads: commit them to the bucket, then
//! let this host follow.
//!
//! The bucket decides. Between its commit and the last local write the local
//! heads are behind, and a publish that started from them would replace the
//! committed heads with a set that does not hold them. So each publish starts
//! at [`Repository::begin_publish`], which first catches up with the bucket and
//! gives no lock when it cannot. A step that fails half way needs no repair of
//! its own: it leaves [`LocalHeads::Behind`], and the next publish follows.
//!
//! A new operation takes the place of its parents and of nothing else. So the
//! index only goes forward: each operation that it named once stays an ancestor
//! of the heads that it names later.

use anyhow::{anyhow, bail, ensure, Context as _, Result};
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::OperationId;
use std::collections::{BTreeMap, HashSet};
use std::sync::{MutexGuard, TryLockError};
use std::time::Instant;

use super::restorable::RestorableHeads;
use super::{
    head_ids_for_wire, CrashWindow, HeadsMetadata, HostBusy, Repository, RepositoryLockGuard,
    UpdateResult,
};
use jj_tandem_storage::CasError;
use jj_tandem_wal as wal;

/// Whether the local heads and their version hold all that the bucket index
/// names.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum LocalHeads {
    InStep,
    /// An index write started, and this host has not applied its result. The
    /// write may have failed without a reply, so only the bucket can say what
    /// the heads are.
    #[default]
    Behind,
    /// The last attempt to apply it failed.
    Blocked,
}

/// Why this host takes no writes for a repository.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lag {
    /// The bucket is ahead. The next publish applies its index first.
    Behind,
    /// The bucket is ahead, and this host could not apply its index.
    Blocked,
    /// A publish panicked. Only a restart helps.
    Poisoned,
}

/// The bucket index as this server last saw it.
#[derive(Default)]
pub(super) struct IndexSeen {
    etag: Option<String>,
    /// The highest version that the bucket confirmed.
    version: u64,
    /// These stay published while the local heads are behind, because every
    /// writer replaces a head only by a child of it.
    op_heads: Vec<String>,
    local: LocalHeads,
}

/// A panic can leave local state that no later step expects.
pub(super) fn poisoned() -> anyhow::Error {
    anyhow::Error::new(HostBusy(
        "nothing was published: an earlier publish panicked; restart this server".to_string(),
    ))
}

/// Reports how long each phase of a publish took.
pub(super) struct PhaseClock(Instant);

impl PhaseClock {
    pub(super) fn start() -> Self {
        Self(Instant::now())
    }

    pub(super) fn finish(&mut self, phase: &'static str) {
        let now = Instant::now();
        tracing::debug!(
            profile_phase = phase,
            duration_us = now.duration_since(self.0).as_micros() as u64,
            "host publish phase"
        );
        self.0 = now;
    }
}

impl Repository {
    // ─── Before a publish ─────────────────────────────────────────────────────

    /// The repository lock for work that moves the operation heads, given only
    /// when the local heads are in step with the bucket.
    pub(super) fn begin_publish(&self, operation: &'static str) -> Result<RepositoryLockGuard<'_>> {
        self.faults.refuse_if_halted()?;
        let guard = self.acquire_lock(operation)?;
        self.follow_if_behind()?;
        Ok(guard)
    }

    /// What keeps this repository from taking writes, if anything does. This
    /// waits for no lock that is held during I/O.
    pub fn lag(&self) -> Option<Lag> {
        if self.lock.is_poisoned() {
            return Some(Lag::Poisoned);
        }
        match self.index_seen().map(|seen| seen.local) {
            Ok(LocalHeads::InStep) => None,
            Ok(LocalHeads::Behind) => Some(Lag::Behind),
            Ok(LocalHeads::Blocked) => Some(Lag::Blocked),
            Err(_) => Some(Lag::Poisoned),
        }
    }

    /// Bring the local heads in step with the bucket, so that a host recovers
    /// without a publish. A repository that is in use is not waited for: its
    /// lag stays visible, and whoever holds it may be the one that repairs it.
    pub fn catch_up(&self) -> Result<()> {
        match self.lock.try_lock() {
            Ok(_guard) => self.follow_if_behind(),
            Err(TryLockError::Poisoned(_)) => Err(poisoned()),
            Err(TryLockError::WouldBlock) => {
                // During each publish the local heads are behind for a moment.
                // Only an attempt that failed is worth a report.
                ensure!(
                    self.lag() != Some(Lag::Blocked),
                    "the bucket index is still not applied, and the repository is in use"
                );
                Ok(())
            }
        }
    }

    fn follow_if_behind(&self) -> Result<()> {
        if self.index_seen()?.local == LocalHeads::InStep {
            return Ok(());
        }
        let metadata = self.follow_index().map_err(|error| {
            if let Err(error) = self.set_local(LocalHeads::Blocked) {
                tracing::error!(%error, "cannot record that this repository is blocked");
            }
            anyhow::Error::new(HostBusy(format!(
                "nothing was published: this host has not applied the last index of the bucket, \
                 so it takes no writes: {error:#}"
            )))
        })?;
        tracing::info!(version = metadata.version, "applied the bucket index again");
        self.notify_watchers(metadata.version);
        Ok(())
    }

    /// The index that the bucket has now, applied here first if another host
    /// wrote it. The caller has the lock from [`Self::begin_publish`].
    pub(super) fn follow_new_index(&self) -> Result<wal::IndexObject> {
        let stored = self.bucket.get_with_etag(wal::INDEX_KEY)?;
        let etag = stored.map(|(_, etag)| etag);
        if self.index_seen()?.etag != etag {
            self.set_local(LocalHeads::Behind)?;
            self.follow_if_behind()?;
        }
        let local = self.read_heads_metadata()?;
        Ok(wal::IndexObject {
            version: local.version,
            op_heads: match etag {
                Some(_) => self.indexed_heads()?,
                None => self.read_jj_op_heads()?,
            },
            workspace_heads: local.workspace_heads,
        })
    }

    /// Apply the index that the bucket has now. Local heads that it does not
    /// name stay, because they may be the work of another writer.
    fn follow_index(&self) -> Result<HeadsMetadata> {
        // Another host may have compacted the history below the new heads. The
        // manifest is read before the index, so a checkpoint that comes between
        // the two can only be newer than the index needs.
        self.load_new_checkpoint()?;
        let local = self.read_heads_metadata()?;
        let (had_index, version) = {
            let seen = self.index_seen()?;
            (seen.etag.is_some(), seen.version.max(local.version))
        };
        let Some((bytes, etag)) = self.bucket.get_with_etag(wal::INDEX_KEY)? else {
            ensure!(!had_index, "the bucket has lost its index");
            self.see_index(None, 0, &[], LocalHeads::InStep)?;
            return Ok(local);
        };
        let index = wal::IndexObject::decode(&bytes)?;
        ensure!(
            index.version >= version,
            "the bucket index went back from version {version} to {}",
            index.version
        );
        self.adopt_index(&index)?;
        self.see_index(
            Some(etag),
            index.version,
            &index.op_heads,
            LocalHeads::InStep,
        )?;
        self.read_heads_metadata()
    }

    // ─── The commit ───────────────────────────────────────────────────────────

    /// Put `new` in the place of the heads `replaced`: in the bucket first,
    /// then here. The caller has the lock from [`Self::begin_publish`] and
    /// `metadata` from after it.
    ///
    /// The answer is not `ok` when another writer moved the index. An error
    /// after the bucket has committed says so; the next publish starts from the
    /// committed heads in either case.
    pub(super) fn commit_operation(
        &self,
        metadata: HeadsMetadata,
        replaced: &[OperationId],
        new: &OperationId,
        workspace_heads: BTreeMap<String, String>,
    ) -> Result<UpdateResult> {
        let mut clock = PhaseClock::start();
        let next = HeadsMetadata {
            version: metadata
                .version
                .checked_add(1)
                .context("heads version exhausted")?,
            workspace_heads,
        };
        let prospective = self.prospective_op_heads(replaced, new)?;
        self.faults.stop_at(CrashWindow::BeforeWalWrite)?;
        let published = self
            .make_restorable(&prospective)
            .context("write WAL entries before acknowledging head update")?;
        clock.finish("wal");
        self.faults.stop_at(CrashWindow::AfterWalWrite)?;
        if self.faults.take_index_cas_conflict() || !self.publish_index(&published, &next)? {
            return self.index_conflict_result();
        }
        clock.finish("index_commit");

        self.apply_locally(replaced, new, &published)
            .with_context(|| {
                format!(
                    "the bucket has committed operation {}, but this host could not apply it",
                    new.hex()
                )
            })?;

        // From here on an error would make the client repeat an operation that
        // has landed, and rewrite the same change: that is how a change ID
        // becomes divergent. What fails below is left to the next publish.
        let heads = match self.write_heads_metadata(&next) {
            Ok(()) => {
                self.set_local(LocalHeads::InStep)?;
                clock.finish("local_apply");
                self.faults.stop_at(CrashWindow::AfterMetadataWrite)?;
                self.settle_heads(new, &published, &next)
            }
            Err(error) => {
                tracing::error!(
                    version = next.version,
                    error = %error,
                    "could not record the new heads version; the bucket has it"
                );
                published.heads().to_vec()
            }
        };
        tracing::debug!(
            previous_version = metadata.version,
            new_version = next.version,
            heads = heads.len(),
            workspace_heads = next.workspace_heads.len(),
            "updated heads state"
        );
        self.notify_watchers(next.version);
        clock.finish("post_apply_ack_prepare");
        Ok(UpdateResult {
            ok: true,
            heads: head_ids_for_wire(&heads),
            version: next.version,
            workspace_heads: next.workspace_heads,
        })
    }

    /// The op-head set the pending update produces, computed before the local
    /// apply so the bucket can commit ahead of the repo.
    fn prospective_op_heads(
        &self,
        replaced: &[OperationId],
        new: &OperationId,
    ) -> Result<Vec<String>> {
        let retired: HashSet<String> = replaced.iter().map(|id| id.hex()).collect();
        let mut heads = self.read_jj_op_heads()?;
        heads.retain(|head| !retired.contains(head));
        heads.push(new.hex());
        heads.sort();
        heads.dedup();
        Ok(heads)
    }

    fn apply_locally(
        &self,
        replaced: &[OperationId],
        new: &OperationId,
        published: &RestorableHeads,
    ) -> Result<()> {
        self.faults.stop_at(CrashWindow::AfterIndexWrite)?;
        pollster::block_on(self.op_heads_store.update_op_heads(replaced, new))
            .map_err(|e| anyhow!("update op heads via jj-lib: {e}"))?;
        self.apply_continuations(published)?;
        self.faults.stop_at(CrashWindow::AfterLocalApply)
    }

    /// Merge what the publish left divergent, make that durable too, and return
    /// the heads that may be acknowledged: only heads that the bucket holds.
    ///
    /// The merge can be made again from its parents, so when it cannot be
    /// published the heads go back to the committed set.
    fn settle_heads(
        &self,
        new: &OperationId,
        committed: &RestorableHeads,
        metadata: &HeadsMetadata,
    ) -> Vec<String> {
        let derived = self
            .reconcile_jj_op_heads(&metadata.workspace_heads, Some(new))
            // Whoever made the merge, a head that settled a workspace on the
            // empty commit of an interrupted clone is repaired before it is
            // served. See `repair_merged_workspace_pointers`.
            .map(|heads| self.repair_placeholder_merges(&heads))
            .and_then(|heads| {
                if heads == committed.heads() {
                    return Ok(heads);
                }
                self.publish_derived_heads(&heads, metadata)
            });
        derived.unwrap_or_else(|error| {
            tracing::warn!(
                version = metadata.version,
                error = %format!("{error:#}"),
                "could not publish the merged op heads; acknowledging the committed set"
            );
            let committed = committed.heads().to_vec();
            if let Err(error) = self
                .set_op_heads_exact(&committed)
                .or_else(|_| self.set_local(LocalHeads::Behind))
            {
                tracing::error!(error = %error, "cannot record that the local heads are behind");
            }
            committed
        })
    }

    /// Publish a head set that the server derived on its own, at the version of
    /// the publish that it follows.
    pub(super) fn publish_derived_heads(
        &self,
        heads: &[String],
        metadata: &HeadsMetadata,
    ) -> Result<Vec<String>> {
        if let Some(error) = self.faults.derived_head_wal_fault() {
            return Err(error);
        }
        let published = self.make_restorable(heads)?;
        ensure!(
            self.publish_index(&published, metadata)?,
            "another writer moved the bucket index"
        );
        self.apply_continuations(&published)?;
        self.set_local(LocalHeads::InStep)?;
        Ok(published.heads().to_vec())
    }

    /// Compare-and-swap the bucket index. Returns false when another writer was
    /// first. Whatever the result is, the local heads are behind until the
    /// caller has applied it.
    fn publish_index(&self, published: &RestorableHeads, metadata: &HeadsMetadata) -> Result<bool> {
        let version = metadata.version;
        let op_heads = published.heads();
        let encoded = wal::IndexObject {
            version,
            op_heads: op_heads.to_vec(),
            workspace_heads: metadata.workspace_heads.clone(),
        }
        .encode()?;
        let expected = {
            let mut seen = self.index_seen()?;
            ensure!(
                seen.local == LocalHeads::InStep,
                "a publish started from heads that are behind the bucket"
            );
            seen.local = LocalHeads::Behind;
            seen.etag.clone()
        };
        if self.faults.take_index_write_failure() {
            bail!("injected bucket failure while writing the index object");
        }
        let written = if self.bucket_conditional_put {
            self.bucket
                .compare_and_put(wal::INDEX_KEY, &encoded, expected.as_deref())
        } else {
            // No conditional put: this server's mutex is the only arbiter.
            self.bucket
                .put_overwrite(wal::INDEX_KEY, &encoded)
                .map_err(CasError::Other)
        };
        if self.faults.take_lost_index_reply() {
            bail!("injected loss of the reply to an index write");
        }
        match written {
            Ok(etag) => {
                self.see_index(Some(etag), version, op_heads, LocalHeads::Behind)?;
                self.mark_restorable(published)?;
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

    /// The index moved under us. Follow it, and report the same retryable
    /// version mismatch that a local version conflict reports, so the client's
    /// retry loop handles it unchanged.
    fn index_conflict_result(&self) -> Result<UpdateResult> {
        let metadata = self
            .follow_index()
            .context("replay the bucket's op heads after an index CAS conflict")?;
        let version = metadata.version;
        tracing::debug!(version, "index CAS conflict; asking the client to retry");
        self.notify_watchers(version);
        Ok(UpdateResult {
            ok: false,
            heads: head_ids_for_wire(&self.read_jj_op_heads()?),
            version,
            workspace_heads: metadata.workspace_heads,
        })
    }

    /// Put the local head set into the index at the version that `local`
    /// records. Returns false on a CAS conflict; what that means is the
    /// caller's to say.
    pub(super) fn republish_local_heads(&self, local: &HeadsMetadata) -> Result<bool> {
        let published = self.make_restorable(&self.read_jj_op_heads()?)?;
        if !self.publish_index(&published, local)? {
            return Ok(false);
        }
        self.apply_continuations(&published)?;
        self.set_local(LocalHeads::InStep)?;
        Ok(true)
    }

    /// Publish what this disk has and published history lacks, unless another
    /// writer moves the index first. The caller holds no repository lock.
    pub(super) fn fill_gaps(&self) -> Result<()> {
        let _guard = self.begin_publish("fill gaps")?;
        self.follow_new_index()?;
        let metadata = self.read_heads_metadata()?;
        if self.republish_local_heads(&metadata)? {
            self.notify_watchers(metadata.version);
        }
        Ok(())
    }

    // ─── What is known of the index ───────────────────────────────────────────

    fn index_seen(&self) -> Result<MutexGuard<'_, IndexSeen>> {
        self.index_seen
            .lock()
            .map_err(|e| anyhow!("index state lock: {e}"))
    }

    fn see_index(
        &self,
        etag: Option<String>,
        version: u64,
        op_heads: &[String],
        local: LocalHeads,
    ) -> Result<()> {
        *self.index_seen()? = IndexSeen {
            etag,
            version,
            op_heads: op_heads.to_vec(),
            local,
        };
        Ok(())
    }

    pub(super) fn set_local(&self, local: LocalHeads) -> Result<()> {
        self.index_seen()?.local = local;
        Ok(())
    }

    /// The op heads that the bucket index named when this server last saw it.
    pub(super) fn indexed_heads(&self) -> Result<Vec<String>> {
        Ok(self.index_seen()?.op_heads.clone())
    }

    /// Read the index from the bucket. The local heads count as behind until
    /// the caller has compared them with it.
    pub(super) fn reload_index(&self) -> Result<Option<wal::IndexObject>> {
        let Some((bytes, etag)) = self.bucket.get_with_etag(wal::INDEX_KEY)? else {
            self.see_index(None, 0, &[], LocalHeads::Behind)?;
            return Ok(None);
        };
        let index = wal::IndexObject::decode(&bytes)?;
        self.see_index(
            Some(etag),
            index.version,
            &index.op_heads,
            LocalHeads::Behind,
        )?;
        Ok(Some(index))
    }
}
