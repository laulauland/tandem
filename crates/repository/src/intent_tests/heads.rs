//! Several operation heads at once: what reads show, what a failed publish
//! leaves, and how they come back from the bucket.

use super::{files, objects, write, Bucket, TestRepo, ADMIN};
use crate::{InvalidRequest, Repository};
use jj_lib::commit::Commit;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::{OperationId, RefTarget};
use jj_lib::ref_name::RefName;
use jj_lib::repo::MutableRepo;
use jj_tandem_protocol::forge::NewCommitRequest;
use jj_tandem_wal as wal;

pub(super) fn set_bookmark(repo: &mut MutableRepo, name: &str, commit: &Commit) {
    pollster::block_on(repo.add_head(commit)).unwrap();
    repo.set_local_bookmark_target(RefName::new(name), RefTarget::normal(commit.id().clone()));
}

/// Two clients publish from the same operation: each creates a commit with one
/// file and sets one of `bookmarks` to it. The heads stay apart.
fn diverge(repo: &TestRepo, bookmarks: [&str; 2]) -> [String; 2] {
    let commits =
        ["left", "right"].map(|side| repo.commit(&[], side, vec![write(side, side.as_bytes())]));
    let base = repo.load_head_repo().unwrap();
    repo.faults.fail_reconciles(2);
    for (id, bookmark) in commits.iter().zip(bookmarks) {
        let commit = repo.resolve_rev_to_commit(id).unwrap();
        repo.publish_as_client(&base, |tx| set_bookmark(tx, bookmark, &commit));
    }
    assert_eq!(repo.get_heads_sync().unwrap().heads.len(), 2);
    commits
}

/// The live heads and what the bucket says they are.
fn published(repo: &Repository) -> (u64, Vec<String>, Vec<u8>) {
    let heads = repo.get_heads_sync().unwrap();
    let index = repo.bucket.get(wal::INDEX_KEY).unwrap().unwrap();
    (heads.version, repo.read_jj_op_heads().unwrap(), index)
}

#[test]
fn reading_divergent_heads_shows_both_and_changes_neither() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let base = repo.load_head_repo().unwrap();
    let [left, right] = diverge(&repo, ["a", "b"]);
    let before = published(&repo);

    assert_eq!(repo.bookmark("a").unwrap(), left);
    assert_eq!(repo.bookmark("b").unwrap(), right);
    let merged = repo.load_head_repo().unwrap();
    assert_eq!(
        merged.op_id(),
        repo.load_head_repo().unwrap().op_id(),
        "every reader of the same heads sees the same operation"
    );
    assert_eq!(published(&repo), before);
    repo.compact_sync(false).unwrap();
    assert_eq!(published(&repo), before);

    // Another head makes another merge.
    let third = repo.commit(&[], "third", vec![]);
    let commit = repo.resolve_rev_to_commit(&third).unwrap();
    repo.faults.fail_reconciles(1);
    repo.publish_as_client(&base, |tx| set_bookmark(tx, "c", &commit));
    assert_eq!(repo.bookmark("c").unwrap(), third);
}

#[test]
fn threads_that_read_the_same_heads_at_once_see_one_merge() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    diverge(&repo, ["a", "b"]);
    let start = std::sync::Barrier::new(4);
    let repo: &Repository = &repo;
    let merges = std::thread::scope(|scope| {
        let readers = [(); 4].map(|()| {
            scope.spawn(|| {
                start.wait();
                repo.load_head_repo().unwrap().op_id().clone()
            })
        });
        readers.map(|reader| reader.join().unwrap())
    });
    assert!(merges.iter().all(|merge| *merge == merges[0]), "{merges:?}");
}

