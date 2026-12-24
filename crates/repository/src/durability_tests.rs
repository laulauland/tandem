//! Which acknowledged writes survive the loss of the host disk.
//!
//! Each test drives the repository in the order a stock client or an operator
//! does, drops every local file, reopens from the bucket and compares exact
//! bytes.

mod compactions;
mod damaged_copies;
mod gaps;
mod groups;
mod hosts;
mod incremental;
mod interleavings;
mod lost_index;
mod old_checkpoints;
mod old_records;
mod raw_objects;
mod requests;
mod segment_reads;
mod shards;
mod uploads;
mod workspaces;

use std::cell::Cell;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use jj_lib::backend::{CommitId, CopyId, FileId, Tree, TreeValue};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPathComponentBuf;
use jj_lib::settings::UserSettings;
use jj_tandem_jj::git_object::{self, Kind};
use jj_tandem_jj::{proto_convert, protos};
use jj_tandem_protocol::forge::{
    FileChange, FileChangeAction, LandRequest, NewCommitRequest, SnapshotRequest,
};
use jj_tandem_protocol::hex::{from_hex, to_hex};
use jj_tandem_storage::metrics::HostSample;
use jj_tandem_wal::{wal_key, IndexObject, RecordKind, WalEntry, INDEX_KEY};
use prost::Message as _;
use tempfile::TempDir;

use crate::storage_v2::local_git_object;
use crate::{CrashWindow, FaultPoints, PublishAuthority, Repository, UpdateResult};

const ADMIN: PublishAuthority = PublishAuthority::Admin;

/// One bucket, plus the disk of the host that serves it.
struct Host {
    root: TempDir,
    bucket: String,
    replacements: Cell<u32>,
}

impl Host {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let bucket = root.path().join("bucket");
        std::fs::create_dir(&bucket).unwrap();
        Self {
            bucket: bucket.to_string_lossy().into_owned(),
            root,
            replacements: Cell::new(0),
        }
    }

    /// Start the server process on the disk it had before.
    fn start(&self) -> Repository {
        self.start_with(Arc::default())
    }

    fn start_with(&self, faults: Arc<FaultPoints>) -> Repository {
        self.open("disk", faults).unwrap()
    }

    fn open(&self, disk: &str, faults: Arc<FaultPoints>) -> anyhow::Result<Repository> {
        let disk = self.root.path().join(disk);
        Repository::new_with_faults(&settings(), disk, Some(&self.bucket), faults)
    }

    /// Start on an empty disk, so that only the bucket can supply data.
    fn start_on_new_disk(&self) -> Result<Repository, String> {
        let number = self.replacements.replace(self.replacements.get() + 1);
        let disk = self.root.path().join(format!("replacement-{number}"));
        Repository::new_with_cache_limit(&settings(), disk, Some(&self.bucket), 0)
            .map_err(|error| format!("open from bucket: {error:#}"))
    }

    fn read_after_disk_loss(&self, rev: &str, path: &str) -> Result<Vec<u8>, String> {
        read(&self.start_on_new_disk()?, rev, path)
    }
}

fn settings() -> UserSettings {
    UserSettings::from_config_and_home_dir(jj_lib::config::StackedConfig::with_defaults(), None)
        .unwrap()
}

fn read(repo: &Repository, rev: &str, path: &str) -> Result<Vec<u8>, String> {
    repo.read_file_sync(rev, path)
        .map(|(_, _, _, bytes)| bytes)
        .map_err(|error| format!("{error:#}"))
}

fn initial_op(repo: &Repository) -> Vec<u8> {
    from_hex(&repo.get_heads_sync().unwrap().heads[0]).unwrap()
}

fn upload_file(repo: &Repository, bytes: &[u8]) -> Vec<u8> {
    repo.put_object_sync("file", bytes).unwrap().0
}

