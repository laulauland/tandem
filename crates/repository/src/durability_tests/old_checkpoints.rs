//! Checkpoints of v0.5.0. Their segments hold trees and commits in jj's form
//! also when that form gives another id. jj can read such a record, but no
//! replay can write the object, so a new record that needs it must not lean on
//! the segment.

use super::compactions::{pack_like_an_old_release, records_as_v050};
use super::gaps::{local_file, set_mode};
use super::raw_objects::{
    import, import_tree, old_repository, raw_commit, raw_tree, tree_of, upload_commit_of,
    upload_raw, with_header,
};
use super::*;
use crate::{InvalidRequest, MissingObject};
use std::collections::BTreeMap;

use proptest::prelude::*;

/// Three trees with old modes that a checkpoint of v0.5.0 has in jj's form.
struct Upgraded {
    /// The disk still has the originals.
    repo: Repository,
    trees: [(Vec<u8>, Vec<u8>); 3],
    head: Vec<u8>,
}

impl Upgraded {
    fn new(host: &Host) -> Self {
        let repo = host.start();
        let trees = [b"1", b"2", b"3"].map(|bytes| {
            let raw = tree_of(&[("100664", "note", &upload_file(&repo, bytes))]);
            (import_tree(&repo, &raw), raw)
        });
        let mut head = initial_op(&repo);
        for (id, _) in &trees {
            let op = upload_operation(&repo, &head, &upload_commit_of(&repo, None, &[id]));
            publish(&repo, &op);
            head = op.id;
        }
        repo.compact_sync(true).unwrap();
        pack_like_an_old_release(&repo);
        drop(repo);
        let repo = host.start();
        Self { repo, trees, head }
    }

    fn sides(&self) -> [&[u8]; 3] {
        self.trees.each_ref().map(|(id, _)| &id[..])
    }
}

fn assert_readable(repo: &Repository, commit: &[u8], trees: usize) {
    let commit = repo.store.get_commit(&CommitId::new(commit.to_vec()));
    assert_eq!(commit.unwrap().tree_ids().iter().count(), trees);
}

/// The bucket "has" the tree of each of these commits, but cannot write it. The
/// disk can, until it is lost.
#[test]
fn a_commit_on_an_old_tree_brings_the_original_to_the_bucket() {
    #[derive(Debug, Clone, Copy)]
    enum Work {
        Commit,
        Conflict,
        /// The walk does not name the first side, because the parent has it.
        ConflictAboveIt,
        Workspace,
    }
    for work in [
        Work::Commit,
        Work::Conflict,
        Work::ConflictAboveIt,
        Work::Workspace,
    ] {
        for compacted in [false, true] {
            let host = Host::new();
            let old = Upgraded::new(&host);
            let repo = &old.repo;
            let sides = old.sides();
            let count = if matches!(work, Work::Commit) { 1 } else { 3 };
            let parent = matches!(work, Work::ConflictAboveIt)
                .then(|| upload_commit_of(repo, None, &sides[..1]));
            let commit = upload_commit_of(repo, parent.as_deref(), &sides[..count]);
            if matches!(work, Work::Workspace) {
                snapshot_on(repo, "agent", Some(&to_hex(&commit)), "new", b"new").unwrap();
            } else {
                publish(repo, &upload_operation(repo, &old.head, &commit));
            }
            if compacted {
                repo.compact_sync(true).unwrap();
            }

            let cold = host.start_on_new_disk().unwrap();
            assert_readable(&cold, &commit, count);
            for (id, raw) in &old.trees[..count] {
                assert_eq!(&raw_tree(&cold, id), raw, "{work:?} {compacted}");
            }
        }
    }
}

/// An import has the first side only below a directory of the root.
#[test]
fn a_conflict_on_an_old_import_survives_disk_loss() {
    let host = Host::new();
    let old = old_repository(&host);
    let repo = import(&host, &old.path).unwrap();
    repo.compact_sync(true).unwrap();
    pack_like_an_old_release(&repo);
    drop(repo);

    let repo = host.start();
    let empty = import_tree(&repo, b"");
    let commit = upload_commit_of(&repo, None, &[&old.trees[1].0, &empty, &empty]);
    publish(&repo, &upload_operation(&repo, &initial_op(&repo), &commit));
    let cold = host.start_on_new_disk().unwrap();
    assert_readable(&cold, &commit, 3);
}