#[test]
fn the_first_merge_of_the_same_heads_is_the_one_that_stays() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let [a, b, first, second] = [1, 2, 3, 4].map(|byte| OperationId::new(vec![byte; 64]));
    let heads = [a.clone(), b];
    assert_eq!(repo.known_merge(&heads).unwrap(), None);
    for new in [&first, &second] {
        assert_eq!(repo.remember_merge(&heads, new).unwrap(), first);
        assert_eq!(repo.known_merge(&heads).unwrap(), Some(first.clone()));
    }
    assert_eq!(repo.known_merge(&[a.clone()]).unwrap(), None);
    assert_eq!(repo.remember_merge(&[a], &second).unwrap(), second);
}

/// A head that arrives while an intent loads is not replaced by it. The heads
/// then converge, and the bucket must name the result too.
#[test]
fn an_intent_converges_with_a_head_that_it_does_not_replace() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let base = repo.load_head_repo().unwrap();
    let id = repo.commit(&[], "late", vec![write("late", b"l")]);
    let late = repo.resolve_rev_to_commit(&id).unwrap();
    repo.publish_as_client(&base, |tx| set_bookmark(tx, "late", &late));

    let id = repo.commit(&[], "intent", vec![write("intent", b"i")]);
    let commit = repo.resolve_rev_to_commit(&id).unwrap();
    let mut tx = base.start_transaction();
    set_bookmark(tx.repo_mut(), "intent", &commit);
    let replaced = [base.op_id().clone()];
    repo.publish_transaction_sync(tx, "intent", &replaced)
        .unwrap();

    let (_, heads, index) = published(&repo);
    assert_eq!(heads.len(), 1);
    assert_eq!(wal::IndexObject::decode(&index).unwrap().op_heads, heads);
    drop(repo);
    let cold = bucket.open();
    assert_eq!(cold.read_jj_op_heads().unwrap(), heads);
    assert_eq!(cold.files("late"), files([("late", b"l")]));
    assert_eq!(cold.files("intent"), files([("intent", b"i")]));
}

/// A set gives the heads in another order each time, and the first of them is
/// the base of the merge.
#[test]
fn heads_of_the_same_millisecond_have_one_order() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let base = repo.load_head_repo().unwrap();
    let store = repo.repo_loader.op_store();
    let ids: Vec<_> = (0..4)
        .map(|number| {
            let mut operation = base.operation().store_operation().clone();
            operation.parents = vec![base.op_id().clone()];
            operation.metadata.description = format!("operation {number}");
            pollster::block_on(store.write_operation(&operation)).unwrap()
        })
        .collect();
    let mut expected = ids.clone();
    expected.sort();
    for arriving in [None, Some(&expected[0])] {
        for _ in 0..20 {
            let operations = ids
                .iter()
                .map(|id| pollster::block_on(repo.repo_loader.load_operation(id)).unwrap())
                .collect();
            let order = crate::order_op_heads(operations, arriving).unwrap();
            let mut order: Vec<_> = order.iter().map(|op| op.id().clone()).collect();
            if arriving.is_some() {
                order.rotate_right(1);
            }
            assert_eq!(order, expected);
        }
    }
}

#[test]
fn a_failed_publish_leaves_divergent_heads_as_they_were() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let [left, right] = diverge(&repo, ["a", "b"]);
    let source = repo.commit(&[], "source", vec![write("source", b"s")]);
    let before = published(&repo);

    for fault in [
        (|repo| repo.faults.fail_wal_writes(1)) as fn(&TestRepo),
        |repo| repo.faults.fail_index_writes(1),
        |repo| repo.faults.set_index_cas_conflicts(1),
    ] {
        fault(&repo);
        repo.try_land(&source).unwrap_err();
        assert_eq!(published(&repo), before);
        fault(&repo);
        repo.set_bookmark_sync("a", &right, &ADMIN).unwrap_err();
        assert_eq!(published(&repo), before);
        fault(&repo);
        repo.delete_bookmark_sync("a", &ADMIN).unwrap_err();
        assert_eq!(published(&repo), before);
    }

    repo.land(&source);
    let (version, heads, _) = published(&repo);
    assert_eq!(version, before.0 + 1);
    assert_eq!(heads.len(), 1, "the land replaces the heads it merged");
    drop(repo);
    let cold = bucket.open();
    assert_eq!(cold.read_jj_op_heads().unwrap(), heads);
    assert_eq!(cold.bookmark("a").unwrap(), left);
    assert_eq!(cold.bookmark("b").unwrap(), right);
    assert_eq!(cold.files("main"), files([("source", b"s")]));
    assert_eq!(cold.files("b"), files([("right", b"right")]));
}

