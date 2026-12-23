//! What a publish of the server puts in the bucket: how it divides objects over
//! WAL entries, and what a failed publish leaves behind.

use super::{files, land_request, noise, objects, write, Bucket, TestRepo, ADMIN};
use crate::bucket::{encoded_record_len, HOST_STAGING_MAX_BYTES, RECORD_FRAME_BYTES};
use crate::{HostBusy, MissingObject};
use jj_lib::backend::{CommitId, TreeId};
use jj_lib::object_id::ObjectId as _;
use jj_tandem_jj::proto_convert::commit_to_proto;
use jj_tandem_protocol::hex::to_hex;
use jj_tandem_wal::{RecordKind, WalEntry};
use prost::Message as _;
use std::collections::BTreeMap;

const LIMIT: usize = 64 * 1024;

fn limited_repo(bucket: &Bucket) -> TestRepo {
    let repo = bucket.open();
    repo.limit_entries(LIMIT);
    repo
}

fn size(entry: &WalEntry) -> usize {
    objects(entry).iter().map(encoded_record_len).sum()
}

/// More than one entry may carry, in files of very different size.
fn oversized_files() -> BTreeMap<String, Vec<u8>> {
    let large = (0..9).map(|index| (format!("a-{index}"), noise(index, 20 * 1024)));
    let tiny = (0..500).map(|index| (format!("b-{index:03}"), noise(10 + index, 20)));
    large.chain(tiny).collect()
}

fn commit_files(repo: &TestRepo, files: &BTreeMap<String, Vec<u8>>) -> String {
    let changes = files.iter().map(|(path, bytes)| write(path, bytes));
    repo.commit(&[], "change", changes.collect())
}

/// The entries of one publish form a chain of operations. Only the last one is
/// a head, and no entry leans on one that comes after it.
fn assert_chain(repo: &TestRepo, entries: &[WalEntry]) {
    for (entry, next) in entries.iter().zip(&entries[1..]) {
        assert_eq!(next.parents, [entry.op_id.clone()]);
        let view = |entry: &WalEntry| {
            let mut records = entry.records.iter();
            records
                .find(|r| r.kind == RecordKind::View)
                .unwrap()
                .clone()
        };
        assert_eq!(view(next), view(entry), "a continuation changes no view");
    }
    let head = to_hex(&entries.last().unwrap().op_id);
    assert_eq!(repo.get_heads_sync().unwrap().heads, [head]);
    assert!(entries.iter().all(|entry| size(entry) <= LIMIT));
}

#[test]
fn a_land_larger_than_an_entry_continues_in_more_entries() {
    let bucket = Bucket::new();
    let repo = limited_repo(&bucket);
    let expected = oversized_files();
    let commit = commit_files(&repo, &expected);
    let version = repo.get_heads_sync().unwrap().version;
    let entries = repo.entries_added_by(|| {
        repo.land(&commit);
    });
    assert_eq!(repo.get_heads_sync().unwrap().version, version + 1);
    assert!(entries.len() >= 3, "{} entries", entries.len());
    assert_chain(&repo, &entries);
    let commit_entry = entries.iter().position(|entry| {
        let mut records = entry.records.iter();
        records.any(|record| record.kind == RecordKind::Commit)
    });
    assert_eq!(commit_entry, Some(entries.len() - 1), "contents come first");

    // The head is ordinary history: the next publish goes on top of it.
    let next = repo.commit(&[&commit], "next", vec![write("a-0", b"small")]);
    let added = repo.entries_added_by(|| {
        repo.land(&next);
    });
    assert_eq!(added.len(), 1);
    assert_eq!(added[0].parents, [entries.last().unwrap().op_id.clone()]);
    drop(repo);
    let cold = bucket.open();
    assert!(cold.files(&commit) == expected);
    assert_eq!(cold.files("main")["a-0"], b"small");
}

#[test]
fn a_bookmark_on_a_commit_larger_than_an_entry_is_durable() {
    let bucket = Bucket::new();
    let repo = limited_repo(&bucket);
    let expected = oversized_files();
    let commit = commit_files(&repo, &expected);
    let entries = repo.entries_added_by(|| {
        repo.set_bookmark_sync("big", &commit, &ADMIN).unwrap();
    });
    assert_chain(&repo, &entries);
    drop(repo);
    assert!(bucket.open().files("big") == expected);
}

