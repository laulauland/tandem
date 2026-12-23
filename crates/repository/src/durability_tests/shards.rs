//! A shard holds what its commit adds to its parents. So a save costs what it
//! changes, and all that is left out has to come back from somewhere else.

use super::compactions::records_as_v050;
use super::gaps::{local_file, publish_with_a_gap};
use super::*;
use crate::closure::{objects_in_commit, CommitNode, ObjectGraph as _, ObjectKey};
use crate::MissingObject;
use jj_tandem_protocol::forge::{DescribeRequest, RebaseRequest, SquashRequest};
use proptest::prelude::*;
use std::collections::{BTreeMap, HashMap, HashSet};

const FILES: usize = 2_000;

fn upsert(path: String, bytes: &[u8]) -> FileChange {
    FileChange {
        path,
        action: FileChangeAction::Upsert,
        content_base64: Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
        file_id: None,
        executable: None,
        symlink_target: None,
    }
}

fn save(repo: &Repository, workspace: &str, changes: Vec<FileChange>) -> anyhow::Result<String> {
    let request = SnapshotRequest {
        expected_version: None,
        base_rev: None,
        description: None,
        sparse_paths: None,
        changes,
    };
    let saved = repo.snapshot_workspace_sync(workspace, &request, &ADMIN)?;
    Ok(saved.commit_id)
}

fn many_files() -> Vec<FileChange> {
    let file = |n: usize| {
        upsert(
            format!("d{:03}/f{n}", n / 20),
            format!("file {n}").as_bytes(),
        )
    };
    (0..FILES).map(file).collect()
}

fn shard_of(repo: &Repository, commit: &str) -> WalEntry {
    let bytes = repo.bucket.get(&format!("shards/{commit}")).unwrap();
    WalEntry::decode(&bytes.unwrap()).unwrap()
}

fn keys_of(entry: &WalEntry) -> Vec<ObjectKey> {
    let keys = entry.records.iter();
    keys.map(|record| (record.kind, record.id.clone()))
        .collect()
}

fn written_bytes(repo: &Repository) -> u64 {
    let page = repo
        .metrics()
        .render(jj_tandem_storage::metrics::HostSample::default());
    let written = page.lines().filter(|line| {
        line.starts_with("tandem_bucket_bytes_total") && line.contains("direction=\"write\"")
    });
    written
        .map(|line| line.rsplit(' ').next().unwrap().parse::<u64>().unwrap())
        .sum()
}

/// Every object that the trees of this commit reach, and the commit.
fn all_objects(repo: &Repository, commit: &str) -> Vec<ObjectKey> {
    let id = CommitId::new(from_hex(commit).unwrap());
    let alone = CommitNode {
        parents: Vec::new(),
        trees: repo.commit(&id).unwrap().unwrap().trees,
    };
    let mut objects = objects_in_commit(repo, &alone, |_| Ok(false))
        .unwrap()
        .objects;
    objects.push((RecordKind::Commit, id.to_bytes()));
    objects
}

/// Give a commit the shard that v0.5.0 wrote, with its complete trees.
fn write_full_shard(repo: &Repository, commit: &str) {
    let mut entry = shard_of(repo, commit);
    let objects = all_objects(repo, commit);
    let record = |key: &ObjectKey| repo.read_record(key).unwrap().unwrap();
    entry.records = objects.iter().map(record).collect();
    put_shard(repo, commit, &entry);
}

pub(super) fn write_old_shard(repo: &Repository, commit: &str) -> usize {
    write_full_shard(repo, commit);
    records_as_v050(repo, &format!("shards/{commit}"))
}

fn put_shard(repo: &Repository, commit: &str, entry: &WalEntry) {
    let key = format!("shards/{commit}");
    repo.bucket
        .put_overwrite(&key, &entry.encode().unwrap())
        .unwrap();
}

/// Take one object out of a shard. Its frame stays good.
fn remove_from_shard(repo: &Repository, commit: &str, bytes: &[u8]) {
    let mut entry = shard_of(repo, commit);
    let before = entry.records.len();
    entry.records.retain(|record| record.data != bytes);
    assert_eq!(entry.records.len(), before - 1);
    put_shard(repo, commit, &entry);
}

