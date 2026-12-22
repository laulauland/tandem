//! Server-executed forge intents and queries.
//!
//! This module is the server-side implementation of forge control-plane
//! operations: sharded per-workspace commits, server-evaluated tree/history
//! queries, bookmark updates, and landing onto shared bookmarks. Sharded
//! workspace mutations use a per-workspace lock and never touch the global
//! operation index or `heads.json`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine as _;
use futures::StreamExt as _;
use jj_lib::backend::{
    ChangeId, CommitId, CopyId, FileId, Signature, SymlinkId, TreeId, TreeValue,
};
use jj_lib::commit::Commit;
use jj_lib::matchers::{EverythingMatcher, Matcher, PrefixMatcher};
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;
use jj_lib::merged_tree_builder::MergedTreeBuilder;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::{RefName, WorkspaceName, WorkspaceNameBuf};
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use jj_lib::repo_path::{RepoPath, RepoPathBuf};
use jj_lib::transaction::Transaction;
use jj_tandem_protocol::forge::{
    validate_workspace_name, CommitSummary, DescribeRequest, DiffFileEntry, DiffFileStatus,
    DiffResponse, FileChange, FileChangeAction, ForgeEvent, LandRequest, LandResponse,
    ListBookmarksResponse, ListWorkspacesResponse, LogResponse, NewCommitRequest,
    PrefetchTreeRequest, RebaseRequest, SearchMatch, SearchResponse, SnapshotRequest,
    SnapshotResponse, SquashRequest, TreeEntry, TreeEntryKind, TreeListResponse, WorkspaceSummary,
};
use jj_tandem_protocol::wire::{self, FetchObjectItem, FetchObjectKey};
use jj_tandem_wal as wal;
use serde::{Deserialize, Serialize};

use super::{
    from_hex, to_hex, HeadsMetadata, InvalidRequest, LandConflict, NotFound, PublishAuthority,
    Repository, ScopeDenied, ShardConflict,
};

const WORKSPACE_KEY_PREFIX: &str = "workspaces/";
const SHARD_KEY_PREFIX: &str = "shards/";
const PATCH_MAX_BYTES: usize = 256 * 1024;
const SEARCH_MAX_FILE_BYTES: usize = 2 * 1024 * 1024;
const LOG_MAX_LIMIT: usize = 500;
const SEARCH_MAX_LIMIT: usize = 500;

/// Durable per-workspace shard metadata, stored as `workspaces/<name>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceShard {
    pub name: String,
    pub shard_version: u64,
    pub commit_id: String,
    pub change_id: String,
    pub base_commit_id: String,
    pub description: String,
    pub sparse_paths: Vec<String>,
    pub has_conflict: bool,
    pub updated_at: u64,
}

impl Repository {
    // ─── Helpers ──────────────────────────────────────────────────────────────

    fn invalid_request(message: impl Into<String>) -> anyhow::Error {
        anyhow::Error::new(InvalidRequest(message.into()))
    }

