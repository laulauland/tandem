//! What `land` puts on the target, by exact bytes and commit metadata.

use super::{files, land_request, objects, remove, write, Bucket, TestRepo, ADMIN};
use crate::land::{landed_from, record_of};
use crate::trees::same_files;
use crate::{InvalidRequest, LandConflict};
use futures::TryStreamExt as _;
use jj_lib::backend::CommitId;
use jj_lib::commit::Commit;
use jj_lib::evolution::walk_predecessors;
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;
use jj_lib::object_id::ObjectId as _;
use jj_lib::rewrite::CommitRewriter;
use jj_tandem_jj::proto_convert::commit_to_proto;
use jj_tandem_protocol::forge::{ForgeEvent, LandRequest};
use prost::Message as _;
use std::collections::BTreeMap;

pub(super) fn commit(repo: &TestRepo, rev: &str) -> Commit {
    repo.resolve_rev_to_commit(rev).unwrap()
}

pub(super) fn parents(repo: &TestRepo, rev: &str) -> Vec<String> {
    let commit = commit(repo, rev);
    commit.parent_ids().iter().map(|id| id.hex()).collect()
}

/// Upload a commit as a client does.
fn put_commit(repo: &TestRepo, commit: &jj_lib::backend::Commit) -> String {
    let bytes = commit_to_proto(commit).encode_to_vec();
    let (id, _) = repo.put_object_sync("commit", &bytes).unwrap();
    jj_lib::hex_util::encode_hex(&id)
}

/// `main` at a base commit, moved on by one commit, and the base's id.
pub(super) fn diverged_main(repo: &TestRepo) -> (String, String) {
    let base = repo.commit(&[], "base", vec![write("base.txt", b"base\n")]);
    repo.land(&base);
    let ahead = repo.commit(&[&base], "ahead", vec![write("ahead.txt", b"ahead\n")]);
    repo.land(&ahead);
    (base, ahead)
}

#[test]
fn landing_a_stack_keeps_every_commit_and_its_exact_files() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let (base, ahead) = diverged_main(&repo);
    let one = repo.commit(&[&base], "one", vec![write("one.txt", b"one\n")]);
    let two = repo.commit(&[&one], "two", vec![write("two.txt", b"two\n")]);

    let response = repo.land(&two);

    assert_eq!(response.previous_commit_id.as_deref(), Some(&ahead[..]));
    assert_eq!(repo.bookmark("main").unwrap(), response.landed_commit_id);
    drop(repo);
    for repo in [bucket.open(), bucket.open()] {
        let tip = commit(&repo, "main");
        assert_eq!(tip.description(), "two");
        assert_eq!(tip.change_id(), commit(&repo, &two).change_id());
        assert_eq!(response.change_id, tip.change_id().hex());
        let expected = files([
            ("ahead.txt", b"ahead\n"),
            ("base.txt", b"base\n"),
            ("one.txt", b"one\n"),
            ("two.txt", b"two\n"),
        ]);
        assert_eq!(repo.files("main"), expected);

        let middle = tip.parent_ids()[0].hex();
        assert_eq!(commit(&repo, &middle).description(), "one");
        let source = commit(&repo, &one);
        assert_eq!(commit(&repo, &middle).change_id(), source.change_id());
        assert_eq!(commit(&repo, &middle).author(), source.author());
        let landed = commit(&repo, &middle);
        let twice = [source.id().clone(), source.id().clone()];
        assert_eq!(landed.store_commit().predecessors, twice);
        let mut expected = expected;
        expected.remove("two.txt");
        assert_eq!(repo.files(&middle), expected);
        assert_eq!(parents(&repo, &middle), std::slice::from_ref(&ahead));
    }
}

#[test]
fn a_merge_inside_the_stack_stays_a_merge() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let (base, ahead) = diverged_main(&repo);
    let left = repo.commit(&[&base], "left", vec![write("left", b"l")]);
    let right = repo.commit(&[&base], "right", vec![write("right", b"r")]);
    let merge = repo.commit(&[&left, &right], "merge", vec![remove("base.txt")]);
    // A merge with an older main adds nothing that the target does not have.
    let synced = repo.commit(&[&merge, &base], "synced", vec![write("last", b"x")]);

    repo.land(&synced);

    let [merge] = &parents(&repo, "main")[..] else {
        panic!("the target is no second parent of a landed commit");
    };
    let sides = parents(&repo, merge);
    let descriptions: Vec<_> = sides
        .iter()
        .map(|id| commit(&repo, id).description().to_string())
        .collect();
    assert_eq!(descriptions, ["left", "right"]);
    assert!(sides.iter().all(|id| parents(&repo, id) == [ahead.clone()]));
    let expected = files([
        ("ahead.txt", b"ahead\n"),
        ("last", b"x"),
        ("left", b"l"),
        ("right", b"r"),
    ]);
    assert_eq!(repo.files("main"), expected);
}