/// Nobody had the originals at the start. A client brings one, and work that
/// names it takes it to the bucket.
#[test]
fn an_original_that_comes_back_is_kept() {
    for (listed, workspace) in [(false, false), (true, false), (false, true), (true, true)] {
        let host = Host::new();
        let old = Upgraded::new(&host);
        let repo = host.start_on_new_disk().unwrap();
        if listed {
            repo.compact_sync(true).unwrap();
        }
        // The server now knows what the bucket lacks.
        let kept = upload_file(&repo, b"kept");
        let (op, _) = save_note(&repo, &old.head, 9, &kept);

        let (id, raw) = &old.trees[0];
        assert_eq!(&import_tree(&repo, raw), id);
        let commit = upload_commit_of(&repo, None, &old.sides());
        if workspace {
            snapshot_on(&repo, "agent", Some(&to_hex(&commit)), "new", b"new").unwrap();
        } else {
            publish(&repo, &upload_operation(&repo, &op.id, &commit));
        }

        let cold = host.start_on_new_disk().unwrap();
        assert_readable(&cold, &commit, 3);
        if !workspace {
            assert_eq!(&raw_tree(&cold, id), raw);
        }
    }
}

/// Then only work that needs the original is refused.
#[test]
fn a_conflict_on_an_original_that_nobody_has_is_refused() {
    let host = Host::new();
    let old = Upgraded::new(&host);
    let repo = host.start_on_new_disk().unwrap();
    let conflict = protos::simple_store::Commit {
        parents: vec![repo.store.root_commit_id().to_bytes()],
        root_tree: old.sides().map(<[u8]>::to_vec).to_vec(),
        change_id: vec![7; 16],
        ..Default::default()
    };
    let error = repo.put_object_sync("commit", &conflict.encode_to_vec());
    let missing = MissingObject {
        kind: "tree",
        id: to_hex(&old.trees[0].0),
    };
    assert_eq!(error.unwrap_err().downcast_ref(), Some(&missing));

    let commit = upload_commit_of(&repo, None, &old.sides()[..1]);
    publish(&repo, &upload_operation(&repo, &old.head, &commit));
    let read_back = host.read_after_disk_loss(&to_hex(&commit), "note");
    assert_eq!(read_back, Ok(b"1".to_vec()));
}

/// The disk loses the original after the conflict arrived.
#[test]
fn a_conflict_that_lost_its_first_side_is_refused() {
    let host = Host::new();
    let old = Upgraded::new(&host);
    let parent = upload_commit_of(&old.repo, None, &old.sides()[..1]);
    let commit = upload_commit_of(&old.repo, Some(&parent), &old.sides());
    let id = &old.trees[0].0;
    let file = local_file(&old.repo, id);
    drop(old.repo);
    std::fs::remove_file(file).unwrap();

    let repo = host.start();
    let op = upload_operation(&repo, &old.head, &commit);
    let version = index(&repo).version;
    let error = publish_at(&repo, &op, version).err().unwrap();
    assert!(format!("{error:#}").contains(&to_hex(id)), "{error:#}");
    let is_typed = error.is::<MissingObject>() || error.is::<InvalidRequest>();
    assert!(is_typed, "{error:#}");
    assert_eq!(index(&repo).version, version);
}