/// An entry is used to the last byte, and one byte less makes a second one.
#[test]
fn a_publish_writes_one_entry_if_its_objects_fit() {
    let fits = {
        let bucket = Bucket::new();
        let repo = bucket.open();
        let commit = repo.commit(&[], "change", vec![write("file", &noise(1, 700))]);
        let entries = repo.entries_added_by(|| {
            repo.land(&commit);
        });
        assert_eq!(entries.len(), 1);
        size(&entries[0])
    };
    for (limit, expected) in [(fits, 1), (fits - 1, 2)] {
        let bucket = Bucket::new();
        let repo = bucket.open();
        let commit = repo.commit(&[], "change", vec![write("file", &noise(1, 700))]);
        repo.limit_entries(limit);
        let entries = repo.entries_added_by(|| {
            repo.land(&commit);
        });
        assert_eq!(entries.len(), expected, "limit {limit} of {fits}");
    }
}

/// The bucket stops taking entries after the first one. That one is an orphan:
/// it moves no head, and a retry uses it, also on another host and also if
/// more fits in an entry than before.
#[test]
fn a_publish_that_stops_between_its_entries_can_be_repeated() {
    for (new_host, retry_limit) in [(false, LIMIT), (true, LIMIT), (true, 2 * LIMIT)] {
        let bucket = Bucket::new();
        let mut repo = limited_repo(&bucket);
        let expected = oversized_files();
        let commit = commit_files(&repo, &expected);
        let heads = repo.get_heads_sync().unwrap();
        repo.faults.hold_next_wal_write();
        std::thread::scope(|scope| {
            let land = scope.spawn(|| repo.try_land(&commit));
            repo.faults.wait_for_held_wal_write();
            repo.faults.fail_wal_writes(1);
            repo.faults.release_wal_write();
            land.join().unwrap().unwrap_err();
        });
        let after = repo.get_heads_sync().unwrap();
        assert_eq!((after.version, after.heads), (heads.version, heads.heads));
        assert_eq!(repo.bookmark("main"), None);
        assert_eq!(repo.budget.used(), 0);

        if new_host {
            repo = bucket.open();
            assert_eq!(repo.bookmark("main"), None);
        }
        repo.limit_entries(retry_limit);
        repo.land(&commit);
        drop(repo);
        assert!(bucket.open().files("main") == expected);
    }
}

#[test]
fn an_upload_too_large_for_an_entry_is_refused() {
    let bucket = Bucket::new();
    let repo = limited_repo(&bucket);
    let largest = LIMIT - RECORD_FRAME_BYTES;
    let error = repo
        .put_object_sync("file", &noise(1, largest + 1))
        .unwrap_err();
    assert!(error.to_string().contains("too large"), "{error:#}");

    let bytes = noise(1, largest);
    repo.put_object_sync("file", &bytes).unwrap();
    let commit = repo.commit(&[], "largest", vec![write("file", &bytes)]);
    repo.land(&commit);
    drop(repo);
    assert!(bucket.open().files("main") == files([("file", &bytes)]));
}

#[test]
fn a_failed_publish_changes_nothing_and_can_be_repeated() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let commit = repo.commit(&[], "change", vec![write("file", &noise(2, 700))]);
    let version = repo.get_heads_sync().unwrap().version;
    let assert_unchanged = |what: &str| {
        assert_eq!(repo.get_heads_sync().unwrap().version, version, "{what}");
        assert_eq!(repo.bookmark("main"), None, "{what}");
        assert_eq!(repo.bookmark("b"), None, "{what}");
        assert_eq!(repo.budget.used(), 0, "{what}");
    };

    repo.faults.fail_wal_writes(1);
    repo.try_land(&commit).unwrap_err();
    assert_unchanged("after a WAL failure");
    repo.faults.fail_index_writes(3);
    repo.try_land(&commit).unwrap_err();
    assert_unchanged("after an index failure");
    repo.faults.set_index_cas_conflicts(3);
    let error = repo.try_land(&commit).unwrap_err();
    assert!(error.to_string().contains("did not confirm"), "{error:#}");
    assert_unchanged("after an index conflict");
    repo.faults.fail_wal_writes(1);
    repo.set_bookmark_sync("b", &commit, &ADMIN).unwrap_err();
    assert_unchanged("after a bookmark failure");

    // The objects of the failed attempts are not taken for durable ones.
    repo.land(&commit);
    drop(repo);
    let cold = bucket.open();
    assert_eq!(cold.files("main"), files([("file", &noise(2, 700))]));
}