#[test]
fn a_source_built_on_the_target_lands_unchanged() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let one = repo.commit(&[], "one", vec![write("one", b"1")]);
    let two = repo.commit(&[&one], "two", vec![write("two", b"2")]);
    assert_eq!(repo.land(&two).landed_commit_id, two, "no target yet");
    let three = repo.commit(&[&two], "three", vec![write("three", b"3")]);
    let side = repo.commit(&[&one], "side", vec![write("side", b"s")]);
    let merge = repo.commit(&[&three, &side], "merge", vec![]);
    assert_eq!(repo.land(&merge).landed_commit_id, merge);
    drop(repo);
    let expected = files([
        ("one", b"1"),
        ("side", b"s"),
        ("three", b"3"),
        ("two", b"2"),
    ]);
    assert_eq!(bucket.open().files("main"), expected);
}

#[test]
fn landing_what_the_target_has_changes_nothing() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let (base, ahead) = diverged_main(&repo);
    let one = repo.commit(&[&base], "one", vec![write("one", b"1")]);
    let two = repo.commit(&[&one], "two", vec![write("two", b"2")]);
    let landed = repo.land(&two);
    let mut events = repo.subscribe_forge_events();

    for source in [&base, &ahead, &one, &two, &landed.landed_commit_id] {
        let mut request = land_request(source);
        request.message = Some("ignored".to_string());
        let again = repo.land_sync(request, &ADMIN).unwrap();
        assert_eq!(again.landed_commit_id, landed.landed_commit_id);
        assert_eq!(again.change_id, landed.change_id);
        assert_eq!(
            again.previous_commit_id.as_ref(),
            Some(&landed.landed_commit_id)
        );
        assert_eq!(again.head_version, landed.head_version);
    }
    assert_eq!(repo.bookmark("main").unwrap(), landed.landed_commit_id);
    assert!(events.try_recv().is_err(), "nothing landed");

    let three = repo.commit(&[&two], "three", vec![write("three", b"3")]);
    let response = repo.land(&three);
    assert_eq!(
        parents(&repo, "main"),
        [landed.landed_commit_id],
        "the part of the stack that is already there must not land twice"
    );
    let mut landings = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let ForgeEvent::RepoLanded {
            landed_commit_id, ..
        } = event
        {
            landings.push(landed_commit_id);
        }
    }
    assert_eq!(landings, [response.landed_commit_id]);
}

#[test]
fn an_empty_commit_lands_but_a_commit_that_becomes_empty_does_not() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let (base, ahead) = diverged_main(&repo);
    let marker = repo.commit(&[&base], "marker", vec![]);
    let same = repo.commit(&[&marker], "same", vec![write("ahead.txt", b"ahead\n")]);

    let mut request = land_request(&same);
    request.message = Some("for the tip only".to_string());
    let response = repo.land_sync(request, &ADMIN).unwrap();

    let tip = commit(&repo, "main");
    assert_eq!(
        tip.description(),
        "marker",
        "the tip and its message are gone"
    );
    assert_eq!(tip.change_id(), commit(&repo, &marker).change_id());
    assert_eq!(response.change_id, tip.change_id().hex());
    assert_eq!(parents(&repo, "main"), [ahead]);
}

#[test]
fn a_message_describes_only_the_tip() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let land_as = |source: &str, message: &str| {
        let mut request = land_request(source);
        request.message = Some(message.to_string());
        repo.land_sync(request, &ADMIN).unwrap().landed_commit_id
    };
    let one = repo.commit(&[], "one", vec![write("one", b"1")]);
    let two = repo.commit(&[&one], "two", vec![write("two", b"2")]);
    assert_eq!(land_as(&two, "two"), two, "the description is the same");

    let mut old = commit(&repo, &two).store_commit().as_ref().clone();
    old.description = "old".to_string();
    old.committer.timestamp.timestamp.0 = 1_000_000_000_000;
    old.parents = vec![commit(&repo, &two).id().clone()];
    let old = put_commit(&repo, &old);
    assert_eq!(land_as(&old, "old"), old, "nor is the committer refreshed");
    let two = old;

    let three = repo.commit(&[&two], "three", vec![write("three", b"3")]);
    let landed = land_as(&three, "landed three");
    assert_eq!(commit(&repo, &landed).description(), "landed three");
    assert_eq!(
        commit(&repo, &landed).change_id(),
        commit(&repo, &three).change_id()
    );
    assert_eq!(
        parents(&repo, &landed),
        std::slice::from_ref(&two),
        "ancestors keep their ids"
    );

    let four = repo.commit(&[&two], "four", vec![write("four", b"4")]);
    let five = repo.commit(&[&four], "five", vec![write("five", b"5")]);
    let landed = land_as(&five, "landed five");
    assert_eq!(commit(&repo, &landed).description(), "landed five");
    let parent = parents(&repo, &landed);
    assert_eq!(commit(&repo, &parent[0]).description(), "four");
    assert_eq!(repo.files("main").len(), 5);

    let mut root = land_request(&repo.root_commit_id());
    root.message = Some("no".to_string());
    root.target_bookmark = Some("new".to_string());
    let error = repo.land_sync(root, &ADMIN).unwrap_err();
    assert!(error.is::<InvalidRequest>(), "{error:#}");
}