/// jj reads a commit that came from Git only if Git has its parents. The bucket
/// gets the child in that form when it can have the parent too.
#[test]
fn a_git_commit_needs_the_original_of_its_parent() {
    let host = Host::new();
    let repo = host.start();
    let file = upload_file(&repo, b"note");
    let above = |repo: &Repository, change, parent| {
        let commit = upload_commit(repo, change, parent, &[("note", &file)]);
        with_header(raw_commit(repo, &commit), b"encoding x")
    };
    let raw_parent = above(&repo, 1, None);
    let parent = upload_raw(&repo, &raw_parent);
    let raw_child = above(&repo, 2, Some(&parent));
    let child = upload_raw(&repo, &raw_child);
    let op = upload_operation(&repo, &initial_op(&repo), &child);
    publish(&repo, &op);
    repo.compact_sync(true).unwrap();
    pack_like_an_old_release(&repo);

    let repo = host.start_on_new_disk().unwrap();
    upload_raw(&repo, &raw_child);
    // The child alone would hide what jj can still read.
    repo.compact_sync(true).unwrap();
    let cold = host.start_on_new_disk().unwrap();
    assert_eq!(read(&cold, &to_hex(&child), "note"), Ok(b"note".to_vec()));

    let raw_new = above(&repo, 3, Some(&child));
    let new = upload_raw(&repo, &raw_new);
    let add_new = upload_operation(&repo, &op.id, &new);
    let version = index(&repo).version;
    let error = publish_at(&repo, &add_new, version).err().unwrap();
    let missing = MissingObject {
        kind: "commit",
        id: to_hex(&parent),
    };
    assert_eq!(error.downcast_ref(), Some(&missing), "{error:#}");

    upload_raw(&repo, &raw_parent);
    publish(&repo, &add_new);
    let cold = host.start_on_new_disk().unwrap();
    for (id, raw) in [
        (&parent, &raw_parent),
        (&child, &raw_child),
        (&new, &raw_new),
    ] {
        assert_eq!(read(&cold, &to_hex(id), "note"), Ok(b"note".to_vec()));
        assert_eq!(&raw_commit(&cold, id), raw);
    }
}

/// Only the first start on a checkpoint of v0.5.0 has to look at each tree.
#[test]
fn a_checkpoint_lists_what_nobody_can_write_again() {
    let host = Host::new();
    let old = Upgraded::new(&host);
    let trees = old
        .trees
        .iter()
        .map(|(id, _)| (RecordKind::Tree, id.clone()));
    let trees: HashSet<_> = trees.collect();
    assert_eq!(*old.repo.lossy_objects().unwrap(), trees);
    let mut head = old.head.clone();
    let mut most_runs = 0;
    // The list also stays when later checkpoints merge the run that has it.
    for number in 1..8 {
        let cold = host.start_on_new_disk().unwrap();
        cold.compact_sync(true).unwrap();
        let cold = host.start_on_new_disk().unwrap();
        let checkpoint = cold.catalog.checkpoint();
        let listed = checkpoint.lossy_or_find(|| panic!("it is known"));
        assert_eq!(*listed.unwrap(), trees);
        most_runs = most_runs.max(checkpoint.runs().len());
        let file = upload_file(&cold, &[number]);
        head = save_note(&cold, &head, number, &file).0.id;
    }
    assert!((2..7).contains(&most_runs), "{most_runs} runs");

    old.repo.compact_sync(true).unwrap();
    let cold = host.start_on_new_disk().unwrap();
    let listed = cold
        .catalog
        .checkpoint()
        .lossy_or_find(|| panic!("it is known"));
    assert!(listed.unwrap().is_empty());
}

/// The releases between 0.5 and this one wrote these lists into the payload.
#[test]
fn the_lists_of_an_old_checkpoint_stay() {
    let host = Host::new();
    drop(Upgraded::new(&host));
    let repo = host.start_on_new_disk().unwrap();
    super::gaps::publish_a_predecessor_with_a_gap(&repo);
    let repo = host.start_on_new_disk().unwrap();
    repo.compact_sync(true).unwrap();
    let listed = |repo: &Repository| {
        let checkpoint = repo.catalog.checkpoint();
        let objects = checkpoint.objects();
        let listed = objects.filter(|(_, _, location)| location.lossy || location.incomplete);
        listed
            .map(|(kind, id, location)| {
                ((kind, id.to_vec()), (location.lossy, location.incomplete))
            })
            .collect::<BTreeMap<_, _>>()
    };
    let before = listed(&repo);
    assert!(before.values().any(|(lossy, _)| *lossy));
    assert!(before.values().any(|(_, incomplete)| *incomplete));
    super::compactions::write_old_checkpoint(&repo, |_| ());

    let repo = host.start_on_new_disk().unwrap();
    assert!(repo.catalog.checkpoint().legacy_key().is_some());
    assert_eq!(listed(&repo), before);
}