/// Upload a tree and a commit. The files must already be uploaded.
fn upload_commit(
    repo: &Repository,
    change: u8,
    parent: Option<&[u8]>,
    files: &[(&str, &[u8])],
) -> Vec<u8> {
    let entries = files
        .iter()
        .map(|(name, id)| {
            let value = TreeValue::File {
                id: FileId::new(id.to_vec()),
                executable: false,
                copy_id: CopyId::placeholder(),
            };
            (
                RepoPathComponentBuf::new((*name).to_owned()).unwrap(),
                value,
            )
        })
        .collect();
    let tree = proto_convert::tree_to_proto(&Tree::from_sorted_entries(entries));
    let (tree_id, _) = repo.put_object_sync("tree", &tree.encode_to_vec()).unwrap();
    let parent = parent.unwrap_or(repo.store.root_commit_id().as_bytes());
    let commit = protos::simple_store::Commit {
        parents: vec![parent.to_vec()],
        root_tree: vec![tree_id],
        change_id: vec![change; 16],
        ..Default::default()
    };
    repo.put_object_sync("commit", &commit.encode_to_vec())
        .unwrap()
        .0
}

/// An operation whose view shows `head`, uploaded and not yet published.
struct Operation {
    id: Vec<u8>,
}

/// jj looks for an indexed operation from the newest one down, so a client that
/// has no clock would make it read history again that the checkpoint covers.
fn made_now() -> protos::simple_op_store::OperationMetadata {
    let since_epoch = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let now = protos::simple_op_store::Timestamp {
        millis_since_epoch: since_epoch.as_millis() as i64 + 1,
        tz_offset: 0,
    };
    protos::simple_op_store::OperationMetadata {
        start_time: Some(now),
        end_time: Some(now),
        ..Default::default()
    }
}

fn upload_operation(repo: &Repository, parent: &[u8], head: &[u8]) -> Operation {
    upload_merge(repo, &[parent], head)
}

fn upload_merge(repo: &Repository, parents: &[&[u8]], head: &[u8]) -> Operation {
    let view = protos::simple_op_store::View {
        head_ids: vec![head.to_vec()],
        ..Default::default()
    };
    let operation = protos::simple_op_store::Operation {
        view_id: repo.put_view_sync(&view.encode_to_vec()).unwrap(),
        parents: parents.iter().map(|id| id.to_vec()).collect(),
        metadata: Some(made_now()),
        ..Default::default()
    };
    Operation {
        id: repo.put_operation_sync(&operation.encode_to_vec()).unwrap(),
    }
}

fn publish_at(repo: &Repository, op: &Operation, version: u64) -> anyhow::Result<UpdateResult> {
    repo.update_op_heads_sync(op.id.clone(), version, None, &ADMIN)
}

/// Publish at the current version and require the acknowledgement.
fn publish(repo: &Repository, op: &Operation) {
    let version = repo.get_heads_sync().unwrap().version;
    assert!(publish_at(repo, op, version).unwrap().ok);
}

fn index(repo: &Repository) -> IndexObject {
    IndexObject::decode(&repo.bucket.get(INDEX_KEY).unwrap().unwrap()).unwrap()
}

/// Upload and publish a new commit that has one file, `note`.
fn save_note(repo: &Repository, parent: &[u8], change: u8, file: &[u8]) -> (Operation, String) {
    let commit = upload_commit(repo, change, None, &[("note", file)]);
    let op = upload_operation(repo, parent, &commit);
    publish(repo, &op);
    (op, to_hex(&commit))
}

fn snapshot(repo: &Repository, workspace: &str, path: &str, bytes: &[u8]) -> String {
    snapshot_on(repo, workspace, None, path, bytes).unwrap()
}