#[test]
fn only_a_conflict_that_the_tip_still_has_refuses_the_land() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let base = repo.commit(
        &[],
        "base",
        vec![write("a", b"base\n"), write("b", b"base\n")],
    );
    repo.land(&base);
    let target = repo.commit(
        &[&base],
        "target",
        vec![write("a", b"target\n"), write("b", b"target\n")],
    );
    repo.land(&target);
    let both = repo.commit(
        &[&base],
        "both",
        vec![write("a", b"source\n"), write("b", b"source\n")],
    );
    let version = repo.get_heads_sync().unwrap().version;

    let error = repo.try_land(&both).unwrap_err();
    let conflict = error.downcast_ref::<LandConflict>().unwrap();
    assert_eq!(conflict.conflicted_paths, ["a", "b"]);
    assert_eq!(repo.bookmark("main").unwrap(), target);
    assert_eq!(repo.get_heads_sync().unwrap().version, version);
    assert_eq!(repo.budget.used(), 0);

    // jj applies "back to the base bytes" to the conflict, which leaves the
    // target's bytes: the stack as a whole no longer changes these files.
    let undone = repo.commit(
        &[&both],
        "undone",
        vec![
            write("a", b"base\n"),
            write("b", b"base\n"),
            write("c", b"new\n"),
        ],
    );
    let response = repo.land(&undone);
    assert!(!response.has_conflict);
    assert!(response.conflicted_paths.is_empty());
    let intermediate = parents(&repo, "main").remove(0);
    drop(repo);
    let cold = bucket.open();
    let expected = files([("a", b"target\n"), ("b", b"target\n"), ("c", b"new\n")]);
    assert_eq!(cold.files("main"), expected);
    let intermediate = commit(&cold, &intermediate);
    assert_eq!(intermediate.description(), "both");
    assert!(intermediate.has_conflict(), "history keeps the conflict");
    assert_eq!(intermediate.parent_ids()[0].hex(), target);
}

#[test]
fn a_conflict_lands_on_request_and_survives_a_cold_start() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let base = repo.commit(&[], "base", vec![write("a", b"base\n")]);
    repo.land(&base);
    repo.land(&repo.commit(&[&base], "target", vec![write("a", b"target\n")]));
    let source = repo.commit(&[&base], "source", vec![write("a", b"source\n")]);
    let request = LandRequest {
        allow_conflicts: Some(true),
        ..land_request(&source)
    };
    let response = repo.land_sync(request, &ADMIN).unwrap();
    assert!(response.has_conflict);
    assert_eq!(response.conflicted_paths, ["a"]);
    let warm = commit(&repo, "main");
    drop(repo);
    let cold = bucket.open();
    let cold = commit(&cold, "main");
    assert_eq!(cold.id(), warm.id());
    assert_eq!(cold.tree_ids(), warm.tree_ids());
    assert!(cold.has_conflict());
}

/// Git needs a side of the conflict on disk to write such a commit. A server
/// that starts from a checkpoint has none, and a client that only describes a
/// conflicted commit does not upload the trees again.
#[test]
fn a_conflicted_commit_is_accepted_when_its_trees_are_only_in_the_bucket() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let base = repo.commit(&[], "base", vec![write("a", b"base\n")]);
    repo.land(&base);
    repo.land(&repo.commit(&[&base], "target", vec![write("a", b"target\n")]));
    let source = repo.commit(&[&base], "source", vec![write("a", b"source\n")]);
    let request = LandRequest {
        allow_conflicts: Some(true),
        ..land_request(&source)
    };
    repo.land_sync(request, &ADMIN).unwrap();
    let mut described = commit(&repo, "main").store_commit().as_ref().clone();
    described.description = "described".to_string();
    repo.compact_sync(true).unwrap();
    drop(repo);

    let cold = bucket.open();
    let id = put_commit(&cold, &described);
    cold.set_bookmark_sync("described", &id, &ADMIN).unwrap();
    drop(cold);
    let cold = commit(&bucket.open(), "described");
    assert_eq!(cold.description(), "described");
    assert_eq!(cold.tree_ids(), &described.root_tree);
    assert!(cold.has_conflict());
}

