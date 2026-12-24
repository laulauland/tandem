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
//! of the heads that it names later. This is also why an operation that a client
//! made on older heads can be published as it is.
//!
//! [`super::group`] runs these steps for many publishes at once.

use anyhow::{anyhow, bail, ensure, Result};
use jj_lib::op_store::OperationId;
use std::collections::BTreeMap;
use std::sync::{MutexGuard, TryLockError};

use super::lane::{Index, MAX_PLANS};
use super::restorable::RestorableHeads;
use super::{CrashWindow, HeadsMetadata, HostBusy, Repository, RepositoryLockGuard};
use jj_tandem_protocol::hex::from_hex;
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
    anyhow::Error::new(HostBusy::Closed)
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
        // An index write whose reply was lost also ends here. So the error must
        // not say whether anything was published.
        let metadata = self.follow_index().map_err(|error| {
            if let Err(error) = self.set_local(LocalHeads::Blocked) {
                tracing::error!(%error, "cannot record that this repository is blocked");
            }
            anyhow::Error::new(HostBusy::Bucket(format!(
                "this host has not applied the last index of the bucket, so it takes no writes: \
                 {error:#}"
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
        // Another host may have compacted the history below the new heads.
        self.with_newest_checkpoint(|| self.follow_index_above_checkpoint())
    }

    fn follow_index_above_checkpoint(&self) -> Result<HeadsMetadata> {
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

    /// Move the local heads to the ones that the index write just committed. The
    /// caller has held the lock from [`Self::begin_publish`] since before it.
    pub(super) fn apply_commit(&self, heads: &[String], next: &HeadsMetadata) -> Result<()> {
        self.faults.stop_at(CrashWindow::AfterIndexWrite)?;
        let _reads = self.lock_heads()?;
        self.set_op_heads_exact(heads)?;
        self.faults.stop_at(CrashWindow::AfterLocalApply)?;
        // From here on an error would make the client repeat an operation that
        // has landed, and rewrite the same change: that is how a change ID
        // becomes divergent. What fails below is left to the next publish.
        if let Err(error) = self.write_heads_metadata(next) {
            tracing::error!(
                version = next.version,
                error = %error,
                "could not record the new heads version; the bucket has it"
            );
            return Ok(());
        }
        self.set_local(LocalHeads::InStep)?;
        self.faults.stop_at(CrashWindow::AfterMetadataWrite)
    }

    /// The heads without divergence, as far as jj can merge them. Nothing is
    /// published: the caller does that, with the operations that they replace.
    pub(super) fn settle_heads(
        &self,
        heads: &[String],
        workspace_heads: &BTreeMap<String, String>,
        arriving: &[OperationId],
    ) -> Vec<String> {
        match self.reconcile_op_heads(heads, workspace_heads, arriving) {
            // Whoever made the merge, a head that settled a workspace on the
            // empty commit of an interrupted clone is repaired before it is
            // served. See `repair_merged_workspace_pointers`.
            Ok(settled) => self.repair_placeholder_merges(&settled),
            // Several op heads are a state that every jj client resolves on its
            // own. Some pairs cannot be merged at all: a workspace whose commits
            // differ, one of them the root commit, needs a merge commit that the
            // git backend refuses to write.
            Err(error) => {
                tracing::warn!(
                    heads = heads.len(),
                    error = %format!("{error:#}"),
                    "could not merge divergent operation heads; leaving them unmerged"
                );
                heads.to_vec()
            }
        }
    }

    /// What the index holds after a write that gave no clear result. If it
    /// moved, this host has followed it, and `heads` tell whose write that was.
    pub(super) fn index_after_unclear_write(&self, heads: &[String]) -> Result<Index> {
        let etag = self
            .bucket
            .get_with_etag(wal::INDEX_KEY)?
            .map(|(_, etag)| etag);
        if self.index_seen()?.etag == etag {
            self.set_local(LocalHeads::InStep)?;
            return Ok(Index::Unmoved);
        }
        self.follow_if_behind()?;
        for head in heads {
            if !self.is_operation_published(&OperationId::new(from_hex(head)?))? {
                return Ok(Index::Moved);
            }
        }
        Ok(Index::Ours)
    }

    /// Compare-and-swap the bucket index. Returns false when another writer was
    /// first. Whatever the result is, the local heads are behind until the
    /// caller has applied it.
    pub(super) fn publish_index(
        &self,
        published: &RestorableHeads,
        metadata: &HeadsMetadata,
    ) -> Result<bool> {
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
        if self.faults.take_index_cas_conflict() {
            return Ok(false);
        }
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
                // First, so that nobody reads these entries again to check them.
                self.mark_restorable(published)?;
                self.see_index(Some(etag), version, op_heads, LocalHeads::Behind)?;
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

    /// Put the local head set into the index at the version that `local`
    /// records. Returns false on a CAS conflict; what that means is the
    /// caller's to say.
    pub(super) fn republish_local_heads(&self, local: &HeadsMetadata) -> Result<bool> {
        let published = self.make_restorable(&self.read_jj_op_heads()?)?;
        if !self.publish_index(&published, local)? {
            return Ok(false);
        }
        // `set_op_heads_exact` adds and removes heads one by one, and a reader
        // must not see a set that nobody published.
        let _reads = self.lock_heads()?;
        self.set_op_heads_exact(published.heads())?;
        self.set_local(LocalHeads::InStep)?;
        Ok(true)
    }

    /// Publish what this disk has and published history lacks. Fails if other
    /// writers move the index first each time. The caller holds no repository
    /// lock.
    pub(super) fn fill_gaps(&self) -> Result<()> {
        for _ in 0..MAX_PLANS {
            let _guard = self.begin_publish("fill gaps")?;
            self.follow_new_index()?;
            // Whoever moved the index may have filled them.
            if !self.has_gap_to_fill()? {
                return Ok(());
            }
            let metadata = self.read_heads_metadata()?;
            if self.republish_local_heads(&metadata)? {
                self.notify_watchers(metadata.version);
                return Ok(());
            }
        }
        Err(HostBusy::Overtaken.into())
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
