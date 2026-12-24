//! Workspace shards: the durable form of a workspace commit that no operation
//! names yet.
//!
//! `workspaces/<name>.json` points to the commit of a workspace.
//! `shards/<commit>` holds one commit and the objects that its parents do not
//! have, so a save costs what it changes. A pointer is written only when every
//! commit below it is in the published history or has a shard of its own, so the
//! pointer can always be followed on an empty disk. That stays so: nothing
//! deletes a shard, and a compaction deletes only what the segments have.
//!
//! A shard is usable if each of its records replays and no object is absent that
//! its parents do not bring. One that is not is written again from the disk. If
//! that is impossible, only its workspace is lost. An object is in the shard of
//! one commit or in the published history, not in every shard above it.
//!
//! A server checks a shard one time and then remembers it. It does not see that
//! the bucket damages the shard of a parent later, and it writes the next saves
//! on top. The next start finds the damage, and repairs it if the disk is there.

use anyhow::{anyhow, ensure, Context as _, Result};
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_tandem_protocol::hex::{from_hex, to_hex};
use jj_tandem_storage::CasError;
use jj_tandem_wal::{self as wal, RecordKind};
use std::collections::{HashMap, HashSet};

use super::closure::{ObjectGraph as _, ObjectKey};
use super::forge_api::{SHARD_KEY_PREFIX, WORKSPACE_KEY_PREFIX};
use super::parallel::read_all;
use super::record::{is_loss, missing};
use super::{Repository, WorkspaceShard};

/// A pointer is small, so the distance to the bucket is what its read costs.
const POINTER_READERS: usize = 16;

/// What the bucket has under the key of a shard.
enum Shard {
    Absent,
    Damaged,
    /// Its frame is good. Its records are not checked.
    Entry(wal::WalEntry),
}

impl Repository {
    fn shard_key(commit_hex: &str) -> String {
        format!("{SHARD_KEY_PREFIX}{commit_hex}")
    }

    /// Give `tip` and each commit below it that the bucket cannot restore yet a
    /// shard, parents first.
    pub(super) fn store_shards(&self, tip: &CommitId) -> Result<()> {
        // One lost object can be below every published commit. Publish it once
        // instead of a shard for each of them.
        if self.has_gap_to_fill()? {
            self.fill_gaps()?;
        }
        self.store_chain(tip)
    }

    fn store_chain(&self, tip: &CommitId) -> Result<()> {
        enum Step {
            Visit(CommitId),
            Store(CommitId),
        }

        let mut stack: Vec<Step> = vec![Step::Visit(tip.clone())];
        while let Some(step) = stack.pop() {
            match step {
                Step::Visit(id) => {
                    if self.stored_shards()?.contains(&id) || self.is_commit_restorable(&id)? {
                        continue;
                    }
                    let key = (RecordKind::Commit, id.to_bytes());
                    let node = self.commit(&id)?.ok_or_else(|| missing(&key))?;
                    stack.push(Step::Store(id));
                    stack.extend(node.parents.into_iter().map(Step::Visit));
                }
                Step::Store(id) => {
                    // An existing shard says nothing about the commits below
                    // it. Hence the walk goes on to them.
                    self.store_shard(&id)?;
                    self.stored_shards()?.insert(id);
                }
            }
        }
        Ok(())
    }