/// Every conflicted tree is new here. Replay must accept both orders of the
/// commit and its trees.
#[test]
fn replay_accepts_a_conflicted_commit_recorded_before_its_trees() {
    let source = Bucket::new();
    let repo = source.open();
    let sides = ["left\n", "right\n"].map(|text| {
        let id = repo.commit(&[], text, vec![write("a", text.as_bytes())]);
        repo.commit(&[&id], "more", vec![write(text.trim(), b"x")])
    });
    let merge = repo.commit(&[&sides[0], &sides[1]], "merge", vec![]);
    assert!(commit(&repo, &merge).has_conflict());
    let entries = repo.entries_added_by(|| {
        repo.set_bookmark_sync("merge", &merge, &ADMIN).unwrap();
    });
    let [entry] = &entries[..] else {
        panic!("one entry, not {}", entries.len());
    };
    let mut records = objects(entry);
    records.sort_by_key(|record| record.kind != jj_tandem_wal::RecordKind::Commit);

    let other = Bucket::new();
    let other = other.open();
    other.replay_contents(&records).unwrap();
    other.replay_commits(&records).unwrap();
    let replayed = other.commit_by_hex(&merge).unwrap();
    assert_eq!(replayed.tree_ids(), commit(&repo, &merge).tree_ids());
}

/// jj refreshes the author of a commit with no description or no author name
/// when it rewrites one. A land must not.
#[test]
fn a_land_does_not_change_any_author() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let (base, _) = diverged_main(&repo);
    let plain = repo.commit(&[&base], "", vec![]);
    let mut backdated = commit(&repo, &plain).store_commit().as_ref().clone();
    backdated.author.timestamp.timestamp.0 = 1_000_000_000_000;
    let id = put_commit(&repo, &backdated);
    let tip = repo.commit(&[&id], "tip", vec![write("x", b"x")]);
    repo.land(&tip);
    let landed = commit(&repo, &parents(&repo, "main")[0]);
    assert_eq!(landed.change_id(), &backdated.change_id);
    assert_eq!(landed.author(), &backdated.author);
}

/// The descriptions of `main`, tip first.
fn log(repo: &TestRepo) -> Vec<String> {
    let mut at = commit(repo, "main");
    let mut log = Vec::new();
    while !at.parent_ids().is_empty() {
        log.push(at.description().to_string());
        at = commit(repo, &at.parent_ids()[0].hex());
    }
    log
}

/// The second land would otherwise apply "one" to the bytes of "two".
#[test]
fn a_stack_that_edits_one_file_twice_lands_once() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let (base, _) = diverged_main(&repo);
    let one = repo.commit(&[&base], "one", vec![write("f", b"1")]);
    let two = repo.commit(&[&one], "two", vec![write("f", b"2")]);
    let marker = repo.commit(&[&two], "marker", vec![]);
    let first = repo.land(&marker);

    let second = repo.land(&marker);
    assert_eq!(second.landed_commit_id, first.landed_commit_id);
    assert_eq!(second.head_version, first.head_version);
    let three = repo.commit(&[&marker], "three", vec![write("f", b"3")]);
    let third = repo.land(&three);
    assert_eq!(parents(&repo, "main"), [first.landed_commit_id]);
    assert_eq!(repo.land(&three).landed_commit_id, third.landed_commit_id);
    assert_eq!(
        log(&repo),
        ["three", "marker", "two", "one", "ahead", "base"]
    );
    assert_eq!(repo.files("main")["f"], b"3");
}

#[test]
fn a_change_reverted_on_the_target_stays_reverted() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let base = repo.commit(&[], "base", vec![]);
    repo.land(&repo.commit(&[&base], "first", vec![write("p", b"p")]));
    // The target has a part of the commit already, so what lands is less than
    // the commit. Only the record says that all of it is there.
    let one = repo.commit(&[&base], "one", vec![write("f", b"1"), write("p", b"p")]);
    let landed = repo.land(&one).landed_commit_id;
    let revert = repo.commit(&[&landed], "revert", vec![remove("f"), remove("p")]);
    repo.land(&revert);

    assert_eq!(repo.land(&one).landed_commit_id, revert);
    let two = repo.commit(&[&one], "two", vec![write("g", b"2")]);
    repo.land(&two);
    assert_eq!(log(&repo), ["two", "revert", "one", "first", "base"]);
    assert_eq!(repo.files("main"), files([("g", b"2")]));
}