    fn now_unix_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0)
    }

    fn workspace_key(workspace: &str) -> String {
        format!("{WORKSPACE_KEY_PREFIX}{workspace}.json")
    }

    fn shard_key(commit_hex: &str) -> String {
        format!("{SHARD_KEY_PREFIX}{commit_hex}")
    }

    fn load_head_repo(&self) -> Result<Arc<ReadonlyRepo>> {
        pollster::block_on(self.repo_loader.load_at_head(None))
            .map_err(|e| anyhow!("load repository at head: {e}"))
    }

    fn root_commit(&self) -> Commit {
        let backend = self.store.backend();
        let data = jj_lib::backend::make_root_commit(
            backend.root_change_id().clone(),
            backend.empty_tree_id().clone(),
        );
        Commit::new(
            self.store.clone(),
            backend.root_commit_id().clone(),
            Arc::new(data),
        )
    }

    fn commit_by_hex(&self, hex: &str) -> Result<Commit> {
        let id = CommitId::new(from_hex(hex).with_context(|| format!("decode commit id `{hex}`"))?);
        self.store
            .get_commit(&id)
            .map_err(|e| anyhow!("read commit {}: {e}", id.hex()))
    }

    fn workspace_lock_arc(&self, workspace: &str) -> Result<Arc<Mutex<()>>> {
        let mut locks = self
            .workspace_locks
            .lock()
            .map_err(|e| anyhow!("workspace locks lock: {e}"))?;
        Ok(locks
            .entry(workspace.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone())
    }

    fn current_workspace_shard(&self, workspace: &str) -> Result<Option<WorkspaceShard>> {
        Ok(self
            .workspace_shards
            .lock()
            .map_err(|e| anyhow!("workspace shards lock: {e}"))?
            .get(workspace)
            .cloned())
    }

    fn all_workspace_shards(&self) -> Result<BTreeMap<String, WorkspaceShard>> {
        Ok(self
            .workspace_shards
            .lock()
            .map_err(|e| anyhow!("workspace shards lock: {e}"))?
            .clone())
    }

    fn ensure_workspace_authority(authority: &PublishAuthority, workspace: &str) -> Result<()> {
        match authority {
            PublishAuthority::Admin => Ok(()),
            PublishAuthority::Workspace(own) if own == workspace => Ok(()),
            PublishAuthority::Workspace(own) => Err(anyhow::Error::new(ScopeDenied(format!(
                "workspace token {own} may not mutate workspace {workspace}"
            )))),
        }
    }

    fn ensure_bookmark_authority(authority: &PublishAuthority, name: &str) -> Result<()> {
        match authority {
            PublishAuthority::Admin => Ok(()),
            PublishAuthority::Workspace(own) if name.starts_with(&format!("{own}/")) => Ok(()),
            PublishAuthority::Workspace(own) => Err(anyhow::Error::new(ScopeDenied(format!(
                "workspace token {own} may not change bookmark {name}"
            )))),
        }
    }

    fn validate_workspace(workspace: &str) -> Result<()> {
        validate_workspace_name(workspace).map_err(Self::invalid_request)
    }

    fn validate_sparse_paths(paths: &[String]) -> Result<()> {
        for path in paths {
            RepoPathBuf::from_relative_path(Path::new(path))
                .map_err(|e| Self::invalid_request(format!("invalid sparse path `{path}`: {e}")))?;
        }
        Ok(())
    }

    fn parse_sparse_paths(paths: &[String]) -> Result<Vec<RepoPathBuf>> {
        let mut parsed = Vec::with_capacity(paths.len());
        for path in paths {
            let repo_path = RepoPathBuf::from_relative_path(Path::new(path))
                .map_err(|e| Self::invalid_request(format!("invalid sparse path `{path}`: {e}")))?;
            parsed.push(repo_path);
        }
        Ok(parsed)
    }

    fn parse_workspace_selector(rev: &str) -> Option<&str> {
        if let Some(name) = rev.strip_prefix("workspace:") {
            if !name.is_empty() {
                return Some(name);
            }
        } else if let Some(name) = rev.strip_prefix('@') {
            if !name.is_empty() {
                return Some(name);
            }
        }
        None
    }

    fn check_expected_shard_version(
        &self,
        workspace: &str,
        expected: Option<u64>,
    ) -> Result<Option<WorkspaceShard>> {
        let current = self.current_workspace_shard(workspace)?;
        let actual = current.as_ref().map_or(0, |shard| shard.shard_version);
        if let Some(expected) = expected {
            if expected != actual {
                return Err(anyhow::Error::new(ShardConflict {
                    workspace: workspace.to_string(),
                    expected,
                    actual,
                }));
            }
        }
        Ok(current)
    }

    fn initial_base_commit(&self) -> Result<Commit> {
        match self.resolve_rev_to_commit("@") {
            Ok(commit) => Ok(commit),
            Err(err) if err.downcast_ref::<NotFound>().is_some() => Ok(self.root_commit()),
            Err(err) => Err(err),
        }
    }

    fn new_change_id(&self) -> ChangeId {
        self.repo_loader
            .settings()
            .get_rng()
            .new_change_id(self.store.change_id_length())
    }

    fn default_signature(&self) -> Signature {
        self.repo_loader.settings().signature()
    }

    fn write_backend_commit(
        &self,
        parents: Vec<CommitId>,
        tree: MergedTree,
        change_id: ChangeId,
        description: String,
        author: Signature,
        committer: Signature,
    ) -> Result<Commit> {
        let parents = if parents.is_empty() {
            vec![self.store.root_commit_id().clone()]
        } else {
            parents
        };
        let (root_tree, labels) = tree.into_tree_ids_and_labels();
        let backend_commit = jj_lib::backend::Commit {
            parents,
            predecessors: Vec::new(),
            root_tree,
            conflict_labels: labels.into_merge(),
            change_id,
            description,
            author,
            committer,
            secure_sig: None,
        };
        let (id, _stored) =
            pollster::block_on(self.store.backend().write_commit(backend_commit, None))
                .map_err(|e| anyhow!("write commit: {e}"))?;
        self.store
            .get_commit(&id)
            .map_err(|e| anyhow!("read written commit {}: {e}", id.hex()))
    }

    fn merge_trees_three_way(
        &self,
        destination: MergedTree,
        base: MergedTree,
        source: MergedTree,
    ) -> Result<MergedTree> {
        let merge = Merge::from_vec(vec![
            (destination, "land destination".to_string()),
            (base, "source parents".to_string()),
            (source, "source".to_string()),
        ]);
        pollster::block_on(MergedTree::merge(merge)).map_err(|e| anyhow!("merge trees: {e}"))
    }

    fn empty_tree(&self) -> MergedTree {
        MergedTree::resolved(
            self.store.clone(),
            self.store.backend().empty_tree_id().clone(),
        )
    }

    fn build_tree_with_changes(
        &self,
        base_tree: MergedTree,
        changes: &[FileChange],
    ) -> Result<MergedTree> {
        let mut builder = MergedTreeBuilder::new(base_tree);
        for change in changes {
            let path = RepoPathBuf::from_relative_path(Path::new(&change.path)).map_err(|e| {
                Self::invalid_request(format!("invalid path `{}`: {e}", change.path))
            })?;
            if path.is_root() {
                return Err(Self::invalid_request(
                    "file path must not be the repository root",
                ));
            }
            match change.action {
                FileChangeAction::Upsert => {
                    let (file_id, executable) = if let Some(encoded) = &change.content_base64 {
                        let bytes = base64::engine::general_purpose::STANDARD
                            .decode(encoded.as_bytes())
                            .map_err(|e| {
                                Self::invalid_request(format!(
                                    "invalid base64 for `{}`: {e}",
                                    change.path
                                ))
                            })?;
                        let (id, _) = self
                            .write_object_sync("file", &bytes)
                            .with_context(|| format!("write file blob for `{}`", change.path))?;
                        (FileId::new(id), change.executable.unwrap_or(false))
                    } else if let Some(hex) = &change.file_id {
                        let id = FileId::new(from_hex(hex).with_context(|| {
                            Self::invalid_request(format!(
                                "invalid file id `{hex}` for `{}`",
                                change.path
                            ))
                        })?);
                        // Validate that the referenced blob exists before
                        // recording it in a shard commit.
                        self.get_object_sync("file", id.as_bytes())
                            .with_context(|| format!("read referenced file id `{hex}`"))?;
                        (id, change.executable.unwrap_or(false))
                    } else {
                        return Err(Self::invalid_request(format!(
                            "upsert of `{}` needs contentBase64 or fileId",
                            change.path
                        )));
                    };
                    builder.set_or_remove(
                        path,
                        Some(TreeValue::File {
                            id: file_id,
                            executable,
                            copy_id: CopyId::placeholder(),
                        }),
                    );
                }
                FileChangeAction::Delete => {
                    builder.set_or_remove(path, None);
                }
                FileChangeAction::Symlink => {
                    let target = change.symlink_target.as_deref().ok_or_else(|| {
                        Self::invalid_request(format!(
                            "symlink `{}` needs symlinkTarget",
                            change.path
                        ))
                    })?;
                    let (id, _) = self
                        .write_object_sync("symlink", target.as_bytes())
                        .with_context(|| format!("write symlink for `{}`", change.path))?;
                    builder.set_or_remove(path, Some(TreeValue::Symlink(SymlinkId::new(id))));
                }
            }
        }
        pollster::block_on(builder.write_tree()).map_err(|e| anyhow!("write shard tree: {e}"))
    }

    fn gather_shard_entry(&self, commit: &Commit) -> Result<wal::WalEntry> {
        let mut records = Vec::new();
        let mut seen: HashSet<(u8, Vec<u8>)> = HashSet::new();

        // Files and symlinks first, then trees, then the commit itself.
        let mut file_records = Vec::new();
        let mut tree_records = Vec::new();
        let mut trees: Vec<TreeId> = commit.tree_ids().iter().cloned().collect();
        let backend = self.store.backend();
        let mut seen_trees: HashSet<Vec<u8>> = HashSet::new();
        while let Some(tree_id) = trees.pop() {
            if !seen_trees.insert(tree_id.as_bytes().to_vec()) {
                continue;
            }
            if seen.insert((1, tree_id.as_bytes().to_vec())) {
                let data = self
                    .get_object_sync("tree", tree_id.as_bytes())
                    .with_context(|| format!("read tree {}", tree_id.hex()))?;
                tree_records.push(wal::WalRecord {
                    kind: wal::RecordKind::Tree,
                    id: tree_id.as_bytes().to_vec(),
                    data,
                });
            }
            let tree = pollster::block_on(backend.read_tree(RepoPath::root(), &tree_id))
                .map_err(|e| anyhow!("read tree {}: {e}", tree_id.hex()))?;
            for entry in tree.entries() {
                match entry.value() {
                    TreeValue::Tree(child) => trees.push(child.clone()),
                    TreeValue::File { id, .. } => {
                        if seen.insert((2, id.as_bytes().to_vec())) {
                            let data = self
                                .get_object_sync("file", id.as_bytes())
                                .with_context(|| format!("read file {}", id.hex()))?;
                            file_records.push(wal::WalRecord {
                                kind: wal::RecordKind::File,
                                id: id.as_bytes().to_vec(),
                                data,
                            });
                        }
                    }
                    TreeValue::Symlink(id) => {
                        if seen.insert((3, id.as_bytes().to_vec())) {
                            let data = self
                                .get_object_sync("symlink", id.as_bytes())
                                .with_context(|| format!("read symlink {}", id.hex()))?;
                            file_records.push(wal::WalRecord {
                                kind: wal::RecordKind::Symlink,
                                id: id.as_bytes().to_vec(),
                                data,
                            });
                        }
                    }
                    TreeValue::GitSubmodule(_) => {}
                }
            }
        }

        let commit_data = self
            .get_object_sync("commit", commit.id().as_bytes())
            .with_context(|| format!("read commit {}", commit.id().hex()))?;
        records.extend(file_records);
        records.extend(tree_records);
        records.push(wal::WalRecord {
            kind: wal::RecordKind::Commit,
            id: commit.id().as_bytes().to_vec(),
            data: commit_data,
        });
        Ok(wal::WalEntry {
            op_id: commit.id().as_bytes().to_vec(),
            parents: commit
                .parent_ids()
                .iter()
                .map(|id| id.as_bytes().to_vec())
                .collect(),
            records,
        })
    }

    fn put_shard_entry(&self, commit: &Commit) -> Result<()> {
        let entry = self.gather_shard_entry(commit)?;
        let encoded = entry.encode()?;
        let key = Self::shard_key(&commit.id().hex());
        self.bucket
            .put_immutable(&key, &encoded)
            .with_context(|| format!("write workspace shard {key}"))?;
        Ok(())
    }

    fn persist_workspace_commit(
        &self,
        workspace: &str,
        commit: &Commit,
        base_commit_id: String,
        sparse_paths: Vec<String>,
        expected_version: Option<u64>,
    ) -> Result<SnapshotResponse> {
        // Re-check under the per-workspace lock before doing durable work.
        let current = self.check_expected_shard_version(workspace, expected_version)?;
        let actual = current.as_ref().map_or(0, |shard| shard.shard_version);
        let next_version = actual.checked_add(1).context("shard version exhausted")?;
        // The immutable shard bundle is written before the CAS'd workspace
        // pointer, so a crash can leave only an unreferenced shard behind.
        self.put_shard_entry(commit)?;

        let shard = WorkspaceShard {
            name: workspace.to_string(),
            shard_version: next_version,
            commit_id: commit.id().hex(),
            change_id: commit.change_id().hex(),
            base_commit_id: base_commit_id.clone(),
            description: commit.description().to_string(),
            sparse_paths: sparse_paths.clone(),
            has_conflict: commit.has_conflict(),
            updated_at: Self::now_unix_secs(),
        };
        let key = Self::workspace_key(workspace);
        let data = serde_json::to_vec_pretty(&shard).context("encode workspace shard metadata")?;

        if self.bucket_conditional_put {
            // The etag must describe the shard used to build this commit. A
            // different server may have advanced the pointer since startup.
            let (stored, expected_etag) = self
                .bucket
                .get_with_etag(&key)
                .with_context(|| format!("read current workspace metadata {key}"))?
                .unzip();
            let stored = stored.as_deref().map(serde_json::from_slice).transpose()?;
            if stored != current {
                return self.shard_conflict(workspace, actual, stored);
            }
            match self
                .bucket
                .compare_and_put(&key, &data, expected_etag.as_deref())
            {
                Ok(_) => {}
                Err(jj_tandem_storage::CasError::Conflict) => {
                    let stored = self
                        .bucket
                        .get(&key)?
                        .as_deref()
                        .map(serde_json::from_slice)
                        .transpose()?;
                    return self.shard_conflict(workspace, actual, stored);
                }
                Err(jj_tandem_storage::CasError::Other(err)) => {
                    return Err(err.context(format!("write workspace metadata {key}")));
                }
            }
        } else {
            self.bucket
                .put_overwrite(&key, &data)
                .with_context(|| format!("write workspace metadata {key}"))?;
        }

        self.workspace_shards
            .lock()
            .map_err(|e| anyhow!("workspace shards lock: {e}"))?
            .insert(workspace.to_string(), shard);
        let _ = self.forge_events.send(ForgeEvent::WorkspaceUpdated {
            workspace: workspace.to_string(),
            commit_id: commit.id().hex(),
            change_id: commit.change_id().hex(),
            shard_version: next_version,
        });
        Ok(SnapshotResponse {
            workspace: workspace.to_string(),
            commit_id: commit.id().hex(),
            change_id: commit.change_id().hex(),
            base_commit_id,
            shard_version: next_version,
            has_conflict: commit.has_conflict(),
        })
    }

    fn shard_conflict(
        &self,
        workspace: &str,
        expected: u64,
        stored: Option<WorkspaceShard>,
    ) -> Result<SnapshotResponse> {
        let actual = stored.as_ref().map_or(0, |shard| shard.shard_version);
        if let Some(shard) = stored {
            self.recover_workspace_commit_chain(&shard.commit_id, &mut HashSet::new())?;
            self.workspace_shards
                .lock()
                .map_err(|e| anyhow!("workspace shards lock: {e}"))?
                .insert(workspace.to_string(), shard);
        }
        Err(anyhow::Error::new(ShardConflict {
            workspace: workspace.to_string(),
            expected,
            actual,
        }))
    }

    fn resolve_workspace_source(&self, workspace: &str) -> Result<(Commit, String, Vec<String>)> {
        if let Some(shard) = self.current_workspace_shard(workspace)? {
            let commit = self.commit_by_hex(&shard.commit_id)?;
            return Ok((commit, shard.base_commit_id, shard.sparse_paths));
        }
        let commit = self.initial_base_commit()?;
        let base_commit_id = commit.id().hex();
        Ok((commit, base_commit_id, Vec::new()))
    }

    // ─── Durable shard recovery ───────────────────────────────────────────────

    fn backend_has_commit(&self, id: &CommitId) -> Result<bool> {
        if id == self.store.backend().root_commit_id() {
            return Ok(true);
        }
        match pollster::block_on(self.store.backend().read_commit(id)) {
            Ok(_) => Ok(true),
            Err(jj_lib::backend::BackendError::ObjectNotFound { .. }) => Ok(false),
            Err(err) => Err(anyhow!("read commit {}: {err}", id.hex())),
        }
    }

    fn read_shard_entry(&self, commit_hex: &str) -> Result<Option<wal::WalEntry>> {
        let key = Self::shard_key(commit_hex);
        let Some(bytes) = self
            .bucket
            .get(&key)
            .with_context(|| format!("read workspace shard {key}"))?
        else {
            return Ok(None);
        };
        let entry = wal::WalEntry::decode(&bytes)
            .with_context(|| format!("decode workspace shard {key}"))?;
        anyhow::ensure!(
            entry.op_id == from_hex(commit_hex)?,
            "workspace shard {key} does not match its commit header"
        );
        Ok(Some(entry))
    }

    fn recover_workspace_commit_chain(
        &self,
        head_hex: &str,
        seen: &mut HashSet<String>,
    ) -> Result<()> {
        enum Step {
            Visit(String),
            Apply(String),
        }
        let mut entries: HashMap<String, wal::WalEntry> = HashMap::new();
        let mut stack = vec![Step::Visit(head_hex.to_string())];
        while let Some(step) = stack.pop() {
            match step {
                Step::Visit(hex) => {
                    if !seen.insert(hex.clone()) {
                        continue;
                    }
                    let id = CommitId::new(
                        from_hex(&hex)
                            .with_context(|| format!("decode shard commit id `{hex}`"))?,
                    );
                    if self.backend_has_commit(&id)? {
                        continue;
                    }
                    let entry = self.read_shard_entry(&hex)?.ok_or_else(|| {
                        anyhow!(
                            "workspace references commit {hex}, but its shard {} is missing",
                            Self::shard_key(&hex)
                        )
                    })?;
                    let parents: Vec<String> =
                        entry.parents.iter().map(|parent| to_hex(parent)).collect();
                    entries.insert(hex.clone(), entry);
                    stack.push(Step::Apply(hex));
                    for parent in parents {
                        stack.push(Step::Visit(parent));
                    }
                }
                Step::Apply(hex) => {
                    let entry = entries.remove(&hex).ok_or_else(|| {
                        anyhow!("internal error: missing cached workspace shard {hex}")
                    })?;
                    for record in &entry.records {
                        let kind = match record.kind {
                            wal::RecordKind::File => "file",
                            wal::RecordKind::Tree => "tree",
                            wal::RecordKind::Commit => "commit",
                            wal::RecordKind::Symlink => "symlink",
                            other => {
                                return Err(anyhow!(
                                    "workspace shard {hex} has unsupported record kind {other:?}"
                                ))
                            }
                        };
                        let (id, _) = self
                            .write_object_sync(kind, &record.data)
                            .with_context(|| format!("replay shard object {kind}"))?;
                        anyhow::ensure!(
                            id == record.id,
                            "replayed shard {kind} object hashed to {} but recorded {}",
                            to_hex(&id),
                            to_hex(&record.id)
                        );
                    }
                    let id = CommitId::new(from_hex(&hex)?);
                    self.store
                        .get_commit(&id)
                        .with_context(|| format!("verify recovered shard commit {hex}"))?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn recover_workspace_shards(&self) -> Result<()> {
        let keys = self
            .bucket
            .list_prefix(WORKSPACE_KEY_PREFIX)
            .context("list workspace shards in bucket")?;
        let mut recovered = BTreeMap::new();
        for key in keys {
            let Some(rest) = key.strip_prefix(WORKSPACE_KEY_PREFIX) else {
                continue;
            };
            let Some(stem) = rest.strip_suffix(".json") else {
                continue;
            };
            if stem.is_empty() || stem.contains('/') {
                continue;
            }
            let bytes = self
                .bucket
                .get(&key)
                .with_context(|| format!("read workspace shard metadata {key}"))?
                .ok_or_else(|| anyhow!("workspace shard metadata {key} disappeared"))?;
            let shard: WorkspaceShard = serde_json::from_slice(&bytes)
                .with_context(|| format!("decode workspace shard metadata {key}"))?;
            let mut seen = HashSet::new();
            self.recover_workspace_commit_chain(&shard.commit_id, &mut seen)
                .with_context(|| format!("recover workspace `{}` shard chain", shard.name))?;
            recovered.insert(shard.name.clone(), shard);
        }
        let mut shards = self
            .workspace_shards
            .lock()
            .map_err(|e| anyhow!("workspace shards lock: {e}"))?;
        for (name, shard) in recovered {
            shards.insert(name, shard);
        }
        Ok(())
    }

    // ─── Revision resolution ──────────────────────────────────────────────────

    pub fn resolve_rev_to_commit(&self, rev: &str) -> Result<Commit> {
        let trimmed = rev.trim();
        if trimmed.is_empty() {
            return Err(Self::invalid_request("revision is empty"));
        }
        let head_repo = self.load_head_repo()?;
        if let Some(name) = Self::parse_workspace_selector(trimmed) {
            if let Some(shard) = self.current_workspace_shard(name)? {
                return self.commit_by_hex(&shard.commit_id);
            }
            let Some(id) = head_repo
                .view()
                .get_wc_commit_id(&WorkspaceNameBuf::from(name.to_string()))
            else {
                return Err(anyhow::Error::new(NotFound(format!(
                    "workspace `{name}` has no working-copy commit"
                ))));
            };
            return self
                .store
                .get_commit(id)
                .map_err(|e| anyhow!("read commit {}: {e}", id.hex()));
        }
        if trimmed == "@" {
            if let Some(shard) = self.current_workspace_shard("default")? {
                return self.commit_by_hex(&shard.commit_id);
            }
            let Some(id) = head_repo.view().get_wc_commit_id(WorkspaceName::DEFAULT) else {
                return Err(anyhow::Error::new(NotFound(
                    "workspace `default` has no working-copy commit".to_string(),
                )));
            };
            return self
                .store
                .get_commit(id)
                .map_err(|e| anyhow!("read commit {}: {e}", id.hex()));
        }

        // An exact full commit ID must never be shadowed by a bookmark of the same name.
        if trimmed.len() == self.store.root_commit_id().as_bytes().len() * 2
            && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
        {
            if let Ok(commit) = self.commit_by_hex(trimmed) {
                return Ok(commit);
            }
        }

        // Local bookmarks win over hex prefixes and general revsets.
        if let Some((_, target)) = head_repo
            .view()
            .local_bookmarks()
            .find(|(name, _)| name.as_str() == trimmed)
        {
            if let Some(id) = target.as_normal() {
                return self
                    .store
                    .get_commit(id)
                    .map_err(|e| anyhow!("read commit {}: {e}", id.hex()));
            }
            if target.is_present() {
                if let Some(id) = target.present_adds().next() {
                    return self
                        .store
                        .get_commit(id)
                        .map_err(|e| anyhow!("read commit {}: {e}", id.hex()));
                }
            }
            return Err(anyhow::Error::new(NotFound(format!(
                "bookmark `{trimmed}` is absent"
            ))));
        }

        // Commit ID prefixes that name a sharded workspace commit are not in
        // the global head repo's index, so check shard heads explicitly.
        if trimmed.len() >= 8 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
            let lower = trimmed.to_ascii_lowercase();
            let mut matches = Vec::new();
            for shard in self.all_workspace_shards()?.values() {
                if shard.commit_id.starts_with(&lower) {
                    matches.push(shard.commit_id.clone());
                }
            }
            matches.sort();
            matches.dedup();
            if matches.len() == 1 {
                return self.commit_by_hex(&matches[0]);
            }
            if matches.len() > 1 {
                return Err(Self::invalid_request(format!(
                    "commit id prefix `{trimmed}` is ambiguous"
                )));
            }
            // A complete commit id may name an older sharded commit that is no
            // longer the workspace tip.
            let id_len = self.store.backend().commit_id_length() * 2;
            if lower.len() == id_len {
                if let Ok(bytes) = from_hex(&lower) {
                    let id = CommitId::new(bytes);
                    if let Ok(commit) = self.store.get_commit(&id) {
                        return Ok(commit);
                    }
                }
            }
        }

        let ids = self.evaluate_revset_ids(&head_repo, trimmed, Some(1))?;
        let Some(id) = ids.into_iter().next() else {
            return Err(anyhow::Error::new(NotFound(format!(
                "revision `{trimmed}` matched no commits"
            ))));
        };
        self.store
            .get_commit(&id)
            .map_err(|e| anyhow!("read commit {}: {e}", id.hex()))
    }

    fn evaluate_revset_ids(
        &self,
        head_repo: &Arc<ReadonlyRepo>,
        revset: &str,
        limit: Option<usize>,
    ) -> Result<Vec<CommitId>> {
        let mut diagnostics = jj_lib::revset::RevsetDiagnostics::new();
        let aliases_map = jj_lib::revset::RevsetAliasesMap::new();
        let fileset_aliases_map = jj_lib::fileset::FilesetAliasesMap::new();
        let extensions = jj_lib::revset::RevsetExtensions::default();
        let path_converter = jj_lib::ui_path::RepoPathUiConverter::Fs {
            cwd: PathBuf::from("/"),
            base: PathBuf::from("/"),
        };
        let workspace_name = WorkspaceName::DEFAULT;
        let workspace_ctx = jj_lib::revset::RevsetWorkspaceContext {
            path_converter: &path_converter,
            workspace_name,
        };
        let settings = self.repo_loader.settings();
        let context = jj_lib::revset::RevsetParseContext {
            aliases_map: &aliases_map,
            local_variables: HashMap::new(),
            user_email: settings.user_email(),
            current_time: jiff::ZonedDateTime::now(),
            default_ignored_remote: None,
            fileset_aliases_map: &fileset_aliases_map,
            extensions: &extensions,
            workspace: Some(workspace_ctx),
        };
        let expression = jj_lib::revset::parse(&mut diagnostics, revset, &context)
            .map_err(|e| Self::invalid_request(format!("invalid revset `{revset}`: {e}")))?;
        let symbol_resolver =
            jj_lib::revset::SymbolResolver::new(head_repo.as_ref(), extensions.symbol_resolvers());
        let resolved = pollster::block_on(
            expression.resolve_user_expression(head_repo.as_ref(), &symbol_resolver),
        )
        .map_err(|e| match &e {
            jj_lib::revset::RevsetResolutionError::NoSuchRevision { .. }
            | jj_lib::revset::RevsetResolutionError::WorkspaceMissingWorkingCopy { .. } => {
                anyhow::Error::new(NotFound(format!("revision `{revset}`: {e}")))
            }
            _ => Self::invalid_request(format!("resolve revset `{revset}`: {e}")),
        })?;
        let evaluated = resolved
            .evaluate()
            .map_err(|e| Self::invalid_request(format!("evaluate revset `{revset}`: {e}")))?;
        let mut stream = evaluated.stream();
        let mut ids = Vec::new();
        while let Some(result) = pollster::block_on(stream.next()) {
            let id = result
                .map_err(|e| Self::invalid_request(format!("evaluate revset `{revset}`: {e}")))?;
            ids.push(id);
            if limit.is_some_and(|limit| ids.len() >= limit) {
                break;
            }
        }
        Ok(ids)
    }

    // ─── Server-evaluated queries ─────────────────────────────────────────────

    pub fn fetch_objects_sync(&self, keys: &[FetchObjectKey]) -> Result<Vec<FetchObjectItem>> {
        let mut items = Vec::with_capacity(keys.len());
        for key in keys {
            let kind = wire::kind_name(key.kind).ok_or_else(|| {
                Self::invalid_request(format!("unknown object kind {}", key.kind))
            })?;
            let data = match self.get_object_sync(kind, &key.id) {
                Ok(bytes) => Some(bytes),
                Err(err) if err.downcast_ref::<NotFound>().is_some() => None,
                Err(err) => return Err(err),
            };
            items.push(FetchObjectItem {
                kind: key.kind,
                id: key.id.clone(),
                data,
            });
        }
        Ok(items)
    }

    pub fn prefetch_tree_sync(
        &self,
        req: &PrefetchTreeRequest,
    ) -> Result<(String, String, Vec<FetchObjectItem>)> {
        let commit = self.resolve_rev_to_commit(&req.rev)?;
        let have: HashSet<String> = req
            .have_ids
            .iter()
            .map(|id| id.trim().to_ascii_lowercase())
            .collect();
        let sparse_paths = Self::parse_sparse_paths(&req.sparse_paths)?;
        let prefix_matcher = if sparse_paths.is_empty() {
            None
        } else {
            Some(PrefixMatcher::new(&sparse_paths))
        };
        let everything = EverythingMatcher;
        let matcher: &dyn Matcher = match &prefix_matcher {
            Some(matcher) => matcher,
            None => &everything,
        };

        let mut items = Vec::new();
        let mut seen: HashSet<(u16, Vec<u8>)> = HashSet::new();
        if !have.contains(&commit.id().hex()) {
            let id = commit.id().as_bytes().to_vec();
            if seen.insert((wire::KIND_COMMIT, id.clone())) {
                let data = self
                    .get_object_sync("commit", &id)
                    .with_context(|| format!("read commit {}", commit.id().hex()))?;
                items.push(FetchObjectItem {
                    kind: wire::KIND_COMMIT,
                    id,
                    data: Some(data),
                });
            }
        }

        let backend = self.store.backend();
        let mut stack: Vec<(RepoPathBuf, TreeId)> = commit
            .tree_ids()
            .iter()
            .rev()
            .map(|tree_id| (RepoPathBuf::root(), tree_id.clone()))
            .collect();
        while let Some((dir, tree_id)) = stack.pop() {
            if matcher.visit(&dir).is_nothing() {
                continue;
            }
            let tree_id_bytes = tree_id.as_bytes().to_vec();
            if !have.contains(&tree_id.hex())
                && seen.insert((wire::KIND_TREE, tree_id_bytes.clone()))
            {
                let data = self
                    .get_object_sync("tree", &tree_id_bytes)
                    .with_context(|| format!("read tree {}", tree_id.hex()))?;
                items.push(FetchObjectItem {
                    kind: wire::KIND_TREE,
                    id: tree_id_bytes,
                    data: Some(data),
                });
            }
            let tree = pollster::block_on(backend.read_tree(RepoPath::root(), &tree_id))
                .map_err(|e| anyhow!("read tree {}: {e}", tree_id.hex()))?;
            let mut children = Vec::new();
            for entry in tree.entries() {
                let path = dir.join(entry.name());
                match entry.value() {
                    TreeValue::Tree(child) => {
                        if !matcher.visit(&path).is_nothing() {
                            children.push((path, child.clone()));
                        }
                    }
                    TreeValue::File { id, .. } => {
                        if matcher.matches(&path) && !have.contains(&id.hex()) {
                            let id_bytes = id.as_bytes().to_vec();
                            if seen.insert((wire::KIND_FILE, id_bytes.clone())) {
                                let data = self
                                    .get_object_sync("file", &id_bytes)
                                    .with_context(|| format!("read file {}", id.hex()))?;
                                items.push(FetchObjectItem {
                                    kind: wire::KIND_FILE,
                                    id: id_bytes,
                                    data: Some(data),
                                });
                            }
                        }
                    }
                    TreeValue::Symlink(id) => {
                        if matcher.matches(&path) && !have.contains(&id.hex()) {
                            let id_bytes = id.as_bytes().to_vec();
                            if seen.insert((wire::KIND_SYMLINK, id_bytes.clone())) {
                                let data = self
                                    .get_object_sync("symlink", &id_bytes)
                                    .with_context(|| format!("read symlink {}", id.hex()))?;
                                items.push(FetchObjectItem {
                                    kind: wire::KIND_SYMLINK,
                                    id: id_bytes,
                                    data: Some(data),
                                });
                            }
                        }
                    }
                    TreeValue::GitSubmodule(_) => {}
                }
            }
            stack.extend(children.into_iter().rev());
        }

        Ok((commit.id().hex(), Self::tree_id_hex(&commit), items))
    }

    fn tree_id_hex(commit: &Commit) -> String {
        commit
            .tree_ids()
            .as_resolved()
            .or_else(|| commit.tree_ids().iter().next())
            .map(|id| id.hex())
            .unwrap_or_default()
    }

    pub fn list_tree_sync(
        &self,
        rev: &str,
        path_prefix: Option<&str>,
        sparse_paths: &[String],
    ) -> Result<TreeListResponse> {
        let commit = self.resolve_rev_to_commit(rev)?;
        let sparse = Self::parse_sparse_paths(sparse_paths)?;
        let prefix_matcher = if sparse.is_empty() {
            None
        } else {
            Some(PrefixMatcher::new(&sparse))
        };
        let everything = EverythingMatcher;
        let matcher: &dyn Matcher = match &prefix_matcher {
            Some(matcher) => matcher,
            None => &everything,
        };
        let path_prefix = match path_prefix {
            Some(prefix) if !prefix.trim().is_empty() => Some(
                RepoPathBuf::from_relative_path(Path::new(prefix.trim())).map_err(|e| {
                    Self::invalid_request(format!("invalid path prefix `{prefix}`: {e}"))
                })?,
            ),
            _ => None,
        };

        let mut entries = Vec::new();
        let mut stream = commit.tree().entries_matching(matcher);
        while let Some((path, value)) = pollster::block_on(stream.next()) {
            let value = value
                .map_err(|e| anyhow!("read tree entry {}: {e}", path.as_internal_file_string()))?;
            if let Some(prefix) = &path_prefix {
                if !path.starts_with(prefix) {
                    continue;
                }
            }
            let path_string = path.as_internal_file_string().to_string();
            let (kind, id, executable, conflict) = match value.into_resolved() {
                Ok(Some(TreeValue::File { id, executable, .. })) => {
                    (TreeEntryKind::File, Some(id.hex()), executable, false)
                }
                Ok(Some(TreeValue::Symlink(id))) => {
                    (TreeEntryKind::Symlink, Some(id.hex()), false, false)
                }
                Ok(Some(TreeValue::Tree(_)) | Some(TreeValue::GitSubmodule(_))) => continue,
                Ok(None) => continue,
                Err(_) => (TreeEntryKind::Conflict, None, false, true),
            };
            entries.push(TreeEntry {
                path: path_string,
                kind,
                id,
                executable,
                conflict,
            });
        }
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(TreeListResponse {
            commit_id: commit.id().hex(),
            change_id: commit.change_id().hex(),
            tree_id: Self::tree_id_hex(&commit),
            entries,
        })
    }

    pub fn read_file_sync(&self, rev: &str, path: &str) -> Result<(String, String, bool, Vec<u8>)> {
        let commit = self.resolve_rev_to_commit(rev)?;
        let repo_path = RepoPathBuf::from_relative_path(Path::new(path))
            .map_err(|e| Self::invalid_request(format!("invalid path `{path}`: {e}")))?;
        if repo_path.is_root() {
            return Err(Self::invalid_request(
                "file path must not be the repository root",
            ));
        }
        let value = pollster::block_on(commit.tree().path_value(&repo_path))
            .map_err(|e| anyhow!("read tree path `{path}`: {e}"))?;
        match value.into_resolved() {
            Ok(Some(TreeValue::File { id, executable, .. })) => {
                let bytes = self
                    .get_object_sync("file", id.as_bytes())
                    .with_context(|| format!("read file `{path}`"))?;
                Ok((commit.id().hex(), id.hex(), executable, bytes))
            }
            Ok(None) => Err(anyhow::Error::new(NotFound(format!(
                "file `{path}` not found in {}",
                commit.id().hex()
            )))),
            Ok(Some(TreeValue::Symlink(_))) => Err(Self::invalid_request(format!(
                "`{path}` is a symlink, not a regular file"
            ))),
            Ok(Some(TreeValue::Tree(_))) => Err(Self::invalid_request(format!(
                "`{path}` is a directory, not a regular file"
            ))),
            Ok(Some(TreeValue::GitSubmodule(_))) => Err(Self::invalid_request(format!(
                "`{path}` is a git submodule, not a regular file"
            ))),
            Err(_) => Err(Self::invalid_request(format!(
                "`{path}` is conflicted in {}",
                commit.id().hex()
            ))),
        }
    }

    pub fn log_sync(&self, revset: Option<&str>, limit: usize) -> Result<LogResponse> {
        let limit = limit.clamp(1, LOG_MAX_LIMIT);
        let head_repo = self.load_head_repo()?;
        let mut commits: Vec<Commit> = Vec::new();

        let direct_workspace = revset.and_then(|rev| {
            let trimmed = rev.trim();
            if let Some(name) = Self::parse_workspace_selector(trimmed) {
                return Some(name.to_string());
            }
            if trimmed == "@" {
                return Some("default".to_string());
            }
            None
        });
        let shard_commit = match direct_workspace.as_deref() {
            Some(name) => self.current_workspace_shard(name)?,
            None => None,
        };
        if let Some(shard) = shard_commit {
            let root_id = self.store.root_commit_id().clone();
            let mut next = Some(CommitId::new(from_hex(&shard.commit_id)?));
            while let Some(id) = next {
                if commits.len() >= limit || id == root_id {
                    break;
                }
                let commit = self
                    .store
                    .get_commit(&id)
                    .map_err(|e| anyhow!("read commit {}: {e}", id.hex()))?;
                next = commit
                    .parent_ids()
                    .first()
                    .cloned()
                    .filter(|p| p != &root_id);
                commits.push(commit);
            }
        } else {
            let revset = revset
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("all()");
            let ids = self.evaluate_revset_ids(&head_repo, revset, Some(limit))?;
            let root_id = self.store.root_commit_id().clone();
            for id in ids {
                if id == root_id {
                    continue;
                }
                let commit = self
                    .store
                    .get_commit(&id)
                    .map_err(|e| anyhow!("read commit {}: {e}", id.hex()))?;
                commits.push(commit);
            }
        }

        let mut bookmarks_by_commit: HashMap<String, Vec<String>> = HashMap::new();
        for (name, target) in head_repo.view().local_bookmarks() {
            if !target.is_present() {
                continue;
            }
            let mut ids: Vec<String> = target.present_adds().map(|id| id.hex()).collect();
            ids.sort();
            ids.dedup();
            for id in ids {
                bookmarks_by_commit
                    .entry(id)
                    .or_default()
                    .push(name.as_str().to_string());
            }
        }
        let mut workspaces_by_commit: HashMap<String, Vec<String>> = HashMap::new();
        for (name, id) in head_repo.view().wc_commit_ids() {
            workspaces_by_commit
                .entry(id.hex())
                .or_default()
                .push(name.as_str().to_string());
        }
        for shard in self.all_workspace_shards()?.values() {
            workspaces_by_commit
                .entry(shard.commit_id.clone())
                .or_default()
                .push(shard.name.clone());
        }
        for names in bookmarks_by_commit.values_mut() {
            names.sort();
            names.dedup();
        }
        for names in workspaces_by_commit.values_mut() {
            names.sort();
            names.dedup();
        }

        let mut summaries = Vec::with_capacity(commits.len());
        for commit in commits {
            let id_hex = commit.id().hex();
            let mut bookmarks = bookmarks_by_commit.remove(&id_hex).unwrap_or_default();
            bookmarks.sort();
            let mut workspaces = workspaces_by_commit.remove(&id_hex).unwrap_or_default();
            workspaces.sort();
            let is_empty = pollster::block_on(commit.is_empty(head_repo.index())).unwrap_or(false);
            summaries.push(CommitSummary {
                commit_id: id_hex,
                change_id: commit.change_id().hex(),
                parents: commit.parent_ids().iter().map(|id| id.hex()).collect(),
                description: commit.description().to_string(),
                author_name: commit.author().name.clone(),
                author_email: commit.author().email.clone(),
                author_timestamp: commit.author().timestamp.timestamp.0,
                committer_timestamp: commit.committer().timestamp.timestamp.0,
                bookmarks,
                workspaces,
                has_conflict: commit.has_conflict(),
                is_empty,
            });
        }
        Ok(LogResponse { commits: summaries })
    }

    fn tree_value_id(value: &Merge<Option<TreeValue>>) -> Option<String> {
        match value.as_resolved() {
            Some(Some(TreeValue::File { id, .. })) => Some(id.hex()),
            Some(Some(TreeValue::Symlink(id))) => Some(id.hex()),
            _ => None,
        }
    }

    fn tree_value_bytes(&self, value: &Merge<Option<TreeValue>>) -> Result<Option<Vec<u8>>> {
        let Some(tree_value) = value.as_resolved() else {
            return Ok(None);
        };
        match tree_value {
            None => Ok(None),
            Some(TreeValue::File { id, .. }) => {
                let bytes = self
                    .get_object_sync("file", id.as_bytes())
                    .with_context(|| format!("read file {}", id.hex()))?;
                Ok(Some(bytes))
            }
            Some(TreeValue::Symlink(id)) => {
                let bytes = self
                    .get_object_sync("symlink", id.as_bytes())
                    .with_context(|| format!("read symlink {}", id.hex()))?;
                Ok(Some(bytes))
            }
            Some(TreeValue::Tree(_)) => Ok(None),
            Some(TreeValue::GitSubmodule(_)) => Ok(Some(Vec::new())),
        }
    }

    pub fn diff_sync(
        &self,
        from_rev: Option<&str>,
        to_rev: &str,
        path_prefix: Option<&str>,
    ) -> Result<DiffResponse> {
        let to_commit = self.resolve_rev_to_commit(to_rev)?;
        let head_repo = self.load_head_repo()?;
        let from_commit = match from_rev {
            Some(rev) => Some(self.resolve_rev_to_commit(rev)?),
            None => None,
        };
        let (from_tree, from_commit_id) = match &from_commit {
            Some(from) => (from.tree(), from.id().hex()),
            None => {
                let parent_ids = to_commit.parent_ids();
                let tree = if parent_ids.is_empty() {
                    self.empty_tree()
                } else if parent_ids.len() == 1 {
                    self.store
                        .get_commit(&parent_ids[0])
                        .map_err(|e| anyhow!("read parent {}: {e}", parent_ids[0].hex()))?
                        .tree()
                } else {
                    let parents: Vec<Commit> = parent_ids
                        .iter()
                        .map(|id| self.store.get_commit(id))
                        .collect::<std::result::Result<_, _>>()
                        .map_err(|e| anyhow!("read parent commits: {e}"))?;
                    pollster::block_on(jj_lib::rewrite::merge_commit_trees(
                        head_repo.as_ref(),
                        &parents,
                    ))
                    .unwrap_or_else(|_| parents[0].tree())
                };
                let from_id = parent_ids
                    .first()
                    .map(|id| id.hex())
                    .unwrap_or_else(|| self.store.root_commit_id().hex());
                (tree, from_id)
            }
        };

        let prefix_path = match path_prefix {
            Some(prefix) if !prefix.trim().is_empty() => Some(
                RepoPathBuf::from_relative_path(Path::new(prefix.trim())).map_err(|e| {
                    Self::invalid_request(format!("invalid path prefix `{prefix}`: {e}"))
                })?,
            ),
            _ => None,
        };
        let prefix_matcher = prefix_path.as_ref().map(|path| PrefixMatcher::new([path]));
        let everything = EverythingMatcher;
        let matcher: &dyn Matcher = match &prefix_matcher {
            Some(matcher) => matcher,
            None => &everything,
        };
        let to_tree = to_commit.tree();
        let entries = pollster::block_on(async {
            let mut stream = from_tree.diff(&to_tree, matcher);
            let mut out = Vec::new();
            while let Some(entry) = stream.next().await {
                out.push(entry);
            }
            out
        });

        let mut files = Vec::new();
        for entry in entries {
            let values = entry
                .values
                .map_err(|e| anyhow!("diff {}: {e}", entry.path.as_internal_file_string()))?;
            let before = values.before;
            let after = values.after;
            let before_id = Self::tree_value_id(&before);
            let after_id = Self::tree_value_id(&after);
            let conflict = !before.is_resolved() || !after.is_resolved();
            let before_present = before.is_present();
            let after_present = after.is_present();
            if !conflict && !before_present && !after_present {
                continue;
            }
            let status = if conflict {
                DiffFileStatus::Conflict
            } else if !before_present && after_present {
                DiffFileStatus::Added
            } else if before_present && !after_present {
                DiffFileStatus::Removed
            } else {
                DiffFileStatus::Modified
            };
            let before_bytes = if conflict {
                None
            } else {
                self.tree_value_bytes(&before)?
            };
            let after_bytes = if conflict {
                None
            } else {
                self.tree_value_bytes(&after)?
            };
            let binary = before_bytes
                .as_ref()
                .is_some_and(|bytes| bytes.contains(&0))
                || after_bytes.as_ref().is_some_and(|bytes| bytes.contains(&0));
            let patch = if binary || conflict {
                None
            } else {
                Some(Self::format_unified_patch(
                    before_bytes.as_deref().unwrap_or(&[]),
                    after_bytes.as_deref().unwrap_or(&[]),
                ))
            };
            files.push(DiffFileEntry {
                path: entry.path.as_internal_file_string().to_string(),
                status,
                old_id: if conflict { None } else { before_id },
                new_id: if conflict { None } else { after_id },
                patch,
                binary,
            });
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(DiffResponse {
            from_commit_id,
            to_commit_id: to_commit.id().hex(),
            files,
        })
    }

    fn format_unified_patch(old: &[u8], new: &[u8]) -> String {
        if old == new {
            return String::new();
        }
        let old_text = String::from_utf8_lossy(old);
        let new_text = String::from_utf8_lossy(new);
        let old_lines: Vec<&str> = old_text.lines().collect();
        let new_lines: Vec<&str> = new_text.lines().collect();
        enum Op<'a> {
            Equal(&'a str),
            Delete(&'a str),
            Insert(&'a str),
        }
        let ops: Vec<Op<'_>> = {
            let n = old_lines.len();
            let m = new_lines.len();
            if n.saturating_mul(m) > 4_000_000 {
                let mut ops = Vec::with_capacity(n + m);
                for line in &old_lines {
                    ops.push(Op::Delete(line));
                }
                for line in &new_lines {
                    ops.push(Op::Insert(line));
                }
                ops
            } else {
                let mut lcs = vec![0u32; (n + 1) * (m + 1)];
                for i in (0..n).rev() {
                    for j in (0..m).rev() {
                        lcs[i * (m + 1) + j] = if old_lines[i] == new_lines[j] {
                            lcs[(i + 1) * (m + 1) + (j + 1)] + 1
                        } else {
                            lcs[(i + 1) * (m + 1) + j].max(lcs[i * (m + 1) + (j + 1)])
                        };
                    }
                }
                let mut ops = Vec::new();
                let mut i = 0;
                let mut j = 0;
                while i < n && j < m {
                    if old_lines[i] == new_lines[j] {
                        ops.push(Op::Equal(old_lines[i]));
                        i += 1;
                        j += 1;
                    } else if lcs[(i + 1) * (m + 1) + j] >= lcs[i * (m + 1) + (j + 1)] {
                        ops.push(Op::Delete(old_lines[i]));
                        i += 1;
                    } else {
                        ops.push(Op::Insert(new_lines[j]));
                        j += 1;
                    }
                }
                while i < n {
                    ops.push(Op::Delete(old_lines[i]));
                    i += 1;
                }
                while j < m {
                    ops.push(Op::Insert(new_lines[j]));
                    j += 1;
                }
                ops
            }
        };
        let mut patch = String::new();
        let left_header = if old_lines.is_empty() {
            "-0,0".to_string()
        } else {
            format!("-1,{}", old_lines.len())
        };
        let right_header = if new_lines.is_empty() {
            "+0,0".to_string()
        } else {
            format!("+1,{}", new_lines.len())
        };
        patch.push_str(&format!("@@ {left_header} {right_header} @@\n"));
        for op in ops {
            if patch.len() >= PATCH_MAX_BYTES {
                break;
            }
            match op {
                Op::Equal(line) => {
                    patch.push(' ');
                    patch.push_str(line);
                    patch.push('\n');
                }
                Op::Delete(line) => {
                    patch.push('-');
                    patch.push_str(line);
                    patch.push('\n');
                }
                Op::Insert(line) => {
                    patch.push('+');
                    patch.push_str(line);
                    patch.push('\n');
                }
            }
        }
        if patch.len() > PATCH_MAX_BYTES {
            let mut boundary = PATCH_MAX_BYTES;
            while boundary > 0 && !patch.is_char_boundary(boundary) {
                boundary -= 1;
            }
            patch.truncate(boundary);
        }
        patch
    }

    pub fn search_sync(
        &self,
        rev: &str,
        query: &str,
        path_prefix: Option<&str>,
        is_regex: bool,
        limit: usize,
    ) -> Result<SearchResponse> {
        if query.is_empty() {
            return Err(Self::invalid_request("search query must not be empty"));
        }
        let regex = if is_regex {
            Some(
                regex::Regex::new(query)
                    .map_err(|e| Self::invalid_request(format!("invalid regex `{query}`: {e}")))?,
            )
        } else {
            None
        };
        let limit = limit.clamp(1, SEARCH_MAX_LIMIT);
        let commit = self.resolve_rev_to_commit(rev)?;
        let prefix_path = match path_prefix {
            Some(prefix) if !prefix.trim().is_empty() => Some(
                RepoPathBuf::from_relative_path(Path::new(prefix.trim())).map_err(|e| {
                    Self::invalid_request(format!("invalid path prefix `{prefix}`: {e}"))
                })?,
            ),
            _ => None,
        };

        let mut matches = Vec::new();
        let mut truncated = false;
        let everything = EverythingMatcher;
        let mut stream = commit.tree().entries_matching(&everything);
        'entries: while let Some((path, value)) = pollster::block_on(stream.next()) {
            let value = value.map_err(|e| anyhow!("read tree entry: {e}"))?;
            if let Some(prefix) = &prefix_path {
                if !path.starts_with(prefix) {
                    continue;
                }
            }
            let Ok(Some(TreeValue::File { id, .. })) = value.into_resolved() else {
                continue;
            };
            let bytes = self
                .get_object_sync("file", id.as_bytes())
                .with_context(|| format!("read file {}", id.hex()))?;
            if bytes.len() > SEARCH_MAX_FILE_BYTES || bytes.contains(&0) {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            let path_string = path.as_internal_file_string().to_string();
            for (index, line) in text.lines().enumerate() {
                let matched = match &regex {
                    Some(regex) => regex.is_match(line),
                    None => line.contains(query),
                };
                if !matched {
                    continue;
                }
                if matches.len() >= limit {
                    truncated = true;
                    break 'entries;
                }
                matches.push(SearchMatch {
                    path: path_string.clone(),
                    line_number: index + 1,
                    line: line.to_string(),
                });
            }
        }
        Ok(SearchResponse {
            commit_id: commit.id().hex(),
            query: query.to_string(),
            matches,
            truncated,
        })
    }

    fn workspace_summary_for_shard(shard: &WorkspaceShard) -> WorkspaceSummary {
        WorkspaceSummary {
            name: shard.name.clone(),
            commit_id: shard.commit_id.clone(),
            change_id: shard.change_id.clone(),
            base_commit_id: if shard.base_commit_id.is_empty() {
                None
            } else {
                Some(shard.base_commit_id.clone())
            },
            shard_version: Some(shard.shard_version),
            description: shard.description.clone(),
            sparse_paths: shard.sparse_paths.clone(),
            has_conflict: shard.has_conflict,
            sharded: true,
            updated_at: Some(shard.updated_at),
        }
    }

    pub fn list_workspaces_sync(&self) -> Result<ListWorkspacesResponse> {
        let head_repo = self.load_head_repo()?;
        let mut summaries: BTreeMap<String, WorkspaceSummary> = BTreeMap::new();
        for (name, id) in head_repo.view().wc_commit_ids() {
            let commit = self
                .store
                .get_commit(id)
                .map_err(|e| anyhow!("read commit {}: {e}", id.hex()))?;
            summaries.insert(
                name.as_str().to_string(),
                WorkspaceSummary {
                    name: name.as_str().to_string(),
                    commit_id: id.hex(),
                    change_id: commit.change_id().hex(),
                    base_commit_id: None,
                    shard_version: None,
                    description: commit.description().to_string(),
                    sparse_paths: Vec::new(),
                    has_conflict: commit.has_conflict(),
                    sharded: false,
                    updated_at: None,
                },
            );
        }
        for (name, shard) in self.all_workspace_shards()? {
            summaries.insert(name, Self::workspace_summary_for_shard(&shard));
        }
        Ok(ListWorkspacesResponse {
            workspaces: summaries.into_values().collect(),
        })
    }

    pub fn get_workspace_sync(&self, name: &str) -> Result<WorkspaceSummary> {
        let response = self.list_workspaces_sync()?;
        response
            .workspaces
            .into_iter()
            .find(|workspace| workspace.name == name)
            .ok_or_else(|| anyhow::Error::new(NotFound(format!("workspace `{name}` not found"))))
    }

    pub fn list_bookmarks_sync(&self) -> Result<ListBookmarksResponse> {
        let head_repo = self.load_head_repo()?;
        let mut bookmarks = Vec::new();
        for (name, target) in head_repo.view().local_bookmarks() {
            if !target.is_present() {
                continue;
            }
            let mut commit_ids: Vec<String> = target.present_adds().map(|id| id.hex()).collect();
            commit_ids.sort();
            commit_ids.dedup();
            bookmarks.push(jj_tandem_protocol::forge::BookmarkSummary {
                name: name.as_str().to_string(),
                commit_ids,
                is_conflicted: !target.is_resolved(),
            });
        }
        Ok(ListBookmarksResponse { bookmarks })
    }

    // ─── Server-executed workspace intents ────────────────────────────────────

    pub fn snapshot_workspace_sync(
        &self,
        workspace: &str,
        req: &SnapshotRequest,
        authority: &PublishAuthority,
    ) -> Result<SnapshotResponse> {
        Self::validate_workspace(workspace)?;
        Self::ensure_workspace_authority(authority, workspace)?;
        if let Some(sparse_paths) = &req.sparse_paths {
            Self::validate_sparse_paths(sparse_paths)?;
        }
        let lock = self.workspace_lock_arc(workspace)?;
        let _guard = lock.lock().map_err(|e| anyhow!("workspace lock: {e}"))?;
        let current = self.check_expected_shard_version(workspace, req.expected_version)?;
        Self::validate_sparse_paths(
            &current
                .as_ref()
                .map(|shard| shard.sparse_paths.clone())
                .unwrap_or_default(),
        )?;

        let signature = self.default_signature();
        let (
            base_commit,
            parent_ids,
            change_id,
            description,
            author,
            committer,
            base_commit_id,
            sparse_paths,
        ) = if let Some(shard) = &current {
            let commit = self.commit_by_hex(&shard.commit_id)?;
            let description = req
                .description
                .clone()
                .unwrap_or_else(|| commit.description().to_string());
            let sparse_paths = req
                .sparse_paths
                .clone()
                .unwrap_or_else(|| shard.sparse_paths.clone());
            let base_commit_id = shard.base_commit_id.clone();
            (
                commit.clone(),
                commit.parent_ids().to_vec(),
                commit.change_id().clone(),
                description,
                commit.author().clone(),
                signature,
                base_commit_id,
                sparse_paths,
            )
        } else {
            let base = match req.base_rev.as_deref().map(str::trim) {
                Some(rev) if !rev.is_empty() => self.resolve_rev_to_commit(rev)?,
                _ => self.initial_base_commit()?,
            };
            let base_commit_id = base.id().hex();
            let parent_ids = vec![base.id().clone()];
            let description = req.description.clone().unwrap_or_default();
            let change_id = self.new_change_id();
            let sparse_paths = req.sparse_paths.clone().unwrap_or_default();
            (
                base,
                parent_ids,
                change_id,
                description,
                signature.clone(),
                signature,
                base_commit_id,
                sparse_paths,
            )
        };

        let tree = self.build_tree_with_changes(base_commit.tree(), &req.changes)?;
        let commit =
            self.write_backend_commit(parent_ids, tree, change_id, description, author, committer)?;
        self.persist_workspace_commit(
            workspace,
            &commit,
            base_commit_id,
            sparse_paths,
            req.expected_version,
        )
    }

    pub fn new_workspace_commit_sync(
        &self,
        workspace: &str,
        req: &NewCommitRequest,
        authority: &PublishAuthority,
    ) -> Result<SnapshotResponse> {
        Self::validate_workspace(workspace)?;
        Self::ensure_workspace_authority(authority, workspace)?;
        let lock = self.workspace_lock_arc(workspace)?;
        let _guard = lock.lock().map_err(|e| anyhow!("workspace lock: {e}"))?;
        self.check_expected_shard_version(workspace, req.expected_version)?;

        let (source_commit, base_commit_id, sparse_paths) =
            self.resolve_workspace_source(workspace)?;
        let signature = self.default_signature();
        let (parent_ids, tree, base_commit_id) = if let Some(parent_revs) = &req.parents {
            let mut parent_commits = Vec::new();
            for rev in parent_revs {
                parent_commits.push(self.resolve_rev_to_commit(rev)?);
            }
            if parent_commits.is_empty() {
                let parents = vec![source_commit.id().clone()];
                let base_id = base_commit_id.clone();
                (parents, source_commit.tree(), base_id)
            } else {
                let parent_ids = parent_commits
                    .iter()
                    .map(|commit| commit.id().clone())
                    .collect::<Vec<_>>();
                let tree = if parent_commits.len() == 1 {
                    parent_commits[0].tree()
                } else {
                    let head_repo = self.load_head_repo()?;
                    pollster::block_on(jj_lib::rewrite::merge_commit_trees(
                        head_repo.as_ref(),
                        &parent_commits,
                    ))
                    .unwrap_or_else(|_| parent_commits[0].tree())
                };
                let base_id = if self.current_workspace_shard(workspace)?.is_some() {
                    base_commit_id.clone()
                } else {
                    parent_ids[0].hex()
                };
                (parent_ids, tree, base_id)
            }
        } else {
            let parents = vec![source_commit.id().clone()];
            (parents, source_commit.tree(), base_commit_id.clone())
        };
        let description = req.description.clone().unwrap_or_default();
        let change_id = self.new_change_id();
        let commit = self.write_backend_commit(
            parent_ids,
            tree,
            change_id,
            description,
            signature.clone(),
            signature,
        )?;
        self.persist_workspace_commit(
            workspace,
            &commit,
            base_commit_id,
            sparse_paths,
            req.expected_version,
        )
    }

    pub fn describe_workspace_sync(
        &self,
        workspace: &str,
        req: &DescribeRequest,
        authority: &PublishAuthority,
    ) -> Result<SnapshotResponse> {
        Self::validate_workspace(workspace)?;
        Self::ensure_workspace_authority(authority, workspace)?;
        let lock = self.workspace_lock_arc(workspace)?;
        let _guard = lock.lock().map_err(|e| anyhow!("workspace lock: {e}"))?;
        self.check_expected_shard_version(workspace, req.expected_version)?;
        let (source_commit, base_commit_id, sparse_paths) =
            self.resolve_workspace_source(workspace)?;
        let signature = self.default_signature();
        let commit = self.write_backend_commit(
            source_commit.parent_ids().to_vec(),
            source_commit.tree(),
            source_commit.change_id().clone(),
            req.description.clone(),
            source_commit.author().clone(),
            signature,
        )?;
        self.persist_workspace_commit(
            workspace,
            &commit,
            base_commit_id,
            sparse_paths,
            req.expected_version,
        )
    }

    /// Fold the workspace's current commit into its parent. The resulting
    /// workspace commit keeps the current commit's tree (which already contains
    /// the parent's tree plus this commit's changes), takes the parent's
    /// parents, preserves the current change id, and uses the requested or
    /// combined description.
    pub fn squash_workspace_sync(
        &self,
        workspace: &str,
        req: &SquashRequest,
        authority: &PublishAuthority,
    ) -> Result<SnapshotResponse> {
        Self::validate_workspace(workspace)?;
        Self::ensure_workspace_authority(authority, workspace)?;
        let lock = self.workspace_lock_arc(workspace)?;
        let _guard = lock.lock().map_err(|e| anyhow!("workspace lock: {e}"))?;
        self.check_expected_shard_version(workspace, req.expected_version)?;
        let (source_commit, base_commit_id, sparse_paths) =
            self.resolve_workspace_source(workspace)?;
        let parent_id = source_commit
            .parent_ids()
            .first()
            .cloned()
            .ok_or_else(|| Self::invalid_request("cannot squash a commit with no parent"))?;
        let parent_commit = self
            .store
            .get_commit(&parent_id)
            .map_err(|e| anyhow!("read parent commit {}: {e}", parent_id.hex()))?;
        let grandparent_ids = if parent_commit.parent_ids().is_empty() {
            vec![parent_commit.id().clone()]
        } else {
            parent_commit.parent_ids().to_vec()
        };
        let description = match &req.description {
            Some(description) => description.clone(),
            None => {
                let parent_description = parent_commit.description().trim_end();
                let current_description = source_commit.description().trim_end();
                if parent_description.is_empty() {
                    current_description.to_string()
                } else if current_description.is_empty()
                    || current_description == parent_description
                {
                    parent_description.to_string()
                } else {
                    format!("{parent_description}\n\n{current_description}")
                }
            }
        };
        let signature = self.default_signature();
        let commit = self.write_backend_commit(
            grandparent_ids,
            source_commit.tree(),
            source_commit.change_id().clone(),
            description,
            source_commit.author().clone(),
            signature,
        )?;
        self.persist_workspace_commit(
            workspace,
            &commit,
            base_commit_id,
            sparse_paths,
            req.expected_version,
        )
    }

    pub fn rebase_workspace_sync(
        &self,
        workspace: &str,
        req: &RebaseRequest,
        authority: &PublishAuthority,
    ) -> Result<SnapshotResponse> {
        Self::validate_workspace(workspace)?;
        Self::ensure_workspace_authority(authority, workspace)?;
        let lock = self.workspace_lock_arc(workspace)?;
        let _guard = lock.lock().map_err(|e| anyhow!("workspace lock: {e}"))?;
        self.check_expected_shard_version(workspace, req.expected_version)?;
        let destination = self.resolve_rev_to_commit(&req.destination)?;
        let (source_commit, base_commit_id, sparse_paths) =
            self.resolve_workspace_source(workspace)?;
        let source_base_tree = match source_commit.parent_ids().first() {
            Some(parent_id) => self
                .store
                .get_commit(parent_id)
                .map_err(|e| anyhow!("read parent commit {}: {e}", parent_id.hex()))?
                .tree(),
            None => self.empty_tree(),
        };
        let new_tree =
            self.merge_trees_three_way(destination.tree(), source_base_tree, source_commit.tree())?;
        let signature = self.default_signature();
        let commit = self.write_backend_commit(
            vec![destination.id().clone()],
            new_tree,
            source_commit.change_id().clone(),
            source_commit.description().to_string(),
            source_commit.author().clone(),
            signature,
        )?;
        self.persist_workspace_commit(
            workspace,
            &commit,
            base_commit_id,
            sparse_paths,
            req.expected_version,
        )
    }

    // ─── Global intents ───────────────────────────────────────────────────────

    fn validate_bookmark_name(name: &str) -> Result<()> {
        if name.is_empty() || name.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(Self::invalid_request(format!(
                "invalid bookmark name `{name}`"
            )));
        }
        Ok(())
    }

    fn stage_reachable_tree_objects(
        &self,
        tree_ids: &Merge<TreeId>,
        seen: &mut HashSet<(u8, Vec<u8>)>,
    ) -> Result<()> {
        let backend = self.store.backend();
        let mut trees: Vec<TreeId> = tree_ids.iter().cloned().collect();
        while let Some(tree_id) = trees.pop() {
            if !seen.insert((1, tree_id.as_bytes().to_vec())) {
                continue;
            }
            self.stage_object_for_publish("tree", tree_id.as_bytes())?;
            let tree = pollster::block_on(backend.read_tree(RepoPath::root(), &tree_id))
                .map_err(|e| anyhow!("read tree {}: {e}", tree_id.hex()))?;
            for entry in tree.entries() {
                match entry.value() {
                    TreeValue::Tree(child) => trees.push(child.clone()),
                    TreeValue::File { id, .. } => {
                        if seen.insert((2, id.as_bytes().to_vec())) {
                            self.stage_object_for_publish("file", id.as_bytes())?;
                        }
                    }
                    TreeValue::Symlink(id) => {
                        if seen.insert((3, id.as_bytes().to_vec())) {
                            self.stage_object_for_publish("symlink", id.as_bytes())?;
                        }
                    }
                    TreeValue::GitSubmodule(_) => {}
                }
            }
        }
        Ok(())
    }

    fn stage_object_for_publish(&self, kind: &str, id: &[u8]) -> Result<()> {
        let record_kind = match kind {
            "file" => wal::RecordKind::File,
            "tree" => wal::RecordKind::Tree,
            "commit" => wal::RecordKind::Commit,
            "symlink" => wal::RecordKind::Symlink,
            other => bail!("unknown object kind for staging: {other}"),
        };
        let data = self
            .get_object_sync(kind, id)
            .with_context(|| format!("read {kind} object for WAL staging"))?;
        self.pending_blobs
            .lock()
            .map_err(|e| anyhow!("pending blobs lock: {e}"))?
            .stage(wal::WalRecord {
                kind: record_kind,
                id: id.to_vec(),
                data,
            })
            .context("stage object for WAL")?;
        Ok(())
    }

    fn stage_commit_ancestry_until_known(
        &self,
        head: &Commit,
        known_repo: &ReadonlyRepo,
    ) -> Result<()> {
        let root_id = self.store.root_commit_id().clone();
        let mut pending = vec![head.id().clone()];
        let mut seen_commits: HashSet<Vec<u8>> = HashSet::new();
        let mut seen_objects: HashSet<(u8, Vec<u8>)> = HashSet::new();
        while let Some(commit_id) = pending.pop() {
            if commit_id == root_id || !seen_commits.insert(commit_id.as_bytes().to_vec()) {
                continue;
            }
            let known = pollster::block_on(known_repo.index().has_id(&commit_id))
                .map_err(|e| anyhow!("check index for commit {}: {e}", commit_id.hex()))?;
            if known {
                continue;
            }
            let commit = self
                .store
                .get_commit(&commit_id)
                .map_err(|e| anyhow!("read commit {} for staging: {e}", commit_id.hex()))?;
            if seen_objects.insert((0, commit_id.as_bytes().to_vec())) {
                self.stage_object_for_publish("commit", commit_id.as_bytes())?;
            }
            self.stage_reachable_tree_objects(commit.tree_ids(), &mut seen_objects)?;
            for parent in commit.parent_ids() {
                pending.push(parent.clone());
            }
        }
        Ok(())
    }

    fn publish_transaction_sync(&self, tx: Transaction, description: &str) -> Result<u64> {
        let unpublished = pollster::block_on(tx.write(description.to_string()))
            .map_err(|e| anyhow!("write transaction: {e}"))?;
        let new_op_id = unpublished.operation().id().clone();
        let new_hex = new_op_id.hex();
        let metadata = super::Repository::read_heads_metadata(self)?;
        let next_version = metadata
            .version
            .checked_add(1)
            .context("heads version exhausted")?;
        let next_workspace_heads = metadata.workspace_heads.clone();
        let old_op_ids = unpublished.operation().parent_ids().to_vec();
        let prospective_heads = self.prospective_op_heads(&old_op_ids, &new_op_id)?;

        let pending_publish = self
            .write_publish_wal_entry(&new_hex)
            .context("write WAL entry before acknowledging forge intent")?;
        if !self.publish_index(next_version, &prospective_heads, &next_workspace_heads)? {
            self.index_conflict_result(metadata)?;
            return Err(anyhow!(
                "bucket index changed concurrently while publishing forge intent; retry"
            ));
        }
        if let Some(publish) = pending_publish {
            publish.mark_index_committed()?;
        }

        pollster::block_on(unpublished.publish())
            .map_err(|e| anyhow!("publish transaction operation: {e}"))?;

        let reconciled = match self.reconcile_jj_op_heads(&next_workspace_heads, Some(&new_op_id)) {
            Ok(heads) => heads,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "could not reconcile heads after forge intent; acknowledging published set"
                );
                self.read_jj_op_heads()?
            }
        };
        let next_metadata = HeadsMetadata {
            version: next_version,
            workspace_heads: next_workspace_heads.clone(),
        };
        self.write_heads_metadata(&next_metadata)?;
        if reconciled != prospective_heads {
            let _ = self.publish_derived_heads(
                next_version,
                &reconciled,
                &prospective_heads,
                &next_workspace_heads,
            );
        }
        self.notify_watchers(next_version);
        Ok(next_version)
    }

    pub fn set_bookmark_sync(
        &self,
        name: &str,
        rev: &str,
        authority: &PublishAuthority,
    ) -> Result<()> {
        Self::validate_bookmark_name(name)?;
        Self::ensure_bookmark_authority(authority, name)?;
        let _guard = self.acquire_lock("set_bookmark")?;
        let head_repo = self.load_head_repo()?;
        let target_commit = self.resolve_rev_to_commit(rev)?;
        self.stage_commit_ancestry_until_known(&target_commit, head_repo.as_ref())?;
        let mut tx = head_repo.start_transaction();
        {
            let repo_mut = tx.repo_mut();
            pollster::block_on(repo_mut.add_head(&target_commit))
                .map_err(|e| anyhow!("index bookmark target commit: {e}"))?;
            repo_mut.set_local_bookmark_target(
                RefName::new(name),
                RefTarget::normal(target_commit.id().clone()),
            );
        }
        self.publish_transaction_sync(tx, &format!("set bookmark {name}"))?;
        Ok(())
    }

    pub fn delete_bookmark_sync(&self, name: &str, authority: &PublishAuthority) -> Result<()> {
        Self::validate_bookmark_name(name)?;
        Self::ensure_bookmark_authority(authority, name)?;
        let _guard = self.acquire_lock("delete_bookmark")?;
        let head_repo = self.load_head_repo()?;
        let existing = head_repo
            .view()
            .local_bookmarks()
            .find(|(bookmark, _)| bookmark.as_str() == name)
            .map(|(_, target)| target.clone());
        if !existing.as_ref().is_some_and(RefTarget::is_present) {
            return Err(anyhow::Error::new(NotFound(format!(
                "bookmark `{name}` not found"
            ))));
        }
        let mut tx = head_repo.start_transaction();
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new(name), RefTarget::absent());
        self.publish_transaction_sync(tx, &format!("delete bookmark {name}"))?;
        Ok(())
    }

    fn conflicted_paths_in_tree(&self, tree: &MergedTree) -> Result<Vec<String>> {
        let mut paths: Vec<String> = pollster::block_on(async {
            let mut stream = tree.conflicts();
            let mut paths = Vec::new();
            while let Some((path, value)) = stream.next().await {
                if let Err(err) = value {
                    return Err(anyhow!("read conflict path: {err}"));
                }
                paths.push(path.as_internal_file_string().to_string());
            }
            Ok::<_, anyhow::Error>(paths)
        })?;
        paths.sort();
        paths.dedup();
        Ok(paths)
    }

    pub fn land_sync(
        &self,
        req: LandRequest,
        authority: &PublishAuthority,
    ) -> Result<LandResponse> {
        let target_bookmark = req
            .target_bookmark
            .as_deref()
            .filter(|name| !name.is_empty())
            .unwrap_or("main");
        Self::validate_bookmark_name(target_bookmark)?;
        Self::ensure_bookmark_authority(authority, target_bookmark)?;
        let _guard = self.acquire_lock("land")?;
        let head_repo = self.load_head_repo()?;
        let source_commit = self.resolve_rev_to_commit(&req.source)?;

        let previous_target = head_repo
            .view()
            .local_bookmarks()
            .find(|(name, _)| name.as_str() == target_bookmark)
            .map(|(_, target)| target.clone())
            .filter(RefTarget::is_present);
        let previous_commit_id = previous_target
            .as_ref()
            .and_then(|target| {
                target
                    .as_normal()
                    .cloned()
                    .or_else(|| target.present_adds().next().cloned())
            })
            .map(|id: CommitId| id.hex());
        let previous_commit = match previous_commit_id.as_deref() {
            Some(hex) => Some(self.commit_by_hex(hex)?),
            None => None,
        };

        let signature = self.default_signature();
        let landed_commit = match &previous_commit {
            None => match req.message.as_deref() {
                Some(message) => self.write_backend_commit(
                    source_commit.parent_ids().to_vec(),
                    source_commit.tree(),
                    source_commit.change_id().clone(),
                    message.to_string(),
                    source_commit.author().clone(),
                    signature,
                )?,
                None => source_commit.clone(),
            },
            Some(target_commit) => {
                if source_commit.parent_ids() == [target_commit.id().clone()]
                    && req.message.is_none()
                {
                    source_commit.clone()
                } else {
                    let source_base_tree = match source_commit.parent_ids().first() {
                        Some(parent_id) => self
                            .store
                            .get_commit(parent_id)
                            .map_err(|e| anyhow!("read source parent {}: {e}", parent_id.hex()))?
                            .tree(),
                        None => self.empty_tree(),
                    };
                    let new_tree = self.merge_trees_three_way(
                        target_commit.tree(),
                        source_base_tree,
                        source_commit.tree(),
                    )?;
                    let description = req
                        .message
                        .clone()
                        .unwrap_or_else(|| source_commit.description().to_string());
                    self.write_backend_commit(
                        vec![target_commit.id().clone()],
                        new_tree,
                        source_commit.change_id().clone(),
                        description,
                        source_commit.author().clone(),
                        signature,
                    )?
                }
            }
        };

        let conflicted_paths = self.conflicted_paths_in_tree(&landed_commit.tree())?;
        let allow_conflicts = req.allow_conflicts.unwrap_or(false);
        if !conflicted_paths.is_empty() && !allow_conflicts {
            return Err(anyhow::Error::new(LandConflict {
                message: format!(
                    "landing {} onto {target_bookmark} produced {} conflict(s)",
                    req.source,
                    conflicted_paths.len()
                ),
                conflicted_paths,
            }));
        }

        self.stage_commit_ancestry_until_known(&landed_commit, head_repo.as_ref())?;
        let mut tx = head_repo.start_transaction();
        {
            let repo_mut = tx.repo_mut();
            pollster::block_on(repo_mut.add_head(&landed_commit))
                .map_err(|e| anyhow!("index landed commit: {e}"))?;
            repo_mut.set_local_bookmark_target(
                RefName::new(target_bookmark),
                RefTarget::normal(landed_commit.id().clone()),
            );
        }
        let head_version =
            self.publish_transaction_sync(tx, &format!("land onto {target_bookmark}"))?;
        let has_conflict = !conflicted_paths.is_empty();
        let response = LandResponse {
            landed_commit_id: landed_commit.id().hex(),
            change_id: landed_commit.change_id().hex(),
            target_bookmark: target_bookmark.to_string(),
            previous_commit_id,
            head_version,
            has_conflict,
            conflicted_paths,
        };
        let _ = self.forge_events.send(ForgeEvent::RepoLanded {
            target_bookmark: response.target_bookmark.clone(),
            landed_commit_id: response.landed_commit_id.clone(),
            change_id: response.change_id.clone(),
            head_version: response.head_version,
        });
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jj_lib::settings::UserSettings;
    use std::fs;

    struct TestTempDir {
        path: PathBuf,
    }

    impl TestTempDir {
        fn new(label: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "tandem-forge-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn test_settings() -> UserSettings {
        UserSettings::from_config_and_home_dir(jj_lib::config::StackedConfig::with_defaults(), None)
            .expect("test settings")
    }

    fn bucket_spec(root: &Path) -> String {
        let bucket = root.join("bucket");
        fs::create_dir_all(&bucket).expect("create bucket dir");
        bucket.to_string_lossy().into_owned()
    }

    fn open_repo(settings: &UserSettings, repo_dir: PathBuf, spec: &str) -> Repository {
        Repository::new(settings, repo_dir, Some(spec)).expect("open repository")
    }

    fn upsert(path: &str, bytes: &[u8]) -> FileChange {
        FileChange {
            path: path.to_string(),
            action: FileChangeAction::Upsert,
            content_base64: Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
            file_id: None,
            executable: Some(false),
            symlink_target: None,
        }
    }

    fn upsert_executable(path: &str, bytes: &[u8], executable: bool) -> FileChange {
        FileChange {
            path: path.to_string(),
            action: FileChangeAction::Upsert,
            content_base64: Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
            file_id: None,
            executable: Some(executable),
            symlink_target: None,
        }
    }

    fn delete(path: &str) -> FileChange {
        FileChange {
            path: path.to_string(),
            action: FileChangeAction::Delete,
            content_base64: None,
            file_id: None,
            executable: None,
            symlink_target: None,
        }
    }

    fn symlink(path: &str, target: &str) -> FileChange {
        FileChange {
            path: path.to_string(),
            action: FileChangeAction::Symlink,
            content_base64: None,
            file_id: None,
            executable: None,
            symlink_target: Some(target.to_string()),
        }
    }

    fn snapshot_request(
        expected_version: Option<u64>,
        description: Option<&str>,
        changes: Vec<FileChange>,
    ) -> SnapshotRequest {
        SnapshotRequest {
            expected_version,
            base_rev: None,
            description: description.map(str::to_string),
            sparse_paths: None,
            changes,
        }
    }

    #[test]
    fn concurrent_sharded_snapshots_do_not_touch_global_heads_version() {
        let settings = test_settings();
        let root = TestTempDir::new("concurrent");
        let spec = bucket_spec(root.path());
        let repo = Arc::new(open_repo(&settings, root.path().join("repo"), &spec));
        let before_version = repo.get_heads_sync().expect("heads before").version;

        let handles: Vec<_> = (0..4)
            .map(|index| {
                let repo = Arc::clone(&repo);
                std::thread::spawn(move || {
                    let workspace = format!("ws-{index}");
                    let authority = PublishAuthority::Workspace(workspace.clone());
                    let first_bytes = format!("hello from {index}\n").into_bytes();
                    let first = repo
                        .snapshot_workspace_sync(
                            &workspace,
                            &snapshot_request(
                                Some(0),
                                Some("first snapshot"),
                                vec![upsert("file.txt", &first_bytes)],
                            ),
                            &authority,
                        )
                        .expect("first snapshot");
                    assert_eq!(first.shard_version, 1);
                    assert_eq!(first.workspace, workspace);

                    let second_bytes = format!("second from {index}\n").into_bytes();
                    let second = repo
                        .snapshot_workspace_sync(
                            &workspace,
                            &snapshot_request(
                                Some(1),
                                None,
                                vec![upsert("second.txt", &second_bytes)],
                            ),
                            &authority,
                        )
                        .expect("second snapshot");
                    assert_eq!(second.shard_version, 2);
                    assert_eq!(second.base_commit_id, first.base_commit_id);
                    let (_, _, _, read) = repo
                        .read_file_sync(&format!("workspace:{workspace}"), "file.txt")
                        .expect("read preserved file");
                    assert_eq!(read, first_bytes);
                    let (_, _, _, read_second) = repo
                        .read_file_sync(&format!("workspace:{workspace}"), "second.txt")
                        .expect("read second file");
                    assert_eq!(read_second, second_bytes);
                    workspace
                })
            })
            .collect();

        let workspaces: Vec<String> = handles
            .into_iter()
            .map(|handle| handle.join().expect("snapshot thread"))
            .collect();
        let after_version = repo.get_heads_sync().expect("heads after").version;
        assert_eq!(
            before_version, after_version,
            "per-workspace shards must not move the global heads version"
        );
        for workspace in workspaces {
            let summary = repo
                .get_workspace_sync(&workspace)
                .expect("workspace summary");
            assert!(summary.sharded);
            assert_eq!(summary.shard_version, Some(2));
        }
    }

    #[test]
    fn derived_head_conflict_does_not_authorize_overwriting_an_unseen_head() {
        let settings = test_settings();
        let root = TestTempDir::new("derived-conflict");
        let spec = bucket_spec(root.path());
        let first = open_repo(&settings, root.path().join("first"), &spec);
        let admin = PublishAuthority::Admin;
        let snap = first
            .snapshot_workspace_sync(
                "ws",
                &snapshot_request(Some(0), None, vec![upsert("file", b"saved")]),
                &admin,
            )
            .unwrap();
        let stale = open_repo(&settings, root.path().join("stale"), &spec);
        let heads = stale.read_jj_op_heads().unwrap();
        first
            .set_bookmark_sync("first", &snap.commit_id, &admin)
            .unwrap();
        stale.publish_derived_heads(0, &heads, &heads, &BTreeMap::new());
        assert!(stale
            .set_bookmark_sync("second", &snap.commit_id, &admin)
            .is_err());
        assert_eq!(stale.read_file_sync("first", "file").unwrap().3, b"saved");
    }

    #[test]
    fn failed_index_adoption_cannot_authorize_the_next_publish() {
        let settings = test_settings();
        let root = TestTempDir::new("index-adoption");
        let spec = bucket_spec(root.path());
        let first = open_repo(&settings, root.path().join("first"), &spec);
        let admin = PublishAuthority::Admin;
        let snap = first
            .snapshot_workspace_sync(
                "ws",
                &snapshot_request(Some(0), None, vec![upsert("file", b"saved")]),
                &admin,
            )
            .unwrap();
        let stale = open_repo(&settings, root.path().join("stale"), &spec);
        first
            .set_bookmark_sync("first", &snap.commit_id, &admin)
            .unwrap();
        let key = wal::wal_key(&first.read_jj_op_heads().unwrap()[0]);
        let original = first.bucket.get(&key).unwrap().unwrap();
        first.bucket.delete(&key).unwrap();
        let retry = || stale.set_bookmark_sync("second", &snap.commit_id, &admin);
        assert!(retry().is_err());
        assert!(
            retry().is_err(),
            "never CAS using an unadopted index's etag"
        );
        first.bucket.put_immutable(&key, &original).unwrap();
        assert!(retry().is_err());
        retry().unwrap();
        let cold = open_repo(&settings, root.path().join("cold"), &spec);
        for rev in ["first", "second"] {
            assert_eq!(cold.read_file_sync(rev, "file").unwrap().3, b"saved");
        }
    }

    #[test]
    fn stale_warm_repo_can_cross_a_compacted_wal_gap() {
        let settings = test_settings();
        let root = TestTempDir::new("warm-gap");
        let spec = bucket_spec(root.path());
        let writer = open_repo(&settings, root.path().join("writer"), &spec);
        let cache = root.path().join("stale");
        drop(open_repo(&settings, cache.clone(), &spec));
        let admin = PublishAuthority::Admin;
        let snap = writer
            .snapshot_workspace_sync(
                "ws",
                &snapshot_request(Some(0), None, vec![upsert("file", b"saved")]),
                &admin,
            )
            .unwrap();
        for name in ["first", "second"] {
            writer
                .set_bookmark_sync(name, &snap.commit_id, &admin)
                .unwrap();
        }
        writer.compact_sync(true).unwrap();
        writer
            .set_bookmark_sync("third", &snap.commit_id, &admin)
            .unwrap();
        let warm = open_repo(&settings, cache, &spec);
        assert_eq!(
            warm.read_jj_op_heads().unwrap(),
            writer.read_jj_op_heads().unwrap()
        );
        assert_eq!(warm.storage_stats_sync().unwrap().replayed_entries, 1);
        assert_eq!(warm.read_file_sync("third", "file").unwrap().3, b"saved");
    }

    #[test]
    fn exhausted_shard_version_does_not_wrap_or_panic() {
        let root = TestTempDir::new("shard-version");
        let spec = bucket_spec(root.path());
        let repo = open_repo(&test_settings(), root.path().join("first"), &spec);
        let save = || {
            repo.snapshot_workspace_sync(
                "ws",
                &snapshot_request(None, None, vec![upsert("file", b"saved")]),
                &PublishAuthority::Admin,
            )
        };
        save().unwrap();
        repo.workspace_shards
            .lock()
            .unwrap()
            .get_mut("ws")
            .unwrap()
            .shard_version = u64::MAX;
        assert!(save()
            .unwrap_err()
            .to_string()
            .contains("version exhausted"));
    }

    #[test]
    fn exhausted_heads_version_does_not_wrap_or_panic() {
        let root = TestTempDir::new("heads-version");
        let spec = bucket_spec(root.path());
        let repo = open_repo(&test_settings(), root.path().join("first"), &spec);
        let admin = PublishAuthority::Admin;
        let snap = repo
            .snapshot_workspace_sync(
                "ws",
                &snapshot_request(Some(0), None, vec![upsert("file", b"saved")]),
                &admin,
            )
            .unwrap();
        let mut metadata = repo.read_heads_metadata().unwrap();
        metadata.version = u64::MAX;
        repo.write_heads_metadata(&metadata).unwrap();
        let head = from_hex(&repo.read_jj_op_heads().unwrap()[0]).unwrap();
        let err = repo
            .update_op_heads_sync(Vec::new(), head, u64::MAX, None, &admin)
            .err()
            .unwrap();
        assert!(err.to_string().contains("version exhausted"));
        let err = repo
            .set_bookmark_sync("main", &snap.commit_id, &admin)
            .unwrap_err();
        assert!(err.to_string().contains("version exhausted"));
    }

    #[test]
    fn stale_shard_writer_cannot_borrow_the_winners_etag() {
        let settings = test_settings();
        let root = TestTempDir::new("shard-cas");
        let spec = bucket_spec(root.path());
        let first = open_repo(&settings, root.path().join("first"), &spec);
        let stale = open_repo(&settings, root.path().join("stale"), &spec);
        let snapshot = |repo: &Repository, bytes: &[u8]| {
            repo.snapshot_workspace_sync(
                "ws",
                &snapshot_request(Some(0), None, vec![upsert("file", bytes)]),
                &PublishAuthority::Admin,
            )
        };
        snapshot(&first, b"winner").unwrap();
        let err = snapshot(&stale, b"stale").expect_err("stale shard base");
        let conflict = err.downcast_ref::<ShardConflict>().unwrap();
        assert_eq!((conflict.expected, conflict.actual), (0, 1));
        assert_eq!(
            stale.read_file_sync("workspace:ws", "file").unwrap().3,
            b"winner"
        );
        let cold = open_repo(&settings, root.path().join("cold"), &spec);
        assert_eq!(
            cold.read_file_sync("workspace:ws", "file").unwrap().3,
            b"winner"
        );
    }

    #[test]
    fn forge_index_conflict_allows_retry_and_preserves_the_other_bookmark() {
        let settings = test_settings();
        let root = TestTempDir::new("forge-cas");
        let spec = bucket_spec(root.path());
        let first = open_repo(&settings, root.path().join("first"), &spec);
        let admin = PublishAuthority::Admin;
        let snap = first
            .snapshot_workspace_sync(
                "ws",
                &snapshot_request(Some(0), None, vec![upsert("file", b"shared")]),
                &admin,
            )
            .unwrap();
        let stale = open_repo(&settings, root.path().join("stale"), &spec);
        first
            .set_bookmark_sync("first", &snap.commit_id, &admin)
            .unwrap();
        let retry = || stale.set_bookmark_sync("second", &snap.commit_id, &admin);
        assert!(retry().is_err());
        retry().expect("retry with adopted bucket index");
        let cold = open_repo(&settings, root.path().join("cold"), &spec);
        for rev in ["first", "second"] {
            assert_eq!(cold.read_file_sync(rev, "file").unwrap().3, b"shared");
        }
    }

    #[test]
    fn optimistic_expected_version_mismatch_returns_shard_conflict() {
        let settings = test_settings();
        let root = TestTempDir::new("conflict");
        let spec = bucket_spec(root.path());
        let repo = open_repo(&settings, root.path().join("repo"), &spec);
        let authority = PublishAuthority::Admin;
        repo.snapshot_workspace_sync(
            "ws",
            &snapshot_request(Some(0), Some("initial"), vec![upsert("a.txt", b"one\n")]),
            &authority,
        )
        .expect("initial snapshot");

        let err = repo
            .snapshot_workspace_sync(
                "ws",
                &snapshot_request(Some(0), None, vec![upsert("a.txt", b"two\n")]),
                &authority,
            )
            .expect_err("stale expected version must fail");
        let conflict = err
            .downcast_ref::<ShardConflict>()
            .expect("error is ShardConflict");
        assert_eq!(conflict.workspace, "ws");
        assert_eq!(conflict.expected, 0);
        assert_eq!(conflict.actual, 1);
        let (_, _, _, bytes) = repo
            .read_file_sync("workspace:ws", "a.txt")
            .expect("original file remains");
        assert_eq!(bytes, b"one\n");
    }

    #[test]
    fn cold_recovery_restores_sharded_workspaces_and_exact_file_bytes() {
        let settings = test_settings();
        let root = TestTempDir::new("recovery");
        let spec = bucket_spec(root.path());
        let repo = open_repo(&settings, root.path().join("cache-one"), &spec);
        let payload = b"exact shard bytes\nwith \x00\xff and snowman \xe2\x98\x83\n";
        let response = repo
            .snapshot_workspace_sync(
                "recover",
                &snapshot_request(
                    Some(0),
                    Some("recoverable"),
                    vec![upsert("nested/file.dat", payload)],
                ),
                &PublishAuthority::Admin,
            )
            .expect("snapshot");
        assert_eq!(response.shard_version, 1);
        drop(repo);

        let cold = open_repo(&settings, root.path().join("cache-two"), &spec);
        let summary = cold
            .get_workspace_sync("recover")
            .expect("recovered workspace summary");
        assert!(summary.sharded);
        assert_eq!(summary.commit_id, response.commit_id);
        assert_eq!(summary.change_id, response.change_id);
        assert_eq!(summary.shard_version, Some(1));
        let listed = cold.list_workspaces_sync().expect("list workspaces");
        assert!(listed
            .workspaces
            .iter()
            .any(|workspace| workspace.name == "recover" && workspace.sharded));
        let (commit_id, _, _, bytes) = cold
            .read_file_sync("workspace:recover", "nested/file.dat")
            .expect("read recovered file");
        assert_eq!(commit_id, response.commit_id);
        assert_eq!(bytes, payload);
    }

    #[test]
    fn server_queries_cover_tree_file_log_diff_search_and_prefetch() {
        let settings = test_settings();
        let root = TestTempDir::new("queries");
        let spec = bucket_spec(root.path());
        let repo = open_repo(&settings, root.path().join("repo"), &spec);
        let authority = PublishAuthority::Admin;

        let main_rs = b"fn main() {\n    println!(\"needle one\");\n}\n";
        let readme = b"needle two\noriginal line\n";
        let run_sh = b"#!/bin/sh\necho needle\n";
        let binary = &[0u8, 1, 2, 3, 255];
        let first = repo
            .snapshot_workspace_sync(
                "ws",
                &snapshot_request(
                    Some(0),
                    Some("snapshot one"),
                    vec![
                        upsert("src/main.rs", main_rs),
                        upsert_executable("src/run.sh", run_sh, true),
                        symlink("src/link", "main.rs"),
                        upsert("docs/readme.txt", readme),
                        upsert("docs/ignored.txt", b"outside sparse needle\n"),
                        upsert("binary.bin", binary),
                    ],
                ),
                &authority,
            )
            .expect("first snapshot");
        assert_eq!(first.shard_version, 1);

        // list_tree_sync: full tree, sparse filter, and path prefix.
        let tree = repo
            .list_tree_sync("workspace:ws", None, &[])
            .expect("list tree");
        assert_eq!(tree.commit_id, first.commit_id);
        let paths: Vec<&str> = tree
            .entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        assert_eq!(
            paths,
            vec![
                "binary.bin",
                "docs/ignored.txt",
                "docs/readme.txt",
                "src/link",
                "src/main.rs",
                "src/run.sh"
            ]
        );
        let link = tree
            .entries
            .iter()
            .find(|entry| entry.path == "src/link")
            .expect("symlink entry");
        assert_eq!(link.kind, TreeEntryKind::Symlink);
        assert!(!link.conflict);
        let run_entry = tree
            .entries
            .iter()
            .find(|entry| entry.path == "src/run.sh")
            .expect("executable entry");
        assert!(run_entry.executable);
        let sparse_tree = repo
            .list_tree_sync("workspace:ws", None, &["src".to_string()])
            .expect("list sparse tree");
        let sparse_paths: Vec<&str> = sparse_tree
            .entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        assert_eq!(sparse_paths, vec!["src/link", "src/main.rs", "src/run.sh"]);
        let prefixed_tree = repo
            .list_tree_sync("workspace:ws", Some("docs"), &[])
            .expect("list prefixed tree");
        let prefixed_paths: Vec<&str> = prefixed_tree
            .entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        assert_eq!(prefixed_paths, vec!["docs/ignored.txt", "docs/readme.txt"]);

        // read_file_sync.
        let (commit_id, file_id, executable, bytes) = repo
            .read_file_sync("workspace:ws", "src/main.rs")
            .expect("read file");
        assert_eq!(commit_id, first.commit_id);
        assert!(!executable);
        assert_eq!(bytes, main_rs);
        let (_, run_id, run_executable, run_bytes) = repo
            .read_file_sync("workspace:ws", "src/run.sh")
            .expect("read executable");
        assert!(run_executable);
        assert_eq!(run_bytes, run_sh);

        // New commit + amended snapshot for log and diff.
        let second = repo
            .new_workspace_commit_sync(
                "ws",
                &NewCommitRequest {
                    expected_version: Some(1),
                    parents: None,
                    description: Some("commit two".to_string()),
                },
                &authority,
            )
            .expect("new commit");
        assert_eq!(second.shard_version, 2);
        assert_eq!(second.base_commit_id, first.base_commit_id);
        let updated_readme = b"needle two\nupdated line\n";
        let third = repo
            .snapshot_workspace_sync(
                "ws",
                &snapshot_request(
                    Some(2),
                    None,
                    vec![
                        upsert(
                            "src/main.rs",
                            b"fn main() {\n    println!(\"needle one\");\n    // changed\n}\n",
                        ),
                        upsert("docs/readme.txt", updated_readme),
                        delete("docs/ignored.txt"),
                        upsert("added.txt", b"brand new\n"),
                        upsert("bin.dat", &[0u8, 9, 8]),
                    ],
                ),
                &authority,
            )
            .expect("amended snapshot");
        assert_eq!(third.shard_version, 3);
        assert_eq!(third.change_id, second.change_id);

        let log = repo
            .log_sync(Some("workspace:ws"), 10)
            .expect("log workspace");
        let descriptions: Vec<&str> = log
            .commits
            .iter()
            .map(|summary| summary.description.as_str())
            .collect();
        assert_eq!(&descriptions[..2], &["commit two", "snapshot one"]);
        assert_eq!(log.commits[0].commit_id, third.commit_id);
        assert_eq!(log.commits[1].commit_id, first.commit_id);
        let log_limited = repo.log_sync(Some("workspace:ws"), 1).expect("limited log");
        assert_eq!(log_limited.commits.len(), 1);
        assert!(log_limited.commits[0]
            .workspaces
            .iter()
            .any(|name| name == "ws"));

        // diff_sync against the parent of the workspace commit.
        let diff = repo
            .diff_sync(None, "workspace:ws", None)
            .expect("diff workspace");
        assert_eq!(diff.to_commit_id, third.commit_id);
        let by_path: BTreeMap<&str, &DiffFileEntry> = diff
            .files
            .iter()
            .map(|entry| (entry.path.as_str(), entry))
            .collect();
        assert_eq!(by_path["added.txt"].status, DiffFileStatus::Added);
        assert!(!by_path["added.txt"].binary);
        assert_eq!(by_path["docs/ignored.txt"].status, DiffFileStatus::Removed);
        assert_eq!(by_path["src/main.rs"].status, DiffFileStatus::Modified);
        let main_patch = by_path["src/main.rs"].patch.as_deref().expect("text patch");
        assert!(main_patch.contains("-") && main_patch.contains("+"));
        assert!(main_patch.contains("+") && main_patch.contains("// changed"));
        assert!(by_path["bin.dat"].binary);
        assert!(by_path["bin.dat"].patch.is_none());
        let prefixed_diff = repo
            .diff_sync(None, "workspace:ws", Some("docs"))
            .expect("prefixed diff");
        assert!(prefixed_diff
            .files
            .iter()
            .all(|entry| entry.path.starts_with("docs/")));

        // search_sync substring + regex + truncation.
        let substring = repo
            .search_sync("workspace:ws", "needle", None, false, 10)
            .expect("substring search");
        assert!(!substring.matches.is_empty());
        assert!(substring
            .matches
            .iter()
            .any(|item| item.path == "src/main.rs" && item.line_number == 2));
        assert!(substring
            .matches
            .iter()
            .all(|item| item.path != "binary.bin" && item.path != "bin.dat"));
        let regex_search = repo
            .search_sync(
                "workspace:ws",
                r#"println!\("needle one"\)"#,
                None,
                true,
                10,
            )
            .expect("regex search");
        assert_eq!(regex_search.matches.len(), 1);
        assert_eq!(regex_search.matches[0].path, "src/main.rs");
        let truncated = repo
            .search_sync("workspace:ws", "needle", None, false, 1)
            .expect("truncated search");
        assert_eq!(truncated.matches.len(), 1);
        assert!(truncated.truncated);
        let bad_regex = repo
            .search_sync("workspace:ws", "[", None, true, 10)
            .expect_err("bad regex must fail");
        assert!(bad_regex.downcast_ref::<InvalidRequest>().is_some());
        let empty_query = repo
            .search_sync("workspace:ws", "", None, false, 10)
            .expect_err("empty query must fail");
        assert!(empty_query.downcast_ref::<InvalidRequest>().is_some());

        // prefetch_tree_sync: sparse paths limit files and have_ids skip items.
        let (prefetch_commit, prefetch_tree, items) = repo
            .prefetch_tree_sync(&PrefetchTreeRequest {
                rev: "workspace:ws".to_string(),
                sparse_paths: vec!["src".to_string()],
                have_ids: Vec::new(),
            })
            .expect("prefetch sparse");
        assert_eq!(prefetch_commit, third.commit_id);
        assert_eq!(
            prefetch_tree,
            repo.list_tree_sync("workspace:ws", None, &[])
                .unwrap()
                .tree_id
        );
        assert!(items.iter().any(|item| {
            item.kind == wire::KIND_COMMIT && item.id == from_hex(&third.commit_id).unwrap()
        }));
        assert!(items.iter().any(|item| {
            item.kind == wire::KIND_FILE
                && item.data.as_deref()
                    == Some(&b"fn main() {\n    println!(\"needle one\");\n    // changed\n}\n"[..])
        }));
        assert!(items
            .iter()
            .any(|item| { item.kind == wire::KIND_FILE && item.id == from_hex(&run_id).unwrap() }));
        assert!(items.iter().any(|item| item.kind == wire::KIND_SYMLINK
            && item.id == from_hex(link.id.as_deref().unwrap()).unwrap()));
        assert!(!items.iter().any(|item| {
            item.kind == wire::KIND_FILE && item.data.as_deref() == Some(updated_readme.as_slice())
        }));
        assert!(items.iter().any(|item| item.kind == wire::KIND_TREE));
        assert!(!items.iter().any(|item| {
            item.kind == wire::KIND_FILE && item.id == from_hex(&file_id).unwrap()
        }));

        let skipped = repo
            .prefetch_tree_sync(&PrefetchTreeRequest {
                rev: "workspace:ws".to_string(),
                sparse_paths: vec!["src".to_string()],
                have_ids: vec![third.commit_id.clone(), link.id.clone().unwrap()],
            })
            .expect("prefetch with have ids");
        assert!(!skipped.1.is_empty());
        assert!(!skipped
            .2
            .iter()
            .any(|item| item.kind == wire::KIND_COMMIT || item.kind == wire::KIND_SYMLINK));
        assert!(skipped.2.iter().any(|item| item.kind == wire::KIND_FILE));
    }

    #[test]
    fn describe_squash_and_rebase_rewrite_workspace_commits() {
        let settings = test_settings();
        let root = TestTempDir::new("workspace-intents");
        let spec = bucket_spec(root.path());
        let repo = open_repo(&settings, root.path().join("repo"), &spec);
        let admin = PublishAuthority::Admin;
        let ws_auth = PublishAuthority::Workspace("ws".to_string());

        repo.snapshot_workspace_sync(
            "other",
            &snapshot_request(
                Some(0),
                Some("other base"),
                vec![upsert("other.txt", b"from other\n")],
            ),
            &admin,
        )
        .expect("other snapshot");
        let one = repo
            .snapshot_workspace_sync(
                "ws",
                &snapshot_request(Some(0), Some("one"), vec![upsert("a.txt", b"alpha\n")]),
                &ws_auth,
            )
            .expect("ws snapshot one");

        // Both workspaces descend from the initial empty base, so rebasing ws
        // onto other merges the independent additions.
        let rebased = repo
            .rebase_workspace_sync(
                "ws",
                &RebaseRequest {
                    expected_version: Some(1),
                    destination: "workspace:other".to_string(),
                },
                &ws_auth,
            )
            .expect("rebase");
        assert!(!rebased.has_conflict);
        assert_eq!(rebased.change_id, one.change_id);
        assert_eq!(rebased.shard_version, 2);
        assert_eq!(
            repo.read_file_sync("workspace:ws", "other.txt").unwrap().3,
            b"from other\n"
        );
        assert_eq!(
            repo.read_file_sync("workspace:ws", "a.txt").unwrap().3,
            b"alpha\n"
        );
        assert_eq!(
            repo.resolve_rev_to_commit("workspace:ws")
                .unwrap()
                .parent_ids()[0]
                .hex(),
            repo.resolve_rev_to_commit("workspace:other")
                .unwrap()
                .id()
                .hex()
        );

        let two = repo
            .new_workspace_commit_sync(
                "ws",
                &NewCommitRequest {
                    expected_version: Some(2),
                    parents: None,
                    description: Some("two".to_string()),
                },
                &ws_auth,
            )
            .expect("new workspace commit");
        assert_ne!(two.change_id, one.change_id);
        assert_eq!(two.shard_version, 3);
        repo.snapshot_workspace_sync(
            "ws",
            &snapshot_request(Some(3), None, vec![upsert("b.txt", b"beta\n")]),
            &ws_auth,
        )
        .expect("ws snapshot two");
        let described = repo
            .describe_workspace_sync(
                "ws",
                &DescribeRequest {
                    expected_version: Some(4),
                    description: "described".to_string(),
                },
                &ws_auth,
            )
            .expect("describe");
        assert_eq!(described.change_id, two.change_id);
        assert_eq!(described.shard_version, 5);
        let log = repo
            .log_sync(Some("workspace:ws"), 5)
            .expect("log after describe");
        assert_eq!(log.commits[0].description, "described");
        assert_eq!(log.commits[0].change_id, two.change_id);
        assert_eq!(
            repo.read_file_sync("workspace:ws", "b.txt").unwrap().3,
            b"beta\n"
        );

        let squashed = repo
            .squash_workspace_sync(
                "ws",
                &SquashRequest {
                    expected_version: Some(5),
                    description: Some("squashed".to_string()),
                },
                &ws_auth,
            )
            .expect("squash");
        assert_eq!(squashed.shard_version, 6);
        assert_eq!(squashed.change_id, two.change_id);
        let squashed_commit = repo.resolve_rev_to_commit("workspace:ws").unwrap();
        assert_eq!(squashed_commit.description(), "squashed");
        assert_eq!(
            repo.read_file_sync("workspace:ws", "a.txt").unwrap().3,
            b"alpha\n"
        );
        assert_eq!(
            repo.read_file_sync("workspace:ws", "b.txt").unwrap().3,
            b"beta\n"
        );
        assert_eq!(
            repo.read_file_sync("workspace:ws", "other.txt").unwrap().3,
            b"from other\n"
        );
        assert_eq!(
            squashed_commit.parent_ids()[0].hex(),
            repo.resolve_rev_to_commit("workspace:other")
                .unwrap()
                .id()
                .hex()
        );
        assert_ne!(
            squashed_commit.id().hex(),
            repo.resolve_rev_to_commit("workspace:other")
                .unwrap()
                .id()
                .hex()
        );
    }

    #[test]
    fn bookmarks_enforce_scope_and_cold_recover_sharded_targets() {
        let settings = test_settings();
        let root = TestTempDir::new("bookmarks");
        let spec = bucket_spec(root.path());
        let repo = open_repo(&settings, root.path().join("cache-one"), &spec);
        let admin = PublishAuthority::Admin;
        let payload = b"bookmark target bytes\n";
        let snapshot = repo
            .snapshot_workspace_sync(
                "ws",
                &snapshot_request(
                    Some(0),
                    Some("bookmark source"),
                    vec![upsert("target.txt", payload)],
                ),
                &admin,
            )
            .expect("snapshot");

        // A workspace token may set only its own namespace.
        repo.set_bookmark_sync(
            "ws/task-1",
            "workspace:ws",
            &PublishAuthority::Workspace("ws".to_string()),
        )
        .expect("own namespace bookmark");
        let denied = repo
            .set_bookmark_sync(
                "other/task",
                "workspace:ws",
                &PublishAuthority::Workspace("ws".to_string()),
            )
            .expect_err("other namespace must be denied");
        assert!(denied.downcast_ref::<ScopeDenied>().is_some());
        let denied_delete = repo
            .delete_bookmark_sync(
                "ws/task-1",
                &PublishAuthority::Workspace("other".to_string()),
            )
            .expect_err("other namespace delete must be denied");
        assert!(denied_delete.downcast_ref::<ScopeDenied>().is_some());

        repo.set_bookmark_sync("main", "workspace:ws", &admin)
            .expect("admin sets main");
        let bookmarks = repo.list_bookmarks_sync().expect("list bookmarks");
        let names: Vec<&str> = bookmarks
            .bookmarks
            .iter()
            .map(|bookmark| bookmark.name.as_str())
            .collect();
        assert_eq!(names, vec!["main", "ws/task-1"]);
        assert_eq!(
            repo.read_file_sync("main", "target.txt").unwrap().3,
            payload
        );
        let target_id = snapshot.commit_id.clone();
        drop(repo);

        let cold = open_repo(&settings, root.path().join("cache-two"), &spec);
        assert_eq!(
            cold.resolve_rev_to_commit("main").unwrap().id().hex(),
            target_id
        );
        assert_eq!(
            cold.read_file_sync("main", "target.txt").unwrap().3,
            payload
        );
        cold.delete_bookmark_sync("ws/task-1", &PublishAuthority::Admin)
            .expect("delete bookmark");
        let after_delete = cold
            .list_bookmarks_sync()
            .expect("list bookmarks after delete");
        assert!(!after_delete
            .bookmarks
            .iter()
            .any(|bookmark| bookmark.name == "ws/task-1"));
        assert!(after_delete
            .bookmarks
            .iter()
            .any(|bookmark| bookmark.name == "main"));
    }

    #[test]
    fn land_enforces_scope_rejects_conflicts_and_cold_recovers_exact_bytes() {
        let settings = test_settings();
        let root = TestTempDir::new("land");
        let spec = bucket_spec(root.path());
        let repo = open_repo(&settings, root.path().join("cache-one"), &spec);
        let admin = PublishAuthority::Admin;

        // Seed main with a base commit.
        let base_resp = repo
            .snapshot_workspace_sync(
                "base-ws",
                &snapshot_request(
                    Some(0),
                    Some("base"),
                    vec![
                        upsert("main.txt", b"base\n"),
                        upsert("shared.txt", b"shared\n"),
                    ],
                ),
                &admin,
            )
            .expect("base snapshot");
        let first_land = repo
            .land_sync(
                LandRequest {
                    source: "workspace:base-ws".to_string(),
                    target_bookmark: None,
                    allow_conflicts: None,
                    message: None,
                },
                &admin,
            )
            .expect("initial land");
        assert_eq!(first_land.target_bookmark, "main");
        assert_eq!(first_land.previous_commit_id, None);
        assert_eq!(first_land.landed_commit_id, base_resp.commit_id);
        assert!(!first_land.has_conflict);
        assert_eq!(
            repo.read_file_sync("main", "main.txt").unwrap().3,
            b"base\n"
        );
        let main_before_denied = repo.resolve_rev_to_commit("main").unwrap().id().hex();

        // A workspace token may not move main.
        let denied = repo
            .land_sync(
                LandRequest {
                    source: "workspace:base-ws".to_string(),
                    target_bookmark: None,
                    allow_conflicts: None,
                    message: None,
                },
                &PublishAuthority::Workspace("base-ws".to_string()),
            )
            .expect_err("workspace token landing main must be denied");
        assert!(denied.downcast_ref::<ScopeDenied>().is_some());
        assert_eq!(
            repo.resolve_rev_to_commit("main").unwrap().id().hex(),
            main_before_denied
        );

        // Clean land of a sharded workspace onto main.
        let clean_resp = repo
            .snapshot_workspace_sync(
                "clean-ws",
                &snapshot_request(
                    Some(0),
                    Some("clean work"),
                    vec![
                        upsert("other.txt", b"clean\n"),
                        upsert("nested/deep.txt", b"deep\n"),
                    ],
                ),
                &admin,
            )
            .expect("clean snapshot");
        let clean_land = repo
            .land_sync(
                LandRequest {
                    source: "workspace:clean-ws".to_string(),
                    target_bookmark: None,
                    allow_conflicts: None,
                    message: None,
                },
                &admin,
            )
            .expect("clean land");
        assert_eq!(
            clean_land.previous_commit_id,
            Some(base_resp.commit_id.clone())
        );
        assert_ne!(clean_land.landed_commit_id, clean_resp.commit_id);
        assert!(!clean_land.has_conflict);
        assert!(clean_land.conflicted_paths.is_empty());
        assert_eq!(
            repo.read_file_sync("main", "main.txt").unwrap().3,
            b"base\n"
        );
        assert_eq!(
            repo.read_file_sync("main", "shared.txt").unwrap().3,
            b"shared\n"
        );
        assert_eq!(
            repo.read_file_sync("main", "other.txt").unwrap().3,
            b"clean\n"
        );
        assert_eq!(
            repo.read_file_sync("main", "nested/deep.txt").unwrap().3,
            b"deep\n"
        );
        assert!(clean_land.head_version >= 1);

        // A conflicting land is rejected and leaves main unchanged.
        repo.snapshot_workspace_sync(
            "conflict-ws",
            &snapshot_request(
                Some(0),
                Some("conflicting"),
                vec![upsert("conflict.txt", b"one\n")],
            ),
            &admin,
        )
        .expect("conflict workspace initial snapshot");
        repo.snapshot_workspace_sync(
            "conflict-ws",
            &snapshot_request(Some(1), None, vec![upsert("main.txt", b"conflicting\n")]),
            &admin,
        )
        .expect("conflict snapshot");
        let main_before_conflict = repo.resolve_rev_to_commit("main").unwrap().id().hex();
        let conflict = repo
            .land_sync(
                LandRequest {
                    source: "workspace:conflict-ws".to_string(),
                    target_bookmark: None,
                    allow_conflicts: None,
                    message: None,
                },
                &admin,
            )
            .expect_err("conflicting land must fail");
        let land_conflict = conflict
            .downcast_ref::<LandConflict>()
            .expect("error is LandConflict");
        assert!(
            land_conflict
                .conflicted_paths
                .iter()
                .any(|path| path == "main.txt"),
            "conflicted paths: {:?}",
            land_conflict.conflicted_paths
        );
        assert_eq!(
            repo.resolve_rev_to_commit("main").unwrap().id().hex(),
            main_before_conflict
        );
        assert_eq!(
            repo.read_file_sync("main", "main.txt").unwrap().3,
            b"base\n"
        );

        // Cold recovery after landing a sharded workspace preserves exact
        // landed bytes on main.
        let exact_payload = b"landed exact bytes \x00\xff\n";
        repo.snapshot_workspace_sync(
            "cold-ws",
            &snapshot_request(
                Some(0),
                Some("cold land"),
                vec![upsert("cold/file.bin", exact_payload)],
            ),
            &admin,
        )
        .expect("cold workspace snapshot");
        let cold_land = repo
            .land_sync(
                LandRequest {
                    source: "workspace:cold-ws".to_string(),
                    target_bookmark: None,
                    allow_conflicts: None,
                    message: None,
                },
                &admin,
            )
            .expect("land cold workspace");
        assert_eq!(
            repo.read_file_sync("main", "cold/file.bin").unwrap().3,
            exact_payload
        );
        drop(repo);

        let cold = open_repo(&settings, root.path().join("cache-two"), &spec);
        let (_, _, _, landed_bytes) = cold
            .read_file_sync("main", "cold/file.bin")
            .expect("read landed file from cold cache");
        assert_eq!(landed_bytes, exact_payload);
        let (_, _, _, shard_bytes) = cold
            .read_file_sync("workspace:cold-ws", "cold/file.bin")
            .expect("read sharded file from cold cache");
        assert_eq!(shard_bytes, exact_payload);
        assert_eq!(
            cold.resolve_rev_to_commit("main").unwrap().id().hex(),
            cold_land.landed_commit_id
        );
    }

    #[test]
    fn full_commit_id_takes_precedence_over_bookmark_with_same_name() {
        let root = TestTempDir::new("full-commit-id-precedence");
        let spec = bucket_spec(root.path());
        let settings = test_settings();
        let repo = open_repo(&settings, root.path().join("cache"), &spec);
        let admin = PublishAuthority::Admin;

        let commit_a = repo
            .snapshot_workspace_sync(
                "ws-a",
                &snapshot_request(Some(0), Some("commit a"), vec![upsert("a.txt", b"alpha")]),
                &admin,
            )
            .unwrap();
        let commit_b = repo
            .snapshot_workspace_sync(
                "ws-b",
                &snapshot_request(Some(0), Some("commit b"), vec![upsert("b.txt", b"beta")]),
                &admin,
            )
            .unwrap();

        repo.set_bookmark_sync(&commit_a.commit_id, &commit_b.commit_id, &admin)
            .unwrap();
        let resolved = repo.resolve_rev_to_commit(&commit_a.commit_id).unwrap();
        assert_eq!(resolved.id().hex(), commit_a.commit_id);
        assert_eq!(
            repo.read_file_sync(&commit_a.commit_id, "a.txt").unwrap().3,
            b"alpha"
        );
    }
}