// ─── Cost ─────────────────────────────────────────────────────────────────────

/// The other files are on no disk, so a save that reads one of them fails.
#[test]
fn a_save_reads_and_writes_only_what_it_changes() {
    for is_published in [true, false] {
        let host = Host::new();
        let repo = host.start();
        let base = save(&repo, "seed", many_files()).unwrap();
        let base = if is_published {
            land(&repo, &base)
        } else {
            base
        };
        let mut removed = 0;
        for (kind, id) in all_objects(&repo, &base) {
            if kind == RecordKind::File {
                std::fs::remove_file(local_file(&repo, &id)).unwrap();
                removed += 1;
            }
        }
        assert_eq!(removed, FILES);
        std::fs::remove_dir_all(repo.repo_dir().join("tandem/nvme-cache")).unwrap();
        let before = written_bytes(&repo);

        let saved = snapshot_on(&repo, "w", Some(&base), "d007/f140", b"changed").unwrap();

        let written = written_bytes(&repo) - before;
        // The file, two trees and the commit; and the pointer of the workspace.
        assert_eq!(shard_of(&repo, &saved).records.len(), 4);
        assert!(written < 16 * 1024, "{written} bytes");
        drop(repo);
        let cold = host.start_on_new_disk().unwrap();
        for (path, bytes) in [
            ("d007/f140", "changed"),
            ("d007/f141", "file 141"),
            ("d099/f1999", "file 1999"),
        ] {
            assert_eq!(read(&cold, &saved, path), Ok(bytes.into()), "{path}");
        }
    }
}

/// A commit that is written again has the objects of its old form. If that form
/// is published, the bucket has them.
#[test]
fn a_shard_leaves_out_what_is_published_elsewhere() {
    let host = Host::new();
    let repo = host.start();
    let saved = save(&repo, "seed", many_files()).unwrap();
    land(&repo, &saved);
    let root = repo.store.root_commit_id().hex();
    let request = |base: Option<&str>, changes| SnapshotRequest {
        expected_version: None,
        base_rev: base.map(str::to_owned),
        description: None,
        sparse_paths: None,
        changes,
    };

    let request = request(Some(&root), many_files());
    let copy = repo
        .snapshot_workspace_sync("copy", &request, &ADMIN)
        .unwrap();

    assert_eq!(shard_of(&repo, &copy.commit_id).records.len(), 1);
    drop(repo);
    assert_eq!(
        host.read_after_disk_loss(&copy.commit_id, "d000/f0"),
        Ok(b"file 0".to_vec())
    );
}

// ─── What is left out has to be somewhere ────────────────────────────────────

/// The record that is absent has no other copy in the bucket.
#[test]
fn a_shard_without_an_object_that_it_needs_is_written_again() {
    let host = Host::new();
    let repo = host.start();
    let low = snapshot(&repo, "low", "low", b"low");
    let high = snapshot_on(&repo, "high", Some(&low), "high", b"high").unwrap();
    let ids = [&low, &high].map(|id| CommitId::new(from_hex(id).unwrap()));
    for id in &ids {
        assert!(repo.has_usable_shard(id).unwrap());
    }
    remove_from_shard(&repo, &low, b"low");
    assert!(!repo.has_usable_shard(&ids[0]).unwrap());
    // What a parent brings is not absent.
    assert!(repo.has_usable_shard(&ids[1]).unwrap());
    drop(repo);

    let repo = host.start();
    let next = snapshot(&repo, "high", "next", b"next");
    drop(repo);

    for (path, bytes) in [("low", "low"), ("high", "high"), ("next", "next")] {
        assert_eq!(host.read_after_disk_loss(&next, path), Ok(bytes.into()));
    }
}