/// What the amendment repeats is there already. Another value for the same line
/// is a conflict, although it was made from the one that landed.
#[test]
fn an_amended_commit_lands_as_jj_rebases_it() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let (base, _) = diverged_main(&repo);
    let one = repo.commit(&[&base], "one", vec![write("f", b"1")]);
    let landed = repo.land(&one).landed_commit_id;
    let reworded = repo.amend(&one, &one, "reworded");
    assert_eq!(repo.land(&reworded).landed_commit_id, landed);

    let edit = repo.commit(&[&one], "edit", vec![write("g", b"2")]);
    let more = repo.amend(&one, &edit, "more");
    let mut expected = repo.files("main");
    expected.extend(files([("g", b"2")]));
    assert_eq!(land_as_jj_rebase(&repo, &more), Some(expected));
    assert_eq!(log(&repo), ["more", "one", "ahead", "base"]);

    let edit = repo.commit(&[&one], "edit", vec![write("f", b"2")]);
    let other = repo.amend(&one, &edit, "other");
    assert_eq!(land_as_jj_rebase(&repo, &other), None);
}

#[test]
fn an_amendment_that_adds_back_a_deleted_file_is_not_skipped() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let base = repo.commit(&[], "base", vec![write("base", b"b")]);
    repo.land(&base);
    let file = repo.commit(&[&base], "file", vec![write("f", b"1")]);
    repo.land(&file);
    let one = repo.commit(&[&base], "one", vec![write("g", b"2")]);
    let landed = repo.land(&one).landed_commit_id;
    let delete = repo.commit(&[&landed], "delete", vec![remove("f")]);
    repo.land(&delete);

    let edit = repo.commit(&[&one], "edit", vec![write("f", b"1")]);
    let amended = repo.amend(&one, &edit, "one and the file");
    let second = repo.land(&amended).landed_commit_id;

    let expected = files([("base", b"b"), ("f", b"1"), ("g", b"2")]);
    assert_eq!(repo.files("main"), expected);
    assert_eq!(repo.land(&amended).landed_commit_id, second);
    drop(repo);
    let cold = bucket.open();
    assert_eq!(cold.files("main"), expected);
    assert_eq!(cold.land(&amended).landed_commit_id, second);
}

#[test]
fn each_of_two_commits_of_one_change_stays_reverted() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let (base, _) = diverged_main(&repo);
    let one = repo.commit(&[&base], "one", vec![write("f", b"1")]);
    let edit = repo.commit(&[&one], "edit", vec![write("g", b"2")]);
    let two = repo.amend_onto(&[&one], &one, &edit, "two");
    let landed = repo.land(&two).landed_commit_id;
    assert_eq!(log(&repo), ["two", "one", "ahead", "base"]);
    let revert = repo.commit(&[&landed], "revert", vec![remove("f"), remove("g")]);
    repo.land(&revert);

    assert_eq!(repo.land(&two).landed_commit_id, revert);
    let three = repo.commit(&[&two], "three", vec![write("h", b"3")]);
    repo.land(&three);
    let expected = files([
        ("ahead.txt", b"ahead\n"),
        ("base.txt", b"base\n"),
        ("h", b"3"),
    ]);
    assert_eq!(repo.files("main"), expected);
}

/// The merge lands on one parent, which has the same conflict with its sides
/// in another order. That is no change, so the merge has nothing to add.
#[test]
fn a_conflict_with_its_sides_swapped_is_no_change() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let (base, ahead) = diverged_main(&repo);
    let one = repo.commit(&[&base], "one", vec![write("f", b"1")]);
    let two = repo.commit(&[&ahead], "two", vec![write("f", b"2")]);
    repo.land(&two);
    let merge = repo.commit(&[&one, &two], "merge", vec![write("g", b"g")]);
    let same = repo.commit(&[&two], "same", vec![write("g", b"g")]);
    repo.land(&same);
    let settle = repo.commit(&[&merge], "settle", vec![write("f", b"3")]);

    repo.land(&settle);
    let expected = ["settle", "one", "same", "two", "ahead", "base"];
    assert_eq!(log(&repo), expected);
    assert_eq!(repo.files("main")["f"], b"3");
}

