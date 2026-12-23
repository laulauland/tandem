//! Tests of what the server publishes itself, over a directory bucket. This
//! file holds the short names for the calls that build commits.

mod concurrency;
mod heads;
mod land;
mod properties;
mod staging;
mod workspace_properties;
mod workspaces;

use crate::{FaultPoints, PublishAuthority, Repository, StagingBudget};
use base64::Engine as _;
use futures::StreamExt as _;
use jj_lib::backend;
use jj_lib::commit::Commit;
use jj_lib::config::StackedConfig;
use jj_lib::hex_util::encode_hex;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::{MutableRepo, ReadonlyRepo};
use jj_lib::settings::UserSettings;
use jj_tandem_jj::proto_convert::commit_to_proto;
use jj_tandem_protocol::forge::{
    FileChange, FileChangeAction, LandRequest, LandResponse, NewCommitRequest, SnapshotRequest,
};
use prost::Message as _;
use std::collections::BTreeMap;
use std::sync::Arc;

pub(super) const ADMIN: PublishAuthority = PublishAuthority::Admin;

/// One bucket on disk. Every `open` is a new process with an empty cache.
pub(super) struct Bucket {
    root: tempfile::TempDir,
    caches: std::cell::Cell<usize>,
}

impl Bucket {
    pub(super) fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("bucket")).unwrap();
        Self {
            root,
            caches: std::cell::Cell::new(0),
        }
    }

    /// Lose every commit that is only in a workspace.
    pub(super) fn forget_workspaces(&self) {
        std::fs::remove_dir_all(self.root.path().join("bucket/workspaces")).unwrap();
    }

    /// Lose the commit `id` of a workspace.
    pub(super) fn forget_shard(&self, id: &str) {
        std::fs::remove_file(self.root.path().join("bucket/shards").join(id)).unwrap();
    }

    pub(super) fn open(&self) -> TestRepo {
        let budget = Arc::new(StagingBudget::default());
        let cache = self.caches.replace(self.caches.get() + 1);
        let faults = Arc::new(FaultPoints::default());
        let settings =
            UserSettings::from_config_and_home_dir(StackedConfig::with_defaults(), None).unwrap();
        let repo = Repository::new_with_faults_and_budget(
            &settings,
            self.root.path().join(format!("cache-{cache}")),
            Some(self.root.path().join("bucket").to_str().unwrap()),
            faults.clone(),
            budget.clone(),
        )
        .unwrap();
        TestRepo {
            repo,
            faults,
            budget,
        }
    }
}

pub(super) struct TestRepo {
    pub(super) repo: Repository,
    pub(super) faults: Arc<FaultPoints>,
    pub(super) budget: Arc<StagingBudget>,
}

impl std::ops::Deref for TestRepo {
    type Target = Repository;

    fn deref(&self) -> &Repository {
        &self.repo
    }
}

impl TestRepo {
    /// Lower the staging limit, so that a test need not write 56 MiB.
    pub(super) fn limit_staging(&self, encoded_bytes: usize) {
        let mut pending = self.pending_blobs.lock().unwrap();
        pending.set_encoded_limit(encoded_bytes);
    }