/// To know if a conflict replays, jj reads its first side. A disk that cannot be
/// read at this moment gives no answer that may be remembered.
#[test]
fn an_error_of_the_disk_does_not_make_an_object_lossy() {
    let host = Host::new();
    let repo = host.start();
    let sides = [b"1", b"2", b"3"].map(|bytes| {
        import_tree(
            &repo,
            &tree_of(&[("100644", "note", &upload_file(&repo, bytes))]),
        )
    });
    let commit = upload_commit_of(&repo, None, &sides.each_ref().map(|id| &id[..]));
    publish(&repo, &upload_operation(&repo, &initial_op(&repo), &commit));
    repo.compact_sync(true).unwrap();
    pack_like_an_old_release(&repo);
    drop(repo);

    let repo = host.start();
    let file = local_file(&repo, &sides[0]);
    let key = (RecordKind::Commit, commit);
    set_mode(&file, 0o000);
    let scan = repo.lossy_objects();
    let record = repo.usable_record(&key);
    set_mode(&file, 0o444);
    assert!(scan.is_err());
    assert!(record.is_err());
    assert!(repo.lossy_objects().unwrap().is_empty());
    assert!(repo.usable_record(&key).unwrap().is_some());
}

/// Other work goes on, and a compaction has no such limit.
#[test]
fn an_original_too_large_for_an_entry_waits_for_a_compaction() {
    let host = Host::new();
    let repo = host.start();
    let file = upload_file(&repo, b"note");
    let names: Vec<String> = (0..200).map(|number| format!("file-{number:03}")).collect();
    let entries: Vec<_> = names
        .iter()
        .map(|name| ("100664", &name[..], &file[..]))
        .collect();
    let raw = tree_of(&entries);
    let large = import_tree(&repo, &raw);
    let small = import_tree(&repo, &tree_of(&[("100644", "note", &file)]));
    let commit = upload_commit_of(&repo, None, &[&large]);
    let op = upload_operation(&repo, &initial_op(&repo), &commit);
    publish(&repo, &op);
    repo.compact_sync(true).unwrap();
    pack_like_an_old_release(&repo);
    drop(repo);

    let start = || {
        let repo = host.start();
        repo.entry_limit
            .store(4 * 1024, std::sync::atomic::Ordering::Relaxed);
        repo
    };
    let repo = start();
    let (op, _) = save_note(&repo, &op.id, 2, &file);
    let conflict = upload_commit_of(&repo, Some(&commit), &[&large, &small, &small]);
    let op = upload_operation(&repo, &op.id, &conflict);
    let refuse = |repo: &Repository| {
        let error = publish_at(repo, &op, index(repo).version).err().unwrap();
        let missing = MissingObject {
            kind: "tree",
            id: to_hex(&large),
        };
        assert_eq!(error.downcast_ref(), Some(&missing), "{error:#}");
    };
    refuse(&repo);
    drop(repo);
    // The entry of the other work does not change that.
    let repo = start();
    refuse(&repo);
    repo.compact_sync(true).unwrap();
    publish(&repo, &op);
    let cold = host.start_on_new_disk().unwrap();
    assert_readable(&cold, &conflict, 3);
    assert_eq!(raw_tree(&cold, &large), raw);
}

/// The next start sees in the entry that the originals are in the bucket.
#[test]
fn originals_are_written_once() {
    let host = Host::new();
    let old = Upgraded::new(&host);
    assert!(old.repo.has_gap_to_fill().unwrap());
    save_note(&old.repo, &old.head, 9, &upload_file(&old.repo, b"note"));
    assert!(!old.repo.has_gap_to_fill().unwrap());
    drop(old.repo);
    assert!(!host.start().has_gap_to_fill().unwrap());
}