#[test]
fn a_conflict_equals_only_one_with_the_same_sides_and_bases() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let trees = [b"1", b"2", b"3", b"4"].map(|text| {
        let id = repo.commit(&[], "side", vec![write("f", text)]);
        commit(&repo, &id).tree()
    });
    let conflict = |terms: [usize; 3]| {
        let terms = terms.map(|term| (trees[term].clone(), String::new()));
        pollster::block_on(MergedTree::merge(Merge::from_vec(terms.to_vec()))).unwrap()
    };
    // Sides stand at the ends, and their base between them.
    let one = conflict([0, 1, 2]);
    assert!(same_files(&one, &conflict([2, 1, 0])).unwrap());
    let side_is_base = conflict([0, 2, 1]);
    let other_base = conflict([0, 3, 2]);
    assert!(!same_files(&one, &side_is_base).unwrap());
    assert!(!same_files(&one, &other_base).unwrap());
    assert!(!same_files(&one, &trees[0]).unwrap());
}

#[test]
fn the_diff_of_a_merge_shows_only_what_the_merge_changed() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let base = repo.commit(&[], "base", vec![write("base", b"b")]);
    let sides =
        ["f", "g"].map(|name| repo.commit(&[&base], name, vec![write(name, name.as_bytes())]));
    let merge = repo.commit(&[&sides[0], &sides[1]], "merge", vec![]);
    let edited = repo.commit(&[&sides[0], &sides[1]], "edited", vec![write("h", b"h")]);
    let paths = |rev: &str| -> Vec<String> {
        let diff = repo.diff_sync(None, rev, None).unwrap();
        diff.files.into_iter().map(|file| file.path).collect()
    };
    assert_eq!(paths(&merge), [""; 0], "both sides are only in shards");
    assert_eq!(paths(&edited), ["h"]);
    repo.land(&edited);
    assert_eq!(paths("main"), ["h"]);
}

/// "add" was dropped because the target had the file, so it has no record of
/// its own. It landed all the same, because "drop" did.
#[test]
fn landing_again_does_not_bring_back_a_file_that_the_stack_removed() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let base = repo.commit(&[], "base", vec![]);
    repo.land(&repo.commit(&[&base], "first", vec![write("f", b"1")]));
    let add = repo.commit(&[&base], "add", vec![write("f", b"1")]);
    let tip = repo.commit(&[&add], "drop", vec![remove("f"), write("g", b"2")]);
    let first = repo.land(&tip);
    assert_eq!(repo.files("main"), files([("g", b"2")]));

    let again = repo.land(&tip);
    assert_eq!(again.landed_commit_id, first.landed_commit_id);
    assert_eq!(again.head_version, first.head_version);
    let next = repo.commit(&[&tip], "next", vec![write("h", b"3")]);
    repo.land(&next);
    assert_eq!(log(&repo), ["next", "drop", "first", "base"]);
    assert_eq!(repo.files("main"), files([("g", b"2"), ("h", b"3")]));
}

/// jj names the old commit as the predecessor of each part of a split. That is
/// not a record of a land: the other part may never have landed.
#[test]
fn a_commit_that_a_client_split_still_lands_whole() {
    for message in [None, Some("reworded".to_string())] {
        let bucket = Bucket::new();
        let repo = bucket.open();
        let base = repo.commit(&[], "base", vec![]);
        repo.land(&base);
        let whole = repo.commit(&[&base], "whole", vec![write("f", b"1"), write("g", b"2")]);
        let part = repo.commit(&[&base], "part", vec![write("f", b"1")]);
        let part = repo.amend(&whole, &part, "part");
        let whole_id = commit(&repo, &whole).id().clone();
        let split = commit(&repo, &part);
        assert_eq!(split.store_commit().predecessors, [whole_id]);
        let request = LandRequest {
            message,
            ..land_request(&part)
        };
        repo.land_sync(request, &ADMIN).unwrap();
        assert_eq!(repo.files("main"), files([("f", b"1")]));

        repo.land(&whole);
        assert_eq!(repo.files("main"), files([("f", b"1"), ("g", b"2")]));
    }
}