    fn stored_shards(&self) -> Result<std::sync::MutexGuard<'_, HashSet<CommitId>>> {
        self.stored_shards
            .lock()
            .map_err(|e| anyhow!("stored shards lock: {e}"))
    }

    /// Give the commit a shard if it has no usable one.
    pub(super) fn store_shard(&self, id: &CommitId) -> Result<()> {
        let (shard, version) = self.read_shard(&id.hex())?;
        if self.is_usable(id, shard)? {
            return Ok(());
        }
        self.write_shard(id, version.as_deref())
    }

    /// Put a shard in the place of the unusable `version`, or of nothing. A
    /// later write of another saver or host stays: each writer brings all that
    /// the bucket did not have, so either shard is enough.
    ///
    /// The caller has made sure that the bucket can restore the parents.
    pub(super) fn write_shard(&self, id: &CommitId, version: Option<&str>) -> Result<()> {
        let node = self.commit(id)?;
        let node = node.ok_or_else(|| missing(&(RecordKind::Commit, id.to_bytes())))?;
        let mut records = Vec::new();
        for key in self.objects_for_shard(id, &node)? {
            records.extend(self.record_for_shard(&key)?);
        }
        let entry = wal::WalEntry {
            op_id: id.to_bytes(),
            parents: node.parents.iter().map(|id| id.to_bytes()).collect(),
            records,
        };
        let key = Self::shard_key(&id.hex());
        match self.bucket.compare_and_put(&key, &entry.encode()?, version) {
            Ok(_) => Ok(()),
            Err(CasError::Conflict) => {
                ensure!(
                    self.has_usable_shard(id)?,
                    "workspace shard {key} changed while it was written"
                );
                Ok(())
            }
            Err(CasError::Other(error)) => {
                Err(error.context(format!("write workspace shard {key}")))
            }
        }
    }

    /// `None` if only a segment can serve the object, because its packed form
    /// does not come back under its id.
    fn record_for_shard(&self, key: &ObjectKey) -> Result<Option<wal::WalRecord>> {
        match self.read_record(key) {
            Ok(record) => record.ok_or_else(|| missing(key)).map(Some),
            Err(error) if is_loss(&error) && self.is_packed(key) => Ok(None),
            Err(error) => Err(error),
        }
    }

    // ─── Recovery ─────────────────────────────────────────────────────────────

    /// Whether an empty disk gets the commit back from its shard and its parents.
    pub(super) fn has_usable_shard(&self, id: &CommitId) -> Result<bool> {
        self.is_usable(id, self.read_shard(&id.hex())?.0)
    }

    fn is_usable(&self, id: &CommitId, shard: Shard) -> Result<bool> {
        let Shard::Entry(entry) = shard else {
            return Ok(false);
        };
        let mut absent: HashSet<ObjectKey> = match self.commit(id)? {
            Some(node) => self.objects_for_shard(id, &node)?.into_iter().collect(),
            None => return Ok(false),
        };
        for record in entry.records {
            match self.check_record(&record) {
                Ok(()) => absent.remove(&(record.kind, record.id)),
                Err(error) if is_loss(&error) => return Ok(false),
                Err(error) => return Err(error),
            };
        }
        for key in &absent {
            if self.record_for_shard(key)?.is_some() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The shard, and the version of its object.
    fn read_shard(&self, commit_hex: &str) -> Result<(Shard, Option<String>)> {
        let key = Self::shard_key(commit_hex);
        let object = self
            .bucket
            .get_with_etag(&key)
            .with_context(|| format!("read workspace shard {key}"))?;
        let Some((bytes, version)) = object else {
            return Ok((Shard::Absent, None));
        };
        let shard = match wal::WalEntry::decode(&bytes) {
            Ok(entry) if entry.op_id == from_hex(commit_hex)? => Shard::Entry(entry),
            Ok(_) => {
                tracing::error!(%key, "workspace shard holds another commit");
                self.host.metrics.object_lost();
                Shard::Damaged
            }
            Err(error) => {
                tracing::error!(%key, %error, "workspace shard is damaged");
                self.host.metrics.object_lost();
                Shard::Damaged
            }
        };
        Ok((shard, Some(version)))
    }

    /// Bring the commits at and below `head_hex` to the local store. Fails
    /// with an error for which [`is_loss`] is true if one of them is lost. A bad
    /// shard of a commit that is still here is written again.
    ///
    /// Nothing happens for the commits in `recovered`, and this adds its own when
    /// it succeeds: workspaces share most of what is below them.
    pub(super) fn recover_workspace_commit_chain(
        &self,
        head_hex: &str,
        recovered: &mut HashSet<String>,
    ) -> Result<()> {
        enum Step {
            Visit(String),
            Apply(String),
        }
        let mut seen: HashSet<String> = HashSet::new();
        let mut entries: HashMap<String, (wal::WalEntry, Vec<ObjectKey>)> = HashMap::new();
        let mut unusable = Vec::new();
        let mut stack = vec![Step::Visit(head_hex.to_string())];
        while let Some(step) = stack.pop() {
            match step {
                Step::Visit(hex) => {
                    if recovered.contains(&hex) || !seen.insert(hex.clone()) {
                        continue;
                    }
                    let id = CommitId::new(
                        from_hex(&hex)
                            .with_context(|| format!("decode shard commit id `{hex}`"))?,
                    );
                    let key = (RecordKind::Commit, id.to_bytes());
                    if self.is_complete(&key) {
                        continue;
                    }
                    let entry = match self.read_shard(&hex)?.0 {
                        Shard::Entry(entry) => entry,
                        _ if self.commit(&id)?.is_none() => return Err(self.why_missing(&key)),
                        Shard::Absent => continue,
                        Shard::Damaged => {
                            unusable.push(id);
                            continue;
                        }
                    };
                    let (entry, refused) = self
                        .replay_and_drop_contents(entry)
                        .with_context(|| format!("replay the contents of shard {hex}"))?;
                    let parents: Vec<String> =
                        entry.parents.iter().map(|parent| to_hex(parent)).collect();
                    entries.insert(hex.clone(), (entry, refused));
                    stack.push(Step::Apply(hex));
                    for parent in parents {
                        stack.push(Step::Visit(parent));
                    }
                }
                Step::Apply(hex) => {
                    let (entry, mut refused) = entries.remove(&hex).ok_or_else(|| {
                        anyhow!("internal error: missing cached workspace shard {hex}")
                    })?;
                    refused.extend(
                        self.replay_commits(&entry.records)
                            .with_context(|| format!("replay workspace shard {hex}"))?,
                    );
                    self.find_elsewhere(&refused)?;
                    let id = CommitId::new(from_hex(&hex)?);
                    if self.commit(&id)?.is_none() {
                        return Err(missing(&(RecordKind::Commit, id.to_bytes())));
                    }
                    if !refused.is_empty() {
                        unusable.push(id);
                    }
                }
            }
        }
        for id in unusable {
            // The shard alone is not enough if a parent has none.
            self.stored_shards()?.remove(&id);
            if let Err(error) = self.store_chain(&id) {
                tracing::error!(
                    commit = %id.hex(),
                    error = format!("{error:#}"),
                    "cannot repair a workspace shard; only this disk has the commit"
                );
            }
        }
        recovered.extend(seen);
        Ok(())
    }

    /// Load the workspace pointers and what they name.
    ///
    /// A workspace whose commits are lost stays listed and its use fails, but the
    /// repository opens. An error of the bucket itself still stops the opening.
    pub(super) fn recover_workspace_shards(&self) -> Result<()> {
        let mut recovered = HashSet::new();
        for shard in self.stored_pointers()? {
            for commit in [&shard.commit_id, &shard.base_commit_id] {
                if !commit.is_empty() {
                    let result = self.recover_workspace_commit_chain(commit, &mut recovered);
                    if !is_there(result, &shard)? {
                        self.host.metrics.object_lost();
                    }
                }
            }
            self.workspace_shards
                .lock()
                .map_err(|e| anyhow!("workspace shards lock: {e}"))?
                .insert(shard.name.clone(), shard);
        }
        Ok(())
    }

    /// The commits that the workspaces of this host point to.
    ///
    /// Another host may have saved others since this one opened. Their shards
    /// keep them: a compaction packs a workspace only to open faster.
    pub(super) fn workspace_commits(&self) -> Result<Vec<CommitId>> {
        let mut commits = Vec::new();
        for shard in self.all_workspace_shards()?.values() {
            for commit in [&shard.commit_id, &shard.base_commit_id] {
                if !commit.is_empty() {
                    commits.push(CommitId::new(from_hex(commit)?));
                }
            }
        }
        Ok(commits)
    }

    /// Whether a workspace commit that can be restored is in no segment. A
    /// compaction does not help the others.
    pub(super) fn has_unpacked_workspace(&self) -> Result<bool> {
        for shard in self.all_workspace_shards()?.values() {
            if !shard.commit_id.is_empty() {
                let id = CommitId::new(from_hex(&shard.commit_id)?);
                if !self.is_packed(&(RecordKind::Commit, id.to_bytes()))
                    && self.commit(&id)?.is_some()
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// The readable workspace pointers in the bucket.
    fn stored_pointers(&self) -> Result<Vec<WorkspaceShard>> {
        let mut keys = self
            .bucket
            .list_prefix(WORKSPACE_KEY_PREFIX)
            .context("list workspace shards in bucket")?;
        keys.retain(|key| key.ends_with(".json"));
        let stored = read_all(&keys, POINTER_READERS, |key| {
            self.bucket
                .get(key)
                .with_context(|| format!("read workspace shard metadata {key}"))?
                .ok_or_else(|| anyhow!("workspace shard metadata {key} disappeared"))
        })?;
        let mut pointers = Vec::new();
        for (key, bytes) in keys.iter().zip(stored) {
            let shard = serde_json::from_slice(&bytes)
                .map_err(anyhow::Error::from)
                .and_then(|shard: WorkspaceShard| {
                    from_hex(&shard.commit_id)?;
                    from_hex(&shard.base_commit_id)?;
                    Ok(shard)
                });
            match shard {
                Ok(shard) => pointers.push(shard),
                Err(error) => {
                    tracing::error!(%key, %error, "workspace metadata is damaged");
                    self.host.metrics.object_lost();
                }
            }
        }
        Ok(pointers)
    }
}

/// Whether the commit is there. A lost one of this workspace stops nothing.
fn is_there(result: Result<()>, shard: &WorkspaceShard) -> Result<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(error) if is_loss(&error) => {
            tracing::error!(
                workspace = %shard.name,
                error = format!("{error:#}"),
                "cannot restore a workspace commit"
            );
            Ok(false)
        }
        Err(error) => {
            Err(error.context(format!("restore the commits of workspace `{}`", shard.name)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An opening that took a bucket failure for a lost commit would hide the
    /// work of a healthy workspace.
    #[test]
    fn only_a_lost_object_excuses_a_workspace() {
        let shard = WorkspaceShard {
            name: "agent".into(),
            shard_version: 1,
            commit_id: String::new(),
            change_id: String::new(),
            base_commit_id: String::new(),
            description: String::new(),
            sparse_paths: Vec::new(),
            has_conflict: false,
            updated_at: 0,
        };
        let lost = missing(&(RecordKind::File, vec![1]));

        assert!(is_there(Ok(()), &shard).unwrap());
        assert!(!is_there(Err(lost), &shard).unwrap());
        let error = is_there(Err(anyhow!("bucket: 500")), &shard).unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "restore the commits of workspace `agent`: bucket: 500"
        );
    }
}