/// The parent is in the checkpoint, so it gets no shard of its own. A client
/// brings its original after the first publish has looked for it.
#[test]
fn a_workspace_on_a_git_commit_brings_its_parents() {
    let host = Host::new();
    let repo = host.start();
    let file = upload_file(&repo, b"note");
    let above = |repo: &Repository, change, parent| {
        let commit = upload_commit(repo, change, parent, &[("note", &file)]);
        upload_raw(repo, &with_header(raw_commit(repo, &commit), b"encoding x"))
    };
    let parent = above(&repo, 1, None);
    let op = upload_operation(&repo, &initial_op(&repo), &parent);
    publish(&repo, &op);
    repo.compact_sync(true).unwrap();
    pack_like_an_old_release(&repo);
    let original = raw_commit(&repo, &parent);

    let repo = host.start_on_new_disk().unwrap();
    save_note(&repo, &op.id, 9, &upload_file(&repo, b"note"));
    upload_raw(&repo, &original);
    let child = above(&repo, 2, Some(&parent));
    let saved = snapshot_on(&repo, "agent", Some(&to_hex(&child)), "new", b"new").unwrap();
    let cold = host.start_on_new_disk().unwrap();
    assert_eq!(read(&cold, &saved, "new"), Ok(b"new".to_vec()));
    assert_eq!(raw_commit(&cold, &parent), original);
}

/// The cache of a host keeps the record of the old segment, also when another
/// host has compacted.
#[test]
fn a_host_with_an_old_cache_takes_the_new_record() {
    let host = Host::new();
    let old = Upgraded::new(&host);
    let disk = host.root.path().join("second");
    let start = || Repository::new(&settings(), disk.clone(), Some(&host.bucket)).unwrap();
    let second = start();
    for (id, _) in &old.trees {
        second.get_object_sync("tree", id).unwrap();
    }
    drop(second);
    old.repo.compact_sync(true).unwrap();

    let second = start();
    let commit = upload_commit_of(&second, None, &old.sides());
    publish(&second, &upload_operation(&second, &old.head, &commit));
    let cold = host.start_on_new_disk().unwrap();
    assert_readable(&cold, &commit, 3);
}

/// v0.5.0 wrote the entry and stopped before the index. The entry cannot
/// change, so the publish of this version adds what it does not give back.
#[test]
fn a_repeated_publish_does_not_trust_the_records_of_its_entry() {
    let host = Host::new();
    let faults = Arc::new(FaultPoints::default());
    let repo = host.start_with(faults.clone());
    let raw = tree_of(&[("100664", "note", &upload_file(&repo, b"old"))]);
    let tree = import_tree(&repo, &raw);
    let commit = upload_commit_of(&repo, None, &[&tree]);
    let op = upload_operation(&repo, &initial_op(&repo), &commit);
    faults.fail_index_writes(3);
    publish_at(&repo, &op, index(&repo).version).err().unwrap();
    assert_eq!(records_as_v050(&repo, &wal_key(&to_hex(&op.id))), 1);

    publish(&repo, &op);
    let cold = host.start_on_new_disk().unwrap();
    assert_eq!(raw_tree(&cold, &tree), raw);
}

/// Entries of v0.5.0 can also hold uploads that no operation names. A record
/// that gives another object is no copy of its object.
#[test]
fn a_compaction_does_not_pack_a_stray_record_that_does_not_replay() {
    for on_disk in [false, true] {
        let host = Host::new();
        let repo = host.start();
        let note = upload_file(&repo, b"note");
        let (op, _) = save_note(&repo, &initial_op(&repo), 1, &note);
        let raw = tree_of(&[("100664", "note", &note)]);
        let tree = import_tree(&repo, &raw);
        let key = wal_key(&to_hex(&op.id));
        let mut entry = WalEntry::decode(&repo.bucket.get(&key).unwrap().unwrap()).unwrap();
        let record = jj_tandem_wal::WalRecord {
            kind: RecordKind::Tree,
            id: tree.clone(),
            data: repo.get_object_sync("tree", &tree).unwrap(),
        };
        entry.records.insert(0, record);
        let encoded = entry.encode().unwrap();
        repo.bucket.put_overwrite(&key, &encoded).unwrap();

        if !on_disk {
            std::fs::remove_file(local_file(&repo, &tree)).unwrap();
        }
        repo.compact_sync(true).unwrap();
        let cold = host.start_on_new_disk().unwrap();
        if on_disk {
            assert_eq!(raw_tree(&cold, &tree), raw);
        } else {
            assert!(cold.get_object_sync("tree", &tree).is_err());
        }
    }
}