/// v0.5.0 wrote only the shard of the workspace commit. The shard alone, as it
/// is written now, would not be enough.
#[test]
fn the_repair_of_a_shard_also_stores_what_is_below_it() {
    for in_the_same_process in [true, false] {
        let host = Host::new();
        let mut repo = host.start();
        let low = snapshot(&repo, "low", "low", b"low");
        let high = snapshot_on(&repo, "high", Some(&low), "high", b"high").unwrap();
        std::fs::remove_file(host.shard(&low)).unwrap();
        std::fs::write(host.shard(&high), b"damaged").unwrap();
        repo.bucket.delete("workspaces/low.json").unwrap();
        if in_the_same_process {
            repo.stored_shards
                .lock()
                .unwrap()
                .remove(&CommitId::new(from_hex(&low).unwrap()));
            repo.recover_workspace_commit_chain(&high, &mut Default::default())
                .unwrap();
        } else {
            drop(repo);
            repo = host.start();
        }
        drop(repo);

        for path in ["low", "high"] {
            assert_eq!(host.read_after_disk_loss(&high, path), Ok(path.into()));
        }
    }
}

/// The full shards of v0.5.0 had a second copy of this file.
#[test]
fn a_save_is_refused_if_the_bucket_has_lost_a_file_of_its_parent() {
    for compacted in [false, true] {
        let host = Host::new();
        let repo = host.start();
        let (_, base, lost) = publish_with_a_gap(&repo, b"lost");
        drop(repo);
        let repo = host.start_on_new_disk().unwrap();
        if compacted {
            repo.compact_sync(true).unwrap();
        }

        let error = snapshot_on(&repo, "w", Some(&to_hex(&base)), "new", b"new").unwrap_err();

        let missing = MissingObject {
            kind: "file",
            id: to_hex(&lost),
        };
        assert_eq!(error.downcast_ref(), Some(&missing), "{error:#}");
        // Work that does not need the lost file goes on, at the same cost.
        let good = save(&repo, "good", many_files()).unwrap();
        land(&repo, &good);
        let next = snapshot_on(&repo, "next", Some(&good), "d007/f140", b"changed").unwrap();
        assert_eq!(shard_of(&repo, &next).records.len(), 4);

        // Somebody brings the file. The bucket gets it with the shard.
        upload_file(&repo, b"lost");
        let saved = snapshot_on(&repo, "w", Some(&to_hex(&base)), "new", b"new").unwrap();
        drop(repo);
        for (commit, path, bytes) in [
            (&saved, "new", "new"),
            (&saved, "lost", "lost"),
            (&next, "d007/f140", "changed"),
            (&next, "d007/f141", "file 141"),
        ] {
            assert_eq!(host.read_after_disk_loss(commit, path), Ok(bytes.into()));
        }
    }
}

/// Nobody has checked the files in the checkpoint of an old release.
#[test]
fn a_shard_above_an_old_checkpoint_does_not_rely_on_its_files() {
    let host = Host::new();
    let repo = host.start();
    let file = upload_file(&repo, b"published");
    let (_, base) = save_note(&repo, &initial_op(&repo), 1, &file);
    repo.compact_sync(true).unwrap();
    super::compactions::pack_with(&repo, &file, b"damaged");
    drop(repo);

    let repo = host.start();
    let saved = snapshot_on(&repo, "w", Some(&base), "new", b"new").unwrap();
    assert!(keys_of(&shard_of(&repo, &saved)).contains(&(RecordKind::File, file)));
    drop(repo);

    for (path, bytes) in [("note", "published"), ("new", "new")] {
        assert_eq!(host.read_after_disk_loss(&saved, path), Ok(bytes.into()));
    }
}

// ─── Any order ───────────────────────────────────────────────────────────────

const PATHS: [&str; 5] = ["a", "d/a", "d/b", "e/f/a", "e/f/b"];
const WORKSPACES: usize = 4;

#[derive(Debug, Clone)]
enum Step {
    Save(usize, Vec<(usize, Option<u8>)>),
    /// A commit on top of the one that the workspace has.
    New(usize),
    /// A commit on top of those of two workspaces. It can have conflicts.
    Merge(usize, usize, usize),
    Describe(usize),
    Squash(usize),
    Rebase(usize, usize),
    Land(usize),
    /// Nothing in the server does this yet.
    Delete(usize),
    /// Put the full shard of an old release in the place of this one.
    AsOldRelease(usize),
    Compact(bool),
    Restart,
    LoseDisk,
}