#[test]
fn nothing_lands_on_a_conflicted_bookmark_until_somebody_resolves_it() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let [left, right] = diverge(&repo, ["main", "main"]);
    let source = repo.commit(&[], "source", vec![write("source", b"s")]);
    let before = published(&repo);

    let error = repo.try_land(&source).unwrap_err();
    assert!(error.is::<InvalidRequest>(), "{error:#}");
    let message = error.to_string();
    for part in ["bookmark main is conflicted", &left, &right, "Set it to"] {
        assert!(message.contains(part), "{message}");
    }
    assert_eq!(published(&repo), before);

    let merge = repo.commit(&[&left, &right], "merge", vec![]);
    repo.set_bookmark_sync("main", &merge, &ADMIN).unwrap();
    repo.land(&source);
    let expected = files([("left", b"left"), ("right", b"right"), ("source", b"s")]);
    assert_eq!(repo.files("main"), expected);
}

/// Git needs a side of a conflict on disk to write the commit. Here the trees
/// are in the entry of one operation and the commit in that of its sibling, as
/// v0.5.0 could write them, so no order of whole entries is safe.
#[test]
fn a_commit_replays_before_or_after_the_sibling_that_brought_its_trees() {
    let author = Bucket::new();
    let author = author.open();
    let sides = ["1", "2"].map(|text| author.commit(&[], text, vec![write("f", text.as_bytes())]));
    let merge = author.commit(&[&sides[0], &sides[1]], "merge", vec![]);
    let commit = author.resolve_rev_to_commit(&merge).unwrap();
    assert!(commit.has_conflict());
    let entries = author.entries_added_by(|| {
        author.set_bookmark_sync("merge", &merge, &ADMIN).unwrap();
    });
    let records = objects(&entries[0]);
    let (last, contents): (Vec<_>, Vec<_>) = records
        .into_iter()
        .partition(|record| record.id == commit.id().as_bytes());

    // Replay starts from the heads in the order of their ids.
    let mut orders = std::collections::HashSet::new();
    while orders.len() < 2 {
        let bucket = Bucket::new();
        let repo = bucket.open();
        let base = repo.load_head_repo().unwrap();
        repo.faults.fail_reconciles(2);
        repo.replay_contents(&contents).unwrap();
        repo.replay_commits(&contents).unwrap();
        repo.replay_commits(&last).unwrap();
        let publish = |head: Option<&str>, recorded: &[wal::WalRecord]| {
            let op_id = repo.publish_as_client(&base, |tx| {
                if let Some(head) = head {
                    let commit = repo.commit_by_hex(head).unwrap();
                    pollster::block_on(tx.add_head(&commit)).unwrap();
                }
            });
            let mut entry = repo.wal_entries().remove(&op_id).unwrap();
            let tail = entry.records.split_off(entry.records.len() - 2);
            entry.records = recorded.iter().cloned().chain(tail).collect();
            let bytes = entry.encode_compressed().unwrap();
            repo.bucket
                .put_overwrite(&wal::wal_key(&op_id), &bytes)
                .unwrap();
            op_id
        };
        let trees_op = publish(None, &contents);
        let commit_op = publish(Some(&merge), &last);
        orders.insert(trees_op < commit_op);
        drop(repo);

        let cold = bucket.open();
        assert_eq!(cold.read_jj_op_heads().unwrap().len(), 2);
        let replayed = cold.commit_by_hex(&merge).unwrap();
        assert_eq!(replayed.tree_ids(), commit.tree_ids());
        for (id, bytes) in sides.iter().zip([b"1", b"2"]) {
            assert_eq!(cold.files(id), files([("f", bytes)]));
        }
    }
}