// ─── Property ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
enum Step {
    /// Publish a commit, or save it below a workspace. It has these trees, of
    /// which more than one make a conflict, and the parent and the trees are
    /// numbers of earlier ones.
    Commit {
        parent: Option<usize>,
        /// Take the first tree from the parent.
        same_tree: bool,
        trees: Vec<usize>,
        unusual_header: bool,
        workspace: bool,
    },
    /// A client that still has the original tree brings it back.
    BringTree(usize),
    BringCommit(usize),
    Compact,
    /// The next start is by v0.5.0, which compacts.
    CompactByAnOldRelease,
    Restart,
    LoseDisk,
}

fn commits() -> impl Strategy<Value = Step> {
    let trees = prop_oneof![
        prop::collection::vec(0..9_usize, 1),
        prop::collection::vec(0..9_usize, 3)
    ];
    let unusual_header = prop::bool::weighted(0.2);
    (
        any::<Option<usize>>(),
        any::<bool>(),
        trees,
        unusual_header,
        any::<bool>(),
    )
        .prop_map(
            |(parent, same_tree, trees, unusual_header, workspace)| Step::Commit {
                parent,
                same_tree,
                trees,
                unusual_header,
                workspace,
            },
        )
}

fn steps() -> impl Strategy<Value = (Vec<Step>, Vec<Step>)> {
    let step = prop_oneof![
        6 => commits(),
        2 => (0..9_usize).prop_map(Step::BringTree),
        2 => (0..9_usize).prop_map(Step::BringCommit),
        1 => Just(Step::Compact),
        1 => Just(Step::CompactByAnOldRelease),
        1 => Just(Step::Restart),
        1 => Just(Step::LoseDisk),
    ];
    (
        prop::collection::vec(commits(), 1..4),
        prop::collection::vec(step, 1..8),
    )
}

struct Saved {
    id: Vec<u8>,
    raw: Vec<u8>,
    parent: Option<usize>,
    trees: Vec<usize>,
    /// jj did not write it, and reads it only with its parents in Git.
    is_raw: bool,
}

/// One client, and what it got an answer for.
struct Model<'a> {
    host: &'a Host,
    disk: std::path::PathBuf,
    repo: Option<Repository>,
    head: Vec<u8>,
    /// Trees with one file "note", which holds the number of the tree, and one
    /// directory that is also old.
    trees: Vec<(Vec<u8>, Vec<u8>)>,
    directories: Vec<(Vec<u8>, Vec<u8>)>,
    commits: Vec<Saved>,
    workspaces: Vec<(String, usize)>,
    /// Git objects that were on the disk when a commit with them was
    /// acknowledged, so their own bytes must come back.
    exact: BTreeMap<(bool, Vec<u8>), Vec<u8>>,
}

impl<'a> Model<'a> {
    fn new(host: &'a Host) -> Self {
        let repo = host.start();
        let mut trees = Vec::new();
        let mut directories = Vec::new();
        for (number, mode) in ["100664", "100644", "100664"].iter().enumerate() {
            let file = upload_file(&repo, &[number as u8]);
            for below in ["100664", "100644", "100775"] {
                let raw = tree_of(&[(below, "below", &file)]);
                let directory = import_tree(&repo, &raw);
                directories.push((directory.clone(), raw));
                let raw = tree_of(&[("40000", "dir", &directory), (mode, "note", &file)]);
                trees.push((import_tree(&repo, &raw), raw));
            }
        }
        Self {
            head: initial_op(&repo),
            host,
            disk: host.root.path().join("disk"),
            repo: Some(repo),
            trees,
            directories,
            commits: Vec::new(),
            workspaces: Vec::new(),
            exact: BTreeMap::new(),
        }
    }