/// The sources of a land may be gone from the server. Nothing that reads the
/// landed commits may need them, and the records still count when a client that
/// has the sources brings them back below its next commit.
#[test]
fn landed_commits_do_not_need_their_sources() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let (base, _) = diverged_main(&repo);
    let one = repo.commit(&[&base], "one", vec![write("f", b"1")]);
    let first = repo.land(&one).landed_commit_id;
    let two = repo.commit(&[&one], "two", vec![write("f", b"2")]);
    repo.land(&two);
    let three = commit(
        &repo,
        &repo.commit(&[&two], "three", vec![write("f", b"3")]),
    );
    let mut client_objects = vec![("file", b"3".to_vec())];
    for source in [&one, &two, &three.id().hex()] {
        let source = commit(&repo, source);
        let read = |kind, id: &[u8]| (kind, repo.get_object_sync(kind, id).unwrap());
        let trees = source.tree_ids();
        client_objects.extend(trees.iter().map(|tree| read("tree", tree.as_bytes())));
        client_objects.push(read("commit", source.id().as_bytes()));
    }
    let [one_id, two_id] = [&one, &two].map(|id| commit(&repo, id).id().clone());
    drop(repo);
    bucket.forget_workspaces();

    let repo = bucket.open();
    repo.compact_sync(true).unwrap();
    drop(repo);
    let repo = bucket.open();
    for source in [&one, &two] {
        assert!(repo.commit_by_hex(source).is_err(), "{source} is gone");
    }
    let tip = commit(&repo, "main");
    assert_eq!(tip.store_commit().predecessors, [two_id.clone(), two_id]);
    let landed = commit(&repo, &first);
    assert_eq!(landed.store_commit().predecessors, [one_id.clone(), one_id]);
    let head = repo.load_head_repo().unwrap();
    let evolution: Vec<_> = pollster::block_on(
        walk_predecessors(&head, &[tip.id().clone(), landed.id().clone()]).try_collect(),
    )
    .unwrap();
    assert_eq!(evolution.len(), 2);
    assert_eq!(repo.files("main")["f"], b"2");

    for (kind, bytes) in &client_objects {
        repo.put_object_sync(kind, bytes).unwrap();
    }
    repo.land(&three.id().hex());
    assert_eq!(repo.files("main")["f"], b"3");
    assert_eq!(log(&repo), ["three", "two", "one", "ahead", "base"]);
}

/// What landed on `main` lands on another bookmark, also under a new message.
/// There, too, the commit that it landed from is known.
#[test]
fn a_landed_commit_lands_on_another_bookmark_once() {
    for message in [None, Some("renamed".to_string())] {
        let bucket = Bucket::new();
        let repo = bucket.open();
        let one = repo.commit(&[], "one", vec![write("f", b"1")]);
        repo.land(&one);
        repo.set_bookmark_sync("release", &one, &ADMIN).unwrap();
        let edit = repo.commit(&[&one], "edit", vec![write("g", b"2")]);
        let two = repo.amend(&one, &edit, "two");
        let on_main = repo.land(&two).landed_commit_id;
        let land = |source: &str, message| {
            let request = LandRequest {
                target_bookmark: Some("release".to_string()),
                message,
                ..land_request(source)
            };
            repo.land_sync(request, &ADMIN).unwrap().landed_commit_id
        };
        let landed = land(&on_main, message);
        assert_eq!(repo.files("release"), files([("f", b"1"), ("g", b"2")]));
        assert_eq!(land(&on_main, None), landed);
    }
}

/// The user merges `main`, where "one" landed and was reverted, into the stack
/// that still has the original of "one".
#[test]
fn a_merge_of_a_landed_commit_with_the_target_keeps_the_revert() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let (base, _) = diverged_main(&repo);
    let one = repo.commit(&[&base], "one", vec![write("f", b"1")]);
    let landed = repo.land(&one).landed_commit_id;
    let merge = repo.commit(&[&one, &landed], "merge", vec![write("g", b"2")]);
    let revert = repo.commit(&[&landed], "revert", vec![remove("f")]);
    repo.land(&revert);

    repo.land(&merge);
    assert_eq!(log(&repo), ["merge", "revert", "one", "ahead", "base"]);
    assert!(!repo.files("main").contains_key("f"));
    assert_eq!(repo.files("main")["g"], b"2");
}

/// What `jj rebase` makes of one commit on `main`.
fn jj_rebase(repo: &TestRepo, source: &str) -> Commit {
    let mut tx = repo.load_head_repo().unwrap().start_transaction();
    let source = commit(repo, source);
    pollster::block_on(tx.repo_mut().add_head(&source)).unwrap();
    let onto = commit(repo, "main").id().clone();
    let rewriter = CommitRewriter::new(tx.repo_mut(), source, vec![onto]);
    let builder = pollster::block_on(rewriter.rebase()).unwrap().detach();
    pollster::block_on(builder.write_hidden()).unwrap()
}