/// Each of these would otherwise use one side and drop the other unseen.
#[test]
fn a_conflicted_bookmark_is_refused_where_one_commit_is_needed() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let sides = diverge(&repo, ["topic", "topic"]);
    let before = published(&repo);
    let new_commit = |parent: &str| NewCommitRequest {
        expected_version: None,
        parents: Some(vec![parent.to_string()]),
        description: None,
    };

    // The second one is no name but a revset with the same two commits.
    let both = sides.join(" | ");
    for rev in ["topic", &both] {
        let errors = [
            repo.try_land(rev).unwrap_err(),
            repo.set_bookmark_sync("other", rev, &ADMIN).unwrap_err(),
            repo.new_workspace_commit_sync("new", &new_commit(rev), &ADMIN)
                .unwrap_err(),
            repo.read_file_sync(rev, "left").unwrap_err(),
        ];
        for error in errors {
            assert!(error.is::<InvalidRequest>(), "{error:#}");
            for side in &sides {
                assert!(error.to_string().contains(side), "{error:#}");
            }
        }
    }
    assert_eq!(published(&repo), before);
    for side in &sides {
        repo.land(side);
    }
    assert_eq!(
        repo.files("main"),
        files([("left", b"left"), ("right", b"right")])
    );
}

/// A reader sees commits that jj rebased in memory. No client uploaded them, so
/// work on top of one has to bring it to the bucket.
#[test]
fn work_on_a_commit_that_only_the_merge_of_the_heads_made_is_durable() {
    for publish in ["bookmark", "land", "snapshot"] {
        let bucket = Bucket::new();
        let repo = bucket.open();
        let old = repo.commit(&[], "base", vec![write("base", b"old")]);
        repo.set_bookmark_sync("base", &old, &ADMIN).unwrap();
        let edit = repo.commit(&[&old], "edit", vec![write("base", b"new\x00\xff")]);
        let amended = repo.amend(&old, &edit, "base");
        let child = repo.commit(&[&old], "child", vec![write("child", b"child\xff")]);
        let [old, amended, child] =
            [old, amended, child].map(|id| repo.resolve_rev_to_commit(&id).unwrap());
        let base = repo.load_head_repo().unwrap();
        repo.faults.fail_reconciles(2);
        repo.publish_as_client(&base, |tx| {
            tx.set_rewritten_commit(old.id().clone(), amended.id().clone());
            pollster::block_on(tx.add_head(&amended)).unwrap();
            pollster::block_on(tx.rebase_descendants()).unwrap();
        });
        repo.publish_as_client(&base, |tx| set_bookmark(tx, "child", &child));
        assert_eq!(repo.get_heads_sync().unwrap().heads.len(), 2);

        let rebased = repo.bookmark("child").unwrap();

        assert_ne!(rebased, child.id().hex());
        // An attempt that did not reach the index must not make the rebased
        // commit look like one that the bucket has.
        if publish != "snapshot" {
            repo.faults.fail_index_writes(1);
            repo.set_bookmark_sync("mine", &rebased, &ADMIN)
                .unwrap_err();
            repo.faults.fail_index_writes(1);
            repo.try_land(&rebased).unwrap_err();
        }
        let expected = files([("base", b"new\x00\xff"), ("child", b"child\xff")]);
        let rev = match publish {
            "bookmark" => {
                repo.set_bookmark_sync("mine", &rebased, &ADMIN).unwrap();
                rebased
            }
            "land" => repo.land(&rebased).landed_commit_id,
            _ => repo.commit(&[&rebased], "on top", vec![]),
        };
        assert_eq!(repo.files(&rev), expected, "{publish}");
        drop(repo);
        assert_eq!(bucket.open().files(&rev), expected, "{publish}");
    }
}