    fn repo(&self) -> &Repository {
        self.repo.as_ref().unwrap()
    }

    fn step(&mut self, step: &Step) {
        match step {
            Step::Commit {
                parent,
                same_tree,
                trees,
                unusual_header,
                workspace,
            } => {
                let parent = match self.commits.len() {
                    0 => None,
                    count => parent.map(|at| at % count),
                };
                let mut trees = trees.clone();
                if let (Some(parent), true) = (parent, same_tree) {
                    trees[0] = self.commits[parent].trees[0];
                }
                let commit = Saved {
                    id: Vec::new(),
                    raw: Vec::new(),
                    parent,
                    trees,
                    is_raw: *unusual_header,
                };
                self.commit(commit, *workspace);
            }
            Step::BringTree(number) => {
                let (id, raw) = &self.trees[*number];
                assert_eq!(&import_tree(self.repo(), raw), id);
            }
            Step::BringCommit(number) => {
                if let Some(commit) = self.commits.get(number % self.commits.len().max(1)) {
                    let git = self.repo().git_backend().unwrap().git_repo();
                    git_object::write_raw(&git, Kind::Commit, &commit.raw).unwrap();
                }
            }
            Step::Compact => {
                self.repo().compact_sync(true).unwrap();
            }
            Step::CompactByAnOldRelease => {
                self.repo().compact_sync(true).unwrap();
                pack_like_an_old_release(self.repo());
                // It wrote no bytes of its own for any of these objects.
                self.exact.clear();
                self.restart();
            }
            Step::Restart => self.restart(),
            Step::LoseDisk => self.lose_disk(),
        }
    }

    fn restart(&mut self) {
        self.repo = None;
        let bucket = Some(&self.host.bucket[..]);
        let repo = Repository::new_with_cache_limit(&settings(), self.disk.clone(), bucket, 0);
        self.repo = Some(repo.unwrap());
    }

    fn lose_disk(&mut self) {
        let number = self
            .host
            .replacements
            .replace(self.host.replacements.get() + 1);
        self.disk = self.host.root.path().join(format!("replacement-{number}"));
        self.restart();
        self.assert_restored();
    }

    /// Whether nobody can give the bucket what `commit` needs: an object that
    /// was never published, the original of the first side of a conflict, or a
    /// parent that Git has to have.
    fn is_lost(&self, commit: &Saved) -> bool {
        let read = |kind, id: &[u8]| self.repo().get_object_sync(kind, id).is_ok();
        let file = |tree: usize| git_object::id(Kind::Blob, &[tree as u8 / 3]).unwrap();
        let is_readable = |tree: &usize| {
            read("tree", &self.trees[*tree].0)
                && read("tree", &self.directories[*tree].0)
                && read("file", file(*tree).as_bytes())
        };
        !commit.trees.iter().all(is_readable)
            || self.lacks_first_side(commit)
            || (commit.is_raw
                && commit
                    .parent
                    .is_some_and(|parent| self.lacks_in_git(parent)))
    }

    fn lacks_first_side(&self, commit: &Saved) -> bool {
        commit.trees.len() > 1 && !self.has(Kind::Tree, &self.trees[commit.trees[0]].0)
    }

    fn lacks_in_git(&self, number: usize) -> bool {
        let commit = &self.commits[number];
        if self.has(Kind::Commit, &commit.id) {
            commit.is_raw
                && commit
                    .parent
                    .is_some_and(|parent| self.lacks_in_git(parent))
        } else {
            commit.is_raw || self.lacks_first_side(commit)
        }
    }

    fn has(&self, kind: Kind, id: &[u8]) -> bool {
        local_git_object(self.repo().git_backend().unwrap(), kind, id).is_some()
    }