fn step() -> impl Strategy<Value = Step> {
    let edits = prop::collection::vec((0..PATHS.len(), prop::option::weighted(0.8, 0..4u8)), 1..4);
    let ws = || 0..WORKSPACES;
    prop_oneof![
        8 => (ws(), edits).prop_map(|(ws, edits)| Step::Save(ws, edits)),
        4 => ws().prop_map(Step::New),
        3 => (ws(), ws(), ws()).prop_map(|(ws, a, b)| Step::Merge(ws, a, b)),
        1 => ws().prop_map(Step::Describe),
        1 => ws().prop_map(Step::Squash),
        2 => (ws(), ws()).prop_map(|(ws, to)| Step::Rebase(ws, to)),
        3 => ws().prop_map(Step::Land),
        2 => ws().prop_map(Step::Delete),
        1 => ws().prop_map(Step::AsOldRelease),
        2 => any::<bool>().prop_map(Step::Compact),
        2 => Just(Step::Restart),
        2 => Just(Step::LoseDisk),
    ]
}

type Files = BTreeMap<&'static str, Result<Vec<u8>, String>>;

struct World {
    host: Host,
    repo: Option<Repository>,
    disk: usize,
    /// The commit of each workspace that has one.
    tips: BTreeMap<usize, String>,
    landed: Vec<String>,
    /// What each commit had when it was new.
    contents: HashMap<String, Files>,
}

fn name(workspace: usize) -> String {
    format!("w{workspace}")
}

fn files(repo: &Repository, commit: &str) -> Files {
    let file = |path| (path, read(repo, commit, path));
    PATHS.into_iter().map(file).collect()
}

impl World {
    fn open(host: &Host, disk: usize) -> Repository {
        let disk = host.root.path().join(format!("disk-{disk}"));
        Repository::new_with_cache_limit(&settings(), disk, Some(&host.bucket), 0).unwrap()
    }

    fn new() -> Self {
        let host = Host::new();
        Self {
            repo: Some(Self::open(&host, 0)),
            host,
            disk: 0,
            tips: BTreeMap::new(),
            landed: Vec::new(),
            contents: HashMap::new(),
        }
    }

    fn repo(&self) -> &Repository {
        self.repo.as_ref().unwrap()
    }

    fn start(&mut self) {
        self.repo = None;
        self.repo = Some(Self::open(&self.host, self.disk));
        self.check();
    }

    /// Every commit at or below a workspace, and every one that landed.
    fn check(&self) {
        let mut pending: Vec<String> = self.tips.values().chain(&self.landed).cloned().collect();
        let mut seen = HashSet::new();
        while let Some(commit) = pending.pop() {
            if !seen.insert(commit.clone()) || commit == self.repo().store.root_commit_id().hex() {
                continue;
            }
            assert_eq!(
                &files(self.repo(), &commit),
                &self.contents[&commit],
                "{commit}"
            );
            let node = self
                .repo()
                .commit(&CommitId::new(from_hex(&commit).unwrap()));
            let parents = node.unwrap().unwrap().parents;
            pending.extend(parents.iter().map(|id| id.hex()));
        }
    }

    /// Keep in mind what this commit has, and each below it that is new here: a
    /// land can write these again too.
    fn remember(&mut self, commit: &str) {
        let mut pending = vec![commit.to_owned()];
        while let Some(commit) = pending.pop() {
            if self.contents.contains_key(&commit) {
                continue;
            }
            let repo = self.repo();
            let now = files(repo, &commit);
            let node = repo.commit(&CommitId::new(from_hex(&commit).unwrap()));
            pending.extend(node.unwrap().unwrap().parents.iter().map(|id| id.hex()));
            self.contents.insert(commit, now);
        }
    }

    fn moved(&mut self, workspace: usize, commit: String) {
        self.remember(&commit);
        self.tips.insert(workspace, commit);
    }