    /// A commit on `parents` (the root commit when empty) with `changes`
    /// applied to the merged parent tree. Returns its id.
    pub(super) fn commit(
        &self,
        parents: &[&str],
        description: &str,
        changes: Vec<FileChange>,
    ) -> String {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let workspace = format!(
            "ws-{}",
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let root = self.root_commit_id();
        let parents = if parents.is_empty() {
            vec![root]
        } else {
            parents.iter().map(|id| id.to_string()).collect()
        };
        self.new_workspace_commit_sync(
            &workspace,
            &NewCommitRequest {
                expected_version: None,
                parents: Some(parents),
                description: Some(description.to_string()),
            },
            &ADMIN,
        )
        .unwrap();
        self.snapshot_workspace_sync(
            &workspace,
            &SnapshotRequest {
                expected_version: None,
                base_rev: None,
                description: None,
                sparse_paths: None,
                changes,
            },
            &ADMIN,
        )
        .unwrap()
        .commit_id
    }

    /// A new version of `old` with the files of `files_from`, as a squash of an
    /// edit into it makes. Returns its id.
    pub(super) fn amend(&self, old: &str, files_from: &str, description: &str) -> String {
        let parents = self.commit_by_hex(old).unwrap().parent_ids().to_vec();
        let parents: Vec<_> = parents.iter().map(|id| id.hex()).collect();
        let parents: Vec<_> = parents.iter().map(|id| &id[..]).collect();
        self.amend_onto(&parents, old, files_from, description)
    }

    pub(super) fn amend_onto(
        &self,
        parents: &[&str],
        old: &str,
        files_from: &str,
        description: &str,
    ) -> String {
        let old = self.commit_by_hex(old).unwrap();
        let mut amended = self.made_from(parents, &old, files_from);
        // As jj does it. A test that puts two commits of one change on top of
        // each other has no amendment, whatever this function is called.
        if amended.parents.contains(old.id()) {
            amended.predecessors = vec![];
        }
        amended.change_id = old.change_id().clone();
        amended.author = old.author().clone();
        amended.description = description.to_string();
        self.write_commit(&amended)
    }

    /// The commit `files_from`, as a new change that was made from `old`: a
    /// duplicate, or the second part of a split.
    pub(super) fn duplicate_onto(&self, parents: &[&str], old: &str, files_from: &str) -> String {
        let old = self.commit_by_hex(old).unwrap();
        self.write_commit(&self.made_from(parents, &old, files_from))
    }

    fn made_from(&self, parents: &[&str], old: &Commit, files_from: &str) -> backend::Commit {
        let files_from = self.commit_by_hex(files_from).unwrap();
        let mut made = files_from.store_commit().as_ref().clone();
        made.parents = parents
            .iter()
            .map(|id| self.commit_by_hex(id).unwrap().id().clone())
            .collect();
        made.predecessors = vec![old.id().clone()];
        made
    }

    /// Keep a commit in a workspace of its own. Returns its id.
    fn write_commit(&self, commit: &backend::Commit) -> String {
        let bytes = commit_to_proto(commit).encode_to_vec();
        let (id, _) = self.write_object_sync("commit", &bytes).unwrap();
        let id = encode_hex(&id);
        self.persist_workspace_commit(
            &format!("made-{id}"),
            &self.commit_by_hex(&id).unwrap(),
            commit.parents[0].hex(),
            vec![],
            None,
        )
        .unwrap();
        id
    }

    /// Publish an operation on `base` as a client does, with every upload that
    /// waits for one. Returns the operation's id.
    pub(super) fn publish_as_client(
        &self,
        base: &Arc<ReadonlyRepo>,
        edit: impl FnOnce(&mut MutableRepo),
    ) -> String {
        let mut tx = base.start_transaction();
        edit(tx.repo_mut());
        let operation = pollster::block_on(tx.write("client"))
            .unwrap()
            .leave_unpublished()
            .operation()
            .clone();
        let version = self.get_heads_sync().unwrap().version;
        let response = self
            .update_op_heads_sync(vec![], operation.id().to_bytes(), version, None, &ADMIN)
            .unwrap();
        assert!(response.ok);
        operation.id().hex()
    }

    pub(super) fn root_commit_id(&self) -> String {
        "0".repeat(40)
    }

    pub(super) fn try_land(&self, source: &str) -> anyhow::Result<LandResponse> {
        self.land_sync(land_request(source), &ADMIN)
    }

    pub(super) fn land(&self, source: &str) -> LandResponse {
        self.try_land(source).unwrap()
    }

    pub(super) fn bookmark(&self, name: &str) -> Option<String> {
        self.list_bookmarks_sync()
            .unwrap()
            .bookmarks
            .into_iter()
            .find(|bookmark| bookmark.name == name)
            .map(|bookmark| bookmark.commit_ids[0].clone())
    }

    /// Every path at `rev` with its exact bytes.
    pub(super) fn files(&self, rev: &str) -> BTreeMap<String, Vec<u8>> {
        let commit = self.resolve_rev_to_commit(rev).unwrap();
        pollster::block_on(commit.tree().entries().collect::<Vec<_>>())
            .into_iter()
            .map(|(path, value)| {
                value.unwrap();
                let path = path.as_internal_file_string().to_string();
                let bytes = self.read_file_sync(rev, &path).unwrap().3;
                (path, bytes)
            })
            .collect()
    }
}

pub(super) fn land_request(source: &str) -> LandRequest {
    LandRequest {
        source: source.to_string(),
        target_bookmark: None,
        allow_conflicts: None,
        message: None,
    }
}

pub(super) fn write(path: &str, bytes: &[u8]) -> FileChange {
    FileChange {
        path: path.to_string(),
        action: FileChangeAction::Upsert,
        content_base64: Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
        file_id: None,
        executable: Some(false),
        symlink_target: None,
    }
}

pub(super) fn remove(path: &str) -> FileChange {
    FileChange {
        path: path.to_string(),
        action: FileChangeAction::Delete,
        content_base64: None,
        file_id: None,
        executable: None,
        symlink_target: None,
    }
}

pub(super) fn files<const N: usize>(files: [(&str, &[u8]); N]) -> BTreeMap<String, Vec<u8>> {
    files
        .into_iter()
        .map(|(path, bytes)| (path.to_string(), bytes.to_vec()))
        .collect()
}

/// Bytes no compressor can shrink and no other tag shares.
pub(super) fn noise(tag: u64, len: usize) -> Vec<u8> {
    let mut state = tag.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut bytes = Vec::with_capacity(len + 8);
    while bytes.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        bytes.extend_from_slice(&state.to_le_bytes());
    }
    bytes.truncate(len);
    bytes
}