    fn commit(&mut self, mut commit: Saved, workspace: bool) {
        let number = self.commits.len();
        let repo = self.repo();
        let data = protos::simple_store::Commit {
            parents: vec![commit.parent.map_or_else(
                || repo.store.root_commit_id().to_bytes(),
                |parent| self.commits[parent].id.clone(),
            )],
            root_tree: commit
                .trees
                .iter()
                .map(|tree| self.trees[*tree].0.clone())
                .collect(),
            change_id: vec![number as u8 + 1; 16],
            ..Default::default()
        };
        let id = match repo.put_object_sync("commit", &data.encode_to_vec()) {
            Ok((id, _)) => id,
            Err(error) => {
                assert!(self.is_lost(&commit), "{error:#}");
                return;
            }
        };
        let raw = raw_commit(repo, &id);
        commit.id = match commit.is_raw {
            true => upload_raw(repo, &with_header(raw, b"encoding x")),
            false => id,
        };

        let result = if workspace {
            let name = format!("w{number}");
            snapshot_on(repo, &name, Some(&to_hex(&commit.id)), "new", b"new").map(|_| Some(name))
        } else {
            let op = upload_operation(repo, &self.head, &commit.id);
            publish_at(repo, &op, index(repo).version).map(|answer| {
                assert!(answer.ok);
                self.head = op.id;
                None
            })
        };
        match result {
            Ok(name) => self.workspaces.extend(name.map(|name| (name, number))),
            Err(error) => {
                assert!(self.is_lost(&commit), "{error:#}");
                return;
            }
        }
        let on_disk: Vec<_> = commit
            .trees
            .iter()
            .flat_map(|tree| [&self.trees[*tree], &self.directories[*tree]])
            .filter(|(id, _)| self.has(Kind::Tree, id))
            .map(|(id, raw)| ((true, id.clone()), raw.clone()))
            .collect();
        self.exact.extend(on_disk);
        commit.raw = raw_commit(self.repo(), &commit.id);
        self.exact
            .insert((false, commit.id.clone()), commit.raw.clone());
        self.commits.push(commit);
    }

    /// The disk is new.
    fn assert_restored(&self) {
        let repo = self.repo();
        for commit in self.commits.iter().rev() {
            let read_back = repo
                .store
                .get_commit(&CommitId::new(commit.id.clone()))
                .unwrap();
            let trees: Vec<_> = read_back
                .tree_ids()
                .iter()
                .map(|id| id.to_bytes())
                .collect();
            let expected: Vec<_> = commit
                .trees
                .iter()
                .map(|at| self.trees[*at].0.clone())
                .collect();
            assert_eq!(trees, expected);
            if let [tree] = commit.trees[..] {
                for path in ["note", "dir/below"] {
                    let bytes = read(repo, &to_hex(&commit.id), path);
                    assert_eq!(bytes, Ok(vec![tree as u8 / 3]));
                }
            }
        }
        for (name, _) in &self.workspaces {
            let commit = repo.get_workspace_sync(name).unwrap().commit_id;
            assert_eq!(read(repo, &commit, "new"), Ok(b"new".to_vec()));
        }
        for ((is_tree, id), raw) in &self.exact {
            match is_tree {
                true => super::raw_objects::assert_has_tree(repo, id, raw),
                false => super::raw_objects::assert_has_commit(repo, id, raw),
            }
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 128, failure_persistence: None, ..Default::default() })]

    /// What is acknowledged on a bucket that v0.5.0 compacted comes back from an
    /// empty disk, whichever trees a commit has and whichever disk is lost.
    /// Only a conflict that needs a tree which nobody has is refused.
    #[test]
    fn work_on_an_old_checkpoint_comes_back((before, after) in steps()) {
        let host = Host::new();
        let mut model = Model::new(&host);
        for step in &before {
            model.step(step);
        }
        model.step(&Step::CompactByAnOldRelease);
        for step in &after {
            model.step(step);
        }
        model.lose_disk();
    }
}