/// Land `source`, which must do what `jj rebase` does. Returns the files of
/// `main`, or nothing if both say that there is a conflict.
pub(super) fn land_as_jj_rebase(
    repo: &TestRepo,
    source: &str,
) -> Option<BTreeMap<String, Vec<u8>>> {
    let plain = jj_rebase(repo, source);
    let result = repo.try_land(source);
    if plain.has_conflict() {
        assert!(result.unwrap_err().is::<LandConflict>());
        return None;
    }
    result.unwrap();
    assert_eq!(repo.files("main"), repo.files(&plain.id().hex()));
    Some(repo.files("main"))
}

/// The commit with the record of the land is no longer on `main`.
#[test]
fn a_retry_after_a_client_amended_the_landed_commit_is_a_plain_rebase() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let (base, _) = diverged_main(&repo);
    let one = repo.commit(&[&base], "one", vec![write("f", b"bug\n")]);
    let landed = repo.land(&one).landed_commit_id;
    let edit = repo.commit(&[&landed], "edit", vec![write("f", b"fixed\n")]);
    let fixed = repo.amend(&landed, &edit, "one");
    repo.set_bookmark_sync("main", &fixed, &ADMIN).unwrap();
    assert_eq!(land_as_jj_rebase(&repo, &one), None);
    assert_eq!(repo.files("main")["f"], b"fixed\n");
}

/// A server of v0.5.0 named the source once, as every jj rewrite does.
#[test]
fn a_land_by_an_older_server_is_no_record() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let (base, ahead) = diverged_main(&repo);
    let one = repo.commit(&[&base], "one", vec![write("f", b"1")]);
    let rebased = repo.commit(&[&ahead], "one", vec![write("f", b"1")]);
    let landed = repo.amend_onto(&[&ahead], &one, &rebased, "one");
    repo.set_bookmark_sync("main", &landed, &ADMIN).unwrap();
    assert_eq!(repo.land(&one).landed_commit_id, landed);
    repo.land(&repo.commit(&["main"], "revert", vec![remove("f")]));
    assert_eq!(land_as_jj_rebase(&repo, &one).unwrap()["f"], b"1");
}

/// jj keeps the files of a merge whose parents look the same after a rebase.
/// They must not depend on whether the landed merge names the target's side.
#[test]
fn a_merge_with_an_older_target_keeps_its_files() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let base = repo.commit(&[], "base", vec![]);
    let add = repo.commit(&[&base], "add", vec![write("f", b"1")]);
    let edits = vec![remove("f"), write("h", b"3")];
    let undo = repo.commit(&[&add], "undo", edits);
    let same = repo.commit(&[&base], "same", vec![write("f", b"1")]);
    let merge = repo.commit(&[&undo, &same], "merge", vec![write("g", b"2")]);
    assert_eq!(repo.files(&merge)["f"], b"1");
    // `undo` looks the same on this, so jj keeps the files of the merge. It would
    // not with this commit as a parent of the merge.
    repo.land(&repo.commit(&[&same], "ahead", vec![write("h", b"3")]));

    repo.land(&merge);
    let expected = files([("f", b"1"), ("g", b"2"), ("h", b"3")]);
    assert_eq!(repo.files("main"), expected);
    assert_eq!(log(&repo), ["merge", "undo", "ahead", "same", "base"]);
}

#[test]
fn a_merge_with_a_side_that_landed_does_not_bring_it_back() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let (base, _) = diverged_main(&repo);
    let one = repo.commit(&[&base], "one", vec![write("f", b"1")]);
    repo.land(&one);
    let two = repo.commit(&[&base], "two", vec![write("g", b"2")]);
    let merge = repo.commit(&[&one, &two], "merge", vec![write("h", b"3")]);
    let mut expected = repo.files("main");
    expected.extend(files([("g", b"2"), ("h", b"3")]));

    repo.land(&merge);
    assert_eq!(repo.files("main"), expected);
    let landed = log(&repo);
    assert_eq!(landed[..3], ["merge", "two", "one"]);
    assert_eq!(landed.iter().filter(|name| *name == "one").count(), 1);
}

#[test]
fn a_record_of_a_land_reads_back_and_nothing_else_is_one() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let base = repo.commit(&[], "base", vec![]);
    let [one, two] = [1, 2].map(|byte| CommitId::new(vec![byte; 20]));
    let read = |predecessors: Vec<CommitId>| {
        let mut written = commit(&repo, &base).store_commit().as_ref().clone();
        written.predecessors = predecessors;
        landed_from(&commit(&repo, &put_commit(&repo, &written)))
    };
    assert_eq!(read(record_of(&one)), Some(one.clone()));
    for client in [
        vec![],
        vec![one.clone()],
        vec![one.clone(), two.clone()],
        vec![one.clone(), one.clone(), two.clone()],
        vec![two, one.clone(), one],
    ] {
        assert_eq!(read(client), None);
    }
}