/// Snapshot one file, on `base` if the workspace is new.
fn snapshot_on(
    repo: &Repository,
    workspace: &str,
    base: Option<&str>,
    path: &str,
    bytes: &[u8],
) -> anyhow::Result<String> {
    let request = SnapshotRequest {
        expected_version: None,
        base_rev: base.map(str::to_owned),
        description: None,
        sparse_paths: None,
        changes: vec![FileChange {
            path: path.to_owned(),
            action: FileChangeAction::Upsert,
            content_base64: Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
            file_id: None,
            executable: None,
            symlink_target: None,
        }],
    };
    let snapshot = repo.snapshot_workspace_sync(workspace, &request, &ADMIN)?;
    Ok(snapshot.commit_id)
}

fn land_request(source: &str) -> LandRequest {
    LandRequest {
        source: source.to_owned(),
        target_bookmark: None,
        allow_conflicts: None,
        message: None,
    }
}

fn land(repo: &Repository, source: &str) -> String {
    let landed = repo.land_sync(land_request(source), &ADMIN);
    landed.unwrap().landed_commit_id
}

/// How often `repo` found that the bucket does not have what it has to have.
fn lost_objects(repo: &Repository) -> u64 {
    let page = repo.metrics().render(HostSample::default());
    let mut lines = page.lines();
    let count = lines.find_map(|line| line.strip_prefix("tandem_lost_objects_total "));
    count.unwrap().parse().unwrap()
}

/// The requests to the bucket since `repo` opened, and those of the opening.
fn bucket_requests(repo: &Repository) -> u64 {
    let page = repo.metrics().render(HostSample::default());
    let counts = page
        .lines()
        .filter(|line| line.starts_with("tandem_bucket_operation_duration_seconds_count"));
    counts
        .map(|line| line.rsplit(' ').next().unwrap().parse::<u64>().unwrap())
        .sum()
}

// ─── 1. Split upload across a restart ─────────────────────────────────────────

/// `jj split` uploads its trees, waits in the editor, then publishes.
fn publish_after_restart(host: &Host, bytes: &[u8]) -> (Repository, String) {
    let repo = host.start();
    let file = upload_file(&repo, bytes);
    let commit = upload_commit(&repo, 1, None, &[("note", &file)]);
    let op = upload_operation(&repo, &initial_op(&repo), &commit);
    drop(repo);

    let repo = host.start();
    publish(&repo, &op);
    let commit = to_hex(&commit);
    assert_eq!(read(&repo, &commit, "note").unwrap(), bytes);
    (repo, commit)
}

#[test]
fn split_upload_survives_a_restart_before_publish() {
    let host = Host::new();
    let bytes = b"uploaded before the restart\x00\xff";
    let (repo, commit) = publish_after_restart(&host, bytes);
    drop(repo);

    assert_eq!(
        host.read_after_disk_loss(&commit, "note"),
        Ok(bytes.to_vec())
    );
}

/// Until the disk is lost, a compaction reads the missing objects from it.
#[test]
fn compaction_repairs_a_split_upload_while_the_disk_is_alive() {
    let host = Host::new();
    let bytes = b"repaired by compaction\x00\xff";
    let (repo, commit) = publish_after_restart(&host, bytes);
    repo.compact_sync(true).unwrap();
    drop(repo);

    assert_eq!(
        host.read_after_disk_loss(&commit, "note"),
        Ok(bytes.to_vec())
    );
}

// ─── 2. Import past the staging limit ─────────────────────────────────────────