    fn save(&mut self, workspace: usize, edits: &[(usize, Option<u8>)]) {
        let edits: BTreeMap<_, _> = edits.iter().copied().collect();
        let change = |(path, content): (&usize, &Option<u8>)| match content {
            Some(content) => upsert(PATHS[*path].into(), &[*content, 0, 0xff]),
            None => FileChange {
                action: FileChangeAction::Delete,
                content_base64: None,
                ..upsert(PATHS[*path].into(), b"")
            },
        };
        let changes = edits.iter().map(change).collect();
        let commit = save(self.repo(), &name(workspace), changes).unwrap();
        self.moved(workspace, commit);
        let now = &self.contents[&self.tips[&workspace]];
        for (path, content) in edits {
            let expected = content.map(|content| vec![content, 0, 0xff]);
            assert_eq!(now[PATHS[path]].clone().ok(), expected);
        }
    }

    fn new_commit(&mut self, workspace: usize, parents: Option<Vec<String>>) {
        let request = NewCommitRequest {
            expected_version: None,
            parents,
            description: None,
        };
        let new = self
            .repo()
            .new_workspace_commit_sync(&name(workspace), &request, &ADMIN);
        self.moved(workspace, new.unwrap().commit_id);
    }

    fn step(&mut self, step: Step) {
        let has = |ws: &usize| self.tips.contains_key(ws);
        match step {
            Step::Save(ws, edits) => self.save(ws, &edits),
            Step::New(ws) if has(&ws) => self.new_commit(ws, None),
            Step::Merge(ws, a, b) if a != b && has(&a) && has(&b) => {
                let parents = [a, b].map(|ws| self.tips[&ws].clone());
                if parents[0] != parents[1] {
                    self.new_commit(ws, Some(parents.into()));
                }
            }
            Step::Describe(ws) if has(&ws) => {
                let request = DescribeRequest {
                    expected_version: None,
                    description: "described".into(),
                };
                let new = self
                    .repo()
                    .describe_workspace_sync(&name(ws), &request, &ADMIN);
                self.moved(ws, new.unwrap().commit_id);
            }
            Step::Squash(ws) if has(&ws) => {
                let request = SquashRequest {
                    expected_version: None,
                    description: None,
                };
                let new = self
                    .repo()
                    .squash_workspace_sync(&name(ws), &request, &ADMIN);
                self.moved(ws, new.unwrap().commit_id);
            }
            Step::Rebase(ws, to) if ws != to && has(&ws) && has(&to) => {
                let request = RebaseRequest {
                    expected_version: None,
                    destination: self.tips[&to].clone(),
                };
                let new = self
                    .repo()
                    .rebase_workspace_sync(&name(ws), &request, &ADMIN);
                self.moved(ws, new.unwrap().commit_id);
            }
            Step::Land(ws) if has(&ws) => {
                match self.repo().land_sync(land_request(&self.tips[&ws]), &ADMIN) {
                    Ok(landed) => {
                        let commit = landed.landed_commit_id;
                        self.remember(&commit);
                        self.landed.push(commit);
                    }
                    // A conflict.
                    Err(error) => {
                        assert!(error.downcast_ref::<MissingObject>().is_none(), "{error:#}")
                    }
                }
            }
            Step::Delete(ws) if has(&ws) => {
                let key = format!("workspaces/{}.json", name(ws));
                self.repo().bucket.delete(&key).unwrap();
                let mut pointers = self.repo().workspace_shards.lock().unwrap();
                pointers.remove(&name(ws));
                drop(pointers);
                self.tips.remove(&ws);
            }
            Step::AsOldRelease(ws) if has(&ws) => {
                let shard = self.host.shard(&self.tips[&ws]);
                if shard.exists() {
                    write_full_shard(self.repo(), &self.tips[&ws]);
                }
            }
            Step::Compact(gc) => drop(self.repo().compact_sync(gc).unwrap()),
            Step::Restart => self.start(),
            Step::LoseDisk => {
                self.disk += 1;
                self.start();
            }
            _ => {}
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 128, max_shrink_iters: 500, ..Default::default() })]

    #[test]
    fn a_saved_workspace_comes_back_after_any_history(
        steps in prop::collection::vec(step(), 1..40),
    ) {
        let mut world = World::new();
        for step in steps {
            world.step(step);
        }
        world.step(Step::LoseDisk);
        // The commits of the workspaces are in the segments then.
        world.step(Step::Compact(true));
        world.step(Step::LoseDisk);
    }
}