/// Other repositories of the host can use all the memory for entries.
#[test]
fn a_busy_host_refuses_the_publish_and_accepts_it_later() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let bytes = noise(1, 1000);
    let commit = repo.commit(&[], "change", vec![write("file", &bytes)]);
    let version = repo.get_heads_sync().unwrap().version;
    let others = HOST_STAGING_MAX_BYTES - 500;
    repo.budget.reserve(others).unwrap();
    let error = repo.try_land(&commit).unwrap_err();
    assert!(error.downcast_ref::<HostBusy>().is_some(), "{error:#}");
    assert_eq!(repo.get_heads_sync().unwrap().version, version);
    assert_eq!(
        repo.budget.used(),
        others,
        "the refused entry holds nothing"
    );

    repo.budget.release(others);
    repo.land(&commit);
    assert_eq!(repo.budget.used(), 0);
    drop(repo);
    assert_eq!(bucket.open().files("main"), files([("file", &bytes)]));
}

#[test]
fn an_entry_is_charged_to_the_host_while_it_is_written() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let commit = repo.commit(&[], "change", vec![write("file", &noise(1, 1000))]);
    repo.faults.hold_next_wal_write();
    std::thread::scope(|scope| {
        let land = scope.spawn(|| repo.land(&commit));
        repo.faults.wait_for_held_wal_write();
        let used = repo.budget.used();
        // Before the assertion, or its failure would leave the land waiting.
        repo.faults.release_wal_write();
        land.join().unwrap();
        assert!(used > 1000, "{used} bytes");
    });
    assert_eq!(repo.budget.used(), 0);
}

#[test]
fn a_file_and_a_symlink_with_the_same_id_are_both_published() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let mut link = write("link", b"");
    link.action = jj_tandem_protocol::forge::FileChangeAction::Symlink;
    link.content_base64 = None;
    link.symlink_target = Some("same".to_string());
    let commit = repo.commit(&[], "both", vec![write("file", b"same"), link]);
    let entries = repo.entries_added_by(|| {
        repo.land(&commit);
    });
    let mut kinds: Vec<_> = objects(&entries[0]).iter().map(|r| r.kind).collect();
    kinds.sort_by_key(|kind| *kind as u8);
    let mut expected = [
        RecordKind::File,
        RecordKind::Symlink,
        RecordKind::Tree,
        RecordKind::Commit,
    ];
    expected.sort_by_key(|kind| *kind as u8);
    assert_eq!(kinds, expected);
}

/// An upload belongs to the publish that names it, whatever happens meanwhile.
#[test]
fn an_upload_during_a_land_is_not_part_of_it() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let commit = repo.commit(&[], "change", vec![write("file", b"landed")]);
    repo.faults.hold_next_wal_write();
    let uploaded = std::thread::scope(|scope| {
        let land = scope.spawn(|| repo.land_sync(land_request(&commit), &ADMIN).unwrap());
        repo.faults.wait_for_held_wal_write();
        let (id, _) = repo.put_object_sync("file", b"uploaded").unwrap();
        repo.faults.release_wal_write();
        land.join().unwrap();
        id
    });
    let entries = repo.wal_entries();
    let mut records = entries.values().flat_map(|entry| &entry.records);
    assert!(!records.any(|record| record.id == uploaded));

    let next = repo.commit(&[&commit], "next", vec![write("next", b"uploaded")]);
    repo.land(&next);
    drop(repo);
    let expected = files([("file", b"landed"), ("next", b"uploaded")]);
    assert_eq!(bucket.open().files("main"), expected);
}

/// The cost of a publish follows its change, not the size of the tree.
#[test]
fn a_publish_writes_only_what_its_commits_change() {
    let bucket = Bucket::new();
    let mut repo = bucket.open();
    let many: Vec<_> = (0..200)
        .map(|index| {
            write(
                &format!("dir-{}/file-{index}", index % 10),
                &noise(index, 50),
            )
        })
        .collect();
    let base = repo.commit(&[], "base", many);
    repo.land(&base);
    for step in ["warm", "restarted", "compacted"] {
        match step {
            "restarted" => repo = bucket.open(),
            "compacted" => drop(repo.compact_sync(true).unwrap()),
            _ => {}
        }
        let main = repo.bookmark("main").unwrap();
        let commit = repo.commit(&[&main], step, vec![write("dir-3/file-3", step.as_bytes())]);
        let entries = repo.entries_added_by(|| {
            repo.land(&commit);
        });
        let kinds: Vec<_> = entries.iter().flat_map(objects).map(|r| r.kind).collect();
        assert_eq!(kinds.len(), 4, "{step}: {kinds:?}");
        for (kind, count) in [
            (RecordKind::File, 1),
            (RecordKind::Tree, 2),
            (RecordKind::Commit, 1),
        ] {
            let found = kinds.iter().filter(|found| **found == kind).count();
            assert_eq!(found, count, "{step}: {kind:?}");
        }
    }
    drop(repo);
    let cold = bucket.open();
    let landed = cold.files("main");
    assert_eq!(landed.len(), 200);
    assert_eq!(landed["dir-3/file-3"], b"compacted");
    assert_eq!(landed["dir-4/file-4"], noise(4, 50));
}