fn git(dir: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn import_past_the_staging_limit_is_durable_when_acknowledged() {
    const MIB: usize = 1024 * 1024;
    let host = Host::new();
    let source = host.root.path().join("source");
    std::fs::create_dir(&source).unwrap();
    git(&source, &["init", "-q", "-b", "main"]);
    let content = |number: u8| vec![number; MIB];
    for number in 0..60 {
        std::fs::write(source.join(format!("{number}.bin")), content(number)).unwrap();
    }
    git(&source, &["add", "--all"]);
    git(&source, &["commit", "-q", "-m", "60 MiB of files"]);

    let (repo, _) = Repository::import_local_git(
        &settings(),
        host.root.path().join("disk"),
        Some(&host.bucket),
        &source,
        None,
    )
    .unwrap();
    assert!(read(&repo, "main", "59.bin").unwrap() == content(59));
    drop(repo);

    let cold = host.start_on_new_disk().unwrap();
    for number in 0..60 {
        let bytes = read(&cold, "main", &format!("{number}.bin")).unwrap();
        assert!(bytes == content(number), "{number}.bin differs");
    }
}

// ─── 3. Commits that the server derives in a merge ────────────────────────────

#[test]
fn commit_rebased_by_a_server_merge_survives_disk_loss() {
    for failures in 0..3 {
        rebase_by_a_server_merge(failures);
    }
}

fn rebase_by_a_server_merge(failures: usize) {
    let host = Host::new();
    let faults = Arc::new(FaultPoints::default());
    let repo = host.start_with(faults.clone());
    let [old, new, child] = [b"old\x00".as_slice(), b"new\xff", b"child\x00\xff"];
    let old_file = upload_file(&repo, old);
    let base_commit = upload_commit(&repo, 1, None, &[("base", &old_file)]);
    let base = upload_operation(&repo, &initial_op(&repo), &base_commit);
    publish(&repo, &base);
    let version = repo.get_heads_sync().unwrap().version;

    // One workspace amends the base commit; another one adds a child to it.
    let new_file = upload_file(&repo, new);
    let amended = upload_commit(&repo, 1, None, &[("base", &new_file)]);
    let amend = upload_operation(&repo, &base.id, &amended);
    let child_file = upload_file(&repo, child);
    let files = [("base", old_file.as_slice()), ("child", &child_file)];
    let child_commit = upload_commit(&repo, 2, Some(&base_commit), &files);
    let add_child = upload_operation(&repo, &base.id, &child_commit);

    assert!(publish_at(&repo, &amend, version).unwrap().ok);
    for _ in 0..failures {
        // All attempts of one publish.
        faults.fail_index_writes(3);
        assert!(publish_at(&repo, &add_child, version).is_err());
        // Readers merge the heads in memory between the attempts.
        repo.list_bookmarks_sync().unwrap();
    }
    let acknowledged = publish_at(&repo, &add_child, version).unwrap();
    assert!(acknowledged.ok);
    let acknowledged: Vec<_> = acknowledged.heads.iter().map(|id| to_hex(id)).collect();
    assert_eq!(acknowledged, repo.get_heads_sync().unwrap().heads);
    assert_eq!(
        acknowledged,
        index(&repo).op_heads,
        "the merge itself is in the bucket"
    );

    let merged = pollster::block_on(repo.repo_loader.load_at_head(None)).unwrap();
    let heads: Vec<CommitId> = merged.view().heads().iter().cloned().collect();
    assert_eq!(heads.len(), 1, "jj rebased the child onto the amended base");
    let rebased = heads[0].hex();
    assert_ne!(rebased, to_hex(&child_commit));
    assert_eq!(read(&repo, &rebased, "base").unwrap(), new);
    assert_eq!(read(&repo, &rebased, "child").unwrap(), child);
    drop(repo);

    assert_eq!(
        host.read_after_disk_loss(&rebased, "base"),
        Ok(new.to_vec())
    );
    assert_eq!(
        host.read_after_disk_loss(&rebased, "child"),
        Ok(child.to_vec())
    );
}

// ─── 4. Landed shard commits ──────────────────────────────────────────────────

#[test]
fn landed_shard_stack_survives_when_the_shard_moves() {
    let host = Host::new();
    let repo = host.start();
    let [first, second] = [b"first\x00".as_slice(), b"second\xff"];
    snapshot(&repo, "agent", "first", first);
    let request = NewCommitRequest {
        expected_version: None,
        parents: None,
        description: None,
    };
    repo.new_workspace_commit_sync("agent", &request, &ADMIN)
        .unwrap();
    let tip = snapshot(&repo, "agent", "second", second);
    drop(repo);

    // The landed objects come from disk, not from this process's uploads.
    let repo = host.start();
    let landed = land(&repo, "workspace:agent");
    assert_eq!(landed, tip);
    let moved = snapshot(&repo, "agent", "second", b"later");
    assert_ne!(moved, tip);
    drop(repo);

    // Without the shard pointer only the global history can supply the commit.
    std::fs::remove_file(Path::new(&host.bucket).join("workspaces/agent.json")).unwrap();
    for rev in ["main", &landed] {
        assert_eq!(host.read_after_disk_loss(rev, "first"), Ok(first.to_vec()));
        assert_eq!(
            host.read_after_disk_loss(rev, "second"),
            Ok(second.to_vec())
        );
    }
}

// ─── 5. Orphan WAL entries ────────────────────────────────────────────────────

/// Upload A and B before either is published.
fn upload_two_notes(repo: &Repository, bytes: [&[u8]; 2]) -> [(Operation, String); 2] {
    let initial = initial_op(repo);
    [(1, bytes[0]), (2, bytes[1])].map(|(change, bytes)| {
        let file = upload_file(repo, bytes);
        let commit = upload_commit(repo, change, None, &[("note", &file)]);
        (upload_operation(repo, &initial, &commit), to_hex(&commit))
    })
}

/// The entries of A and B are in the bucket, and no index names them.
#[test]
fn retry_of_an_orphan_entry_keeps_its_uploads() {
    for a_wal_fails in [false, true] {
        let host = Host::new();
        let faults = Arc::new(FaultPoints::default());
        let repo = host.start_with(faults.clone());
        let bytes = b"only in B\x00\xff";
        let [(a, _), (b, commit)] = upload_two_notes(&repo, [b"A", bytes]);
        let version = repo.get_heads_sync().unwrap().version;
        if a_wal_fails {
            faults.fail_wal_writes(1);
        } else {
            faults.fail_index_writes(3);
        }
        assert!(publish_at(&repo, &a, version).is_err());
        faults.fail_index_writes(3);
        assert!(publish_at(&repo, &b, version).is_err());

        publish(&repo, &b);
        drop(repo);

        assert_eq!(
            host.read_after_disk_loss(&commit, "note"),
            Ok(bytes.to_vec())
        );
    }
}

#[test]
fn an_upload_survives_the_crash_of_another_publish() {
    let host = Host::new();
    let faults = Arc::new(FaultPoints::default());
    let repo = host.start_with(faults.clone());
    let bytes = b"only in B\x00\xff";
    let [(a, _), (b, commit)] = upload_two_notes(&repo, [b"A", bytes]);
    let version = repo.get_heads_sync().unwrap().version;
    faults.crash_at(Some(CrashWindow::AfterWalWrite));
    assert!(publish_at(&repo, &a, version).is_err());
    drop(repo);

    let repo = host.start();
    publish(&repo, &b);
    drop(repo);

    assert_eq!(
        host.read_after_disk_loss(&commit, "note"),
        Ok(bytes.to_vec())
    );
}

// ─── 6. A repeated publish of an operation whose WAL key GC deleted ───────────

/// Publish A again below the checkpoint while the file of the next publish is
/// already uploaded.
fn upload_around_a_repeated_publish(host: &Host, bytes: &[u8]) -> (Repository, String) {
    let repo = host.start();
    let other = upload_file(&repo, b"other");
    let (a, _) = save_note(&repo, &initial_op(&repo), 1, &other);
    let (b, _) = save_note(&repo, &a.id, 2, &other);
    let a_key = jj_tandem_wal::wal_key(&to_hex(&a.id));
    repo.compact_sync(true).unwrap();
    assert!(!repo.bucket.exists(&a_key).unwrap());
    drop(repo);

    let repo = host.start();
    let file = upload_file(&repo, bytes);
    publish(&repo, &a);
    assert!(
        !repo.bucket.exists(&a_key).unwrap(),
        "replay never reads an entry below the checkpoint"
    );
    let (_, commit) = save_note(&repo, &b.id, 3, &file);
    (repo, commit)
}

#[test]
fn upload_before_a_repeated_publish_survives_disk_loss() {
    let host = Host::new();
    let bytes = b"Y\x00\xff";
    let (repo, commit) = upload_around_a_repeated_publish(&host, bytes);
    drop(repo);

    assert_eq!(
        host.read_after_disk_loss(&commit, "note"),
        Ok(bytes.to_vec())
    );
}

// ─── 7. A checkpoint between an upload and its publish ────────────────────────

#[test]
fn first_reference_after_a_checkpoint_keeps_an_earlier_upload() {
    for gc in [false, true] {
        let host = Host::new();
        let repo = host.start();
        let bytes = b"X\x00\xff";
        let file = upload_file(&repo, bytes);
        let other = upload_file(&repo, b"other");
        let (a, _) = save_note(&repo, &initial_op(&repo), 1, &other);
        repo.compact_sync(gc).unwrap();
        drop(repo);

        let repo = host.start();
        let (_, commit) = save_note(&repo, &a.id, 2, &file);
        drop(repo);

        assert_eq!(
            host.read_after_disk_loss(&commit, "note"),
            Ok(bytes.to_vec())
        );
    }
}

/// The kinds of the records that the entry of `op` has.
fn kinds_in_entry(repo: &Repository, op: &Operation) -> Vec<RecordKind> {
    let bytes = repo.bucket.get(&wal_key(&to_hex(&op.id))).unwrap();
    let records = WalEntry::decode(&bytes.unwrap()).unwrap().records;
    let mut kinds: Vec<_> = records.iter().map(|record| record.kind).collect();
    kinds.sort_by_key(|kind| format!("{kind:?}"));
    kinds
}

#[test]
fn a_publish_on_top_of_a_checkpoint_does_not_write_the_history_again() {
    let host = Host::new();
    let repo = host.start();
    let file = upload_file(&repo, b"old");
    let (mut op, first) = save_note(&repo, &initial_op(&repo), 1, &file);
    let mut tip = from_hex(&first).unwrap();
    for change in 2..5 {
        let file = upload_file(&repo, &[change]);
        tip = upload_commit(&repo, change, Some(&tip), &[("note", &file)]);
        op = upload_operation(&repo, &op.id, &tip);
        publish(&repo, &op);
    }
    let mut written = HashSet::new();
    for key in repo.bucket.list_prefix("wal/").unwrap() {
        let entry = WalEntry::decode(&repo.bucket.get(&key).unwrap().unwrap()).unwrap();
        written.extend(entry.records.into_iter().map(|r| (r.kind as u8, r.id)));
    }
    repo.compact_sync(true).unwrap();
    // Every object once.
    assert_eq!(repo.catalog.indexed_objects(), written.len());
    drop(repo);

    let repo = host.start_on_new_disk().unwrap();
    let file = upload_file(&repo, b"new");
    let commit = upload_commit(&repo, 9, Some(&tip), &[("note", &file)]);
    let op = upload_operation(&repo, &op.id, &commit);
    publish(&repo, &op);

    use RecordKind::{Commit, File, Operation, Tree, View};
    assert_eq!(
        kinds_in_entry(&repo, &op),
        [Commit, File, Operation, Tree, View]
    );
}

/// The check of the indexed history is for opening. A running server must not
/// repeat it for each publish.
#[test]
fn an_entry_is_checked_once() {
    let host = Host::new();
    let repo = host.start();
    let file = upload_file(&repo, b"bytes");
    let (first, _) = save_note(&repo, &initial_op(&repo), 1, &file);
    // A check that finds no entry writes it again.
    let key = wal_key(&to_hex(&first.id));
    repo.bucket.delete(&key).unwrap();

    save_note(&repo, &first.id, 2, &file);

    assert_eq!(repo.bucket.get(&key).unwrap(), None);
}
