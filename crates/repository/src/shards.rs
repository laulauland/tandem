//! Workspace shards: the durable form of a workspace commit that no operation
//! names yet.
//!
//! `workspaces/<name>.json` points to the commit of a workspace.
//! `shards/<commit>` holds one commit with its complete trees. A pointer is
//! written only when every commit below it is in the published history or has a
//! shard of its own, so the pointer can always be followed on an empty disk.
//!
//! A shard is usable if each of its records replays. One that is not is written
//! again from the disk. If that is impossible, only its workspace is lost.

use anyhow::{anyhow, Context as _, Result};
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_tandem_protocol::hex::{from_hex, to_hex};
use jj_tandem_wal::{self as wal, RecordKind};
use std::collections::{HashMap, HashSet};

use super::closure::{objects_in_trees, ObjectGraph as _, ObjectKey};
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
        enum Step {
            Visit(CommitId),
            Store(CommitId),
        }

        // One lost object can be below every published commit. Publish it once
        // instead of a shard for each of them.
        if self.has_gap_to_fill()? {
            self.fill_gaps()?;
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
                    if !self.has_usable_shard(&id)? {
                        self.write_shard(&id)?;
                    }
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

    pub(super) fn write_shard(&self, id: &CommitId) -> Result<()> {
        let commit_key: ObjectKey = (RecordKind::Commit, id.to_bytes());
        let node = self.commit(id)?.ok_or_else(|| missing(&commit_key))?;
        let delta = objects_in_trees(self, node.trees)?;
        if let Some(key) = delta.missing.first() {
            return Err(self.why_missing(key));
        }
        let mut records = Vec::new();
        for key in delta.objects.iter().chain([&commit_key]) {
            match self.read_record(key) {
                Ok(record) => records.push(record.ok_or_else(|| missing(key))?),
                // Its packed form cannot come back under its id. The segment
                // serves it.
                Err(error) if is_loss(&error) && self.is_packed(key) => {}
                Err(error) => return Err(error),
            }
        }
        for key in self.repairs_for_commit(&commit_key)? {
            if !delta.objects.contains(&key) {
                records.extend(self.read_record(&key)?);
            }
        }
        let entry = wal::WalEntry {
            op_id: id.to_bytes(),
            parents: node.parents.iter().map(|id| id.to_bytes()).collect(),
            records,
        };
        let key = Self::shard_key(&id.hex());
        self.bucket
            // A usable shard is never written again, so this can only replace a
            // damaged one.
            .put_overwrite(&key, &entry.encode()?)
            .with_context(|| format!("write workspace shard {key}"))?;
        Ok(())
    }

    // ─── Recovery ─────────────────────────────────────────────────────────────

    /// Whether an empty disk gets the commit back from its shard.
    pub(super) fn has_usable_shard(&self, id: &CommitId) -> Result<bool> {
        let Shard::Entry(entry) = self.read_shard(&id.hex())? else {
            return Ok(false);
        };
        for record in &entry.records {
            match self.check_record(record) {
                Ok(()) => {}
                Err(error) if is_loss(&error) => return Ok(false),
                Err(error) => return Err(error),
            }
        }
        Ok(true)
    }

    fn read_shard(&self, commit_hex: &str) -> Result<Shard> {
        let key = Self::shard_key(commit_hex);
        let bytes = self
            .bucket
            .get(&key)
            .with_context(|| format!("read workspace shard {key}"))?;
        let Some(bytes) = bytes else {
            return Ok(Shard::Absent);
        };
        match wal::WalEntry::decode(&bytes) {
            Ok(entry) if entry.op_id == from_hex(commit_hex)? => Ok(Shard::Entry(entry)),
            Ok(_) => {
                tracing::error!(%key, "workspace shard holds another commit");
                Ok(Shard::Damaged)
            }
            Err(error) => {
                tracing::error!(%key, %error, "workspace shard is damaged");
                Ok(Shard::Damaged)
            }
        }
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
                    let entry = match self.read_shard(&hex)? {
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
            if let Err(error) = self.write_shard(&id) {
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
                    unless_missing(result, &shard)?;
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
                Err(error) => tracing::error!(%key, %error, "workspace metadata is damaged"),
            }
        }
        Ok(pointers)
    }
}

/// A lost commit of this workspace is only worth a log line.
fn unless_missing(result: Result<()>, shard: &WorkspaceShard) -> Result<()> {
    match result {
        Ok(()) => Ok(()),
        Err(error) if is_loss(&error) => {
            tracing::error!(
                workspace = %shard.name,
                error = format!("{error:#}"),
                "cannot restore a workspace commit"
            );
            Ok(())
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

        unless_missing(Ok(()), &shard).unwrap();
        unless_missing(Err(lost), &shard).unwrap();
        let error = unless_missing(Err(anyhow!("bucket: 500")), &shard).unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "restore the commits of workspace `agent`: bucket: 500"
        );
    }
}