#[test]
fn a_land_names_the_object_that_is_gone() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let commit = repo.commit(&[], "change", vec![write("file", b"gone")]);
    let commit = repo.resolve_rev_to_commit(&commit).unwrap();
    let mut broken = commit.store_commit().as_ref().clone();
    broken.root_tree = jj_lib::merge::Merge::resolved(TreeId::new(vec![7; 20]));
    let id = pollster::block_on(repo.store.backend().write_commit(broken, None))
        .unwrap()
        .0;
    let version = repo.get_heads_sync().unwrap().version;
    let error = repo
        .set_bookmark_sync("broken", &id.hex(), &ADMIN)
        .unwrap_err();
    let missing = error
        .downcast_ref::<MissingObject>()
        .expect("a typed error");
    assert_eq!(
        (missing.kind, &missing.id[..]),
        ("tree", &to_hex(&[7; 20])[..])
    );
    assert_eq!(repo.get_heads_sync().unwrap().version, version);
}

/// The new form of a commit is a sibling of the old one, so the comparison with
/// its parent alone would write every file again.
#[test]
fn a_rewritten_commit_does_not_write_its_files_again() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let large = noise(1, 100_000);
    let commit = repo.commit(&[], "one", vec![write("large", &large)]);
    repo.set_bookmark_sync("work", &commit, &ADMIN).unwrap();
    let described = repo.amend(&commit, &commit, "two");

    let described_entries = repo.entries_added_by(|| {
        repo.set_bookmark_sync("work", &described, &ADMIN).unwrap();
    });
    drop(repo);
    // The evidence of a new process comes from the entries.
    let repo = bucket.open();
    let again = repo.amend(&described, &described, "three");
    let entries_after_restart = repo.entries_added_by(|| {
        repo.set_bookmark_sync("work", &again, &ADMIN).unwrap();
    });

    for entries in [described_entries, entries_after_restart] {
        let [entry] = &entries[..] else {
            panic!("one entry expected");
        };
        let kinds: Vec<_> = objects(entry).iter().map(|record| record.kind).collect();
        assert_eq!(kinds, [RecordKind::Commit]);
    }
    drop(repo);
    assert_eq!(bucket.open().files("work"), files([("large", &large)]));
}

#[test]
fn a_commit_may_name_a_predecessor_that_nobody_has() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let written = repo.commit(&[], "change", vec![write("a", b"a")]);
    let absent = CommitId::from_bytes(&[0xab; 20]);
    let mut commit = repo
        .commit_by_hex(&written)
        .unwrap()
        .store_commit()
        .as_ref()
        .clone();
    commit.predecessors = vec![absent.clone()];
    let bytes = commit_to_proto(&commit).encode_to_vec();
    let id = to_hex(&repo.write_object_sync("commit", &bytes).unwrap().0);
    let commit = repo.commit_by_hex(&id).unwrap();
    assert_eq!(commit.store_commit().predecessors, [absent]);

    repo.persist_workspace_commit("w", &commit, repo.root_commit_id(), vec![], None)
        .unwrap();
    repo.land(&id);
    drop(repo);
    let cold = bucket.open();
    assert_eq!(cold.bookmark("main"), Some(id.clone()));
    cold.compact_sync(true).unwrap();
    drop(cold);
    let cold = bucket.open();
    assert_eq!(cold.bookmark("main"), Some(id));
    assert_eq!(cold.files("main"), files([("a", b"a")]));
}

#[test]
fn a_publish_does_not_walk_the_history_below_the_checkpoint() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let mut tip = repo.commit(&[], "first", vec![write("a", b"0")]);
    for step in 0..20u8 {
        tip = repo.commit(&[&tip], "step", vec![write("a", &[step])]);
    }
    repo.land(&tip);
    repo.compact_sync(true).unwrap();
    drop(repo);

    let repo = bucket.open();
    let next = repo.commit(&[&tip], "next", vec![write("b", b"b")]);
    repo.land(&next);
    assert_eq!(repo.evidence_objects(), 3, "a commit, a tree, and a file");
}
