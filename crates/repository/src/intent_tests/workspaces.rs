//! What the server makes of the saves of a workspace, and what its next land
//! then puts on the target.

use super::land::{commit, diverged_main, land_as_jj_rebase, parents};
use super::{files, land_request, remove, write, Bucket, TestRepo, ADMIN};
use jj_lib::object_id::ObjectId as _;
use jj_tandem_protocol::forge::{
    DescribeRequest, FileChange, LandRequest, NewCommitRequest, RebaseRequest, SnapshotRequest,
    SquashRequest,
};

/// Save files as an agent does over HTTP: always in one workspace.
pub(super) fn save(repo: &TestRepo, changes: Vec<FileChange>) -> String {
    save_in(repo, "agent", None, changes)
}

pub(super) fn save_in(
    repo: &TestRepo,
    workspace: &str,
    description: Option<&str>,
    changes: Vec<FileChange>,
) -> String {
    let request = SnapshotRequest {
        expected_version: None,
        base_rev: Some("main".to_string()),
        description: description.map(str::to_string),
        sparse_paths: None,
        changes,
    };
    let saved = repo.snapshot_workspace_sync(workspace, &request, &ADMIN);
    saved.unwrap().commit_id
}

/// `C` landed as another commit, on a bookmark that moved. The workspace stays
/// on `C`, where its files are.
#[test]
fn a_save_after_a_land_starts_a_new_change_on_the_landed_commit() {
    for target in ["main", "release"] {
        for restart in [false, true] {
            let bucket = Bucket::new();
            let mut repo = bucket.open();
            let (base, _) = diverged_main(&repo);
            repo.set_bookmark_sync("release", &commit(&repo, "main").id().hex(), &ADMIN)
                .unwrap();
            let request = NewCommitRequest {
                expected_version: None,
                parents: Some(vec![base]),
                description: Some("one".to_string()),
            };
            repo.new_workspace_commit_sync("agent", &request, &ADMIN)
                .unwrap();
            let old = save(&repo, vec![write("f", b"1"), write("g", b"1")]);
            let request = LandRequest {
                target_bookmark: Some(target.to_string()),
                ..land_request("workspace:agent")
            };
            let landed = repo.land_sync(request.clone(), &ADMIN).unwrap();
            assert_ne!(landed.landed_commit_id, old, "it landed as another");
            if restart {
                repo.compact_sync(true).unwrap();
                drop(repo);
                repo = bucket.open();
            }
            assert_eq!(save(&repo, vec![]), old, "nothing was saved");
            assert_eq!(save_in(&repo, "agent", Some("one"), vec![]), old);

            let new = save_in(
                &repo,
                "agent",
                Some("two"),
                vec![write("f", b"2"), remove("g")],
            );
            assert_eq!(parents(&repo, &new), [old.clone()]);
            let [old, new] = [&old, &new].map(|id| commit(&repo, id));
            assert_ne!(new.change_id(), old.change_id());
            assert_eq!(new.description(), "two");
            assert_eq!(new.store_commit().predecessors, []);
            let expected = files([("base.txt", b"base\n"), ("f", b"2")]);
            assert_eq!(repo.files("workspace:agent"), expected);

            let amended = commit(&repo, &save(&repo, vec![write("h", b"3")]));
            assert_eq!(amended.change_id(), new.change_id());
            assert_eq!(amended.parent_ids(), [old.id().clone()]);
            assert_eq!(amended.description(), "two");
            repo.land_sync(request, &ADMIN).unwrap();
            let mut expected = expected;
            expected.extend(files([("ahead.txt", b"ahead\n"), ("h", b"3")]));
            assert_eq!(repo.files(target), expected);
            assert_eq!(parents(&repo, target), [landed.landed_commit_id]);

            let next = commit(&repo, &save(&repo, vec![write("h", b"4")]));
            assert_eq!(next.parent_ids(), [amended.id().clone()]);
            assert_eq!(next.description(), "");
        }
    }
}

/// `release` gets both commits, because it has neither.
#[test]
fn a_save_after_a_land_loses_nothing_on_another_bookmark() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let (base, _) = diverged_main(&repo);
    repo.set_bookmark_sync("release", &base, &ADMIN).unwrap();
    save(&repo, vec![write("f", b"1"), write("g", b"1")]);
    repo.land("workspace:agent");
    save(&repo, vec![write("f", b"2")]);
    let request = LandRequest {
        target_bookmark: Some("release".to_string()),
        ..land_request("workspace:agent")
    };
    repo.land_sync(request, &ADMIN).unwrap();
    let released = repo.files("release");
    assert_eq!([&released["f"], &released["g"]], [b"2", b"1"]);
}

/// A commit that never landed is amended, also when another version of its
/// change is on `main`, or when `main` went back to before it.
#[test]
fn a_save_amends_a_commit_that_did_not_land() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    repo.land(&repo.commit(&[], "base", vec![]));
    let one = save(&repo, vec![write("f", b"1")]);
    let two = save(&repo, vec![write("g", b"1")]);
    let base = repo.bookmark("main").unwrap();
    repo.set_bookmark_sync("main", &one, &ADMIN).unwrap();
    let three = save(&repo, vec![write("g", b"2")]);
    for id in [&two, &three] {
        assert_eq!(parents(&repo, id), std::slice::from_ref(&base));
        assert_eq!(
            commit(&repo, id).change_id(),
            commit(&repo, &one).change_id()
        );
    }
}

/// A client published only a commit on top of it. An amendment would leave the
/// old version visible below that commit.
#[test]
fn a_save_does_not_amend_a_commit_below_a_published_one() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    diverged_main(&repo);
    let one = save(&repo, vec![write("f", b"1")]);
    let child = commit(&repo, &repo.commit(&[&one], "child", vec![]));
    let head = repo.load_head_repo().unwrap();
    for record in repo.stage_commits(&child, &head).unwrap().records() {
        let kind = crate::bucket::object_kind_for_record(record.kind).unwrap();
        repo.put_object_sync(kind, &record.data).unwrap();
    }
    repo.publish_as_client(&head, |tx| {
        pollster::block_on(tx.add_head(&child)).unwrap();
    });
    let two = save(&repo, vec![write("f", b"2")]);
    assert_eq!(parents(&repo, &two), [one]);
}

/// One agent lands `f=1 g=1`, then an edit of `edited`. Somebody reverts one or
/// both of these. The agent did not see that, and does not undo it.
#[test]
fn a_fix_after_a_revert_lands_only_the_fix() {
    for edited in ["f", "g"] {
        let other = if edited == "f" { "g" } else { "f" };
        for revert in [
            vec![remove("f"), remove("g")],
            vec![remove(other)],
            vec![write(edited, b"1")],
        ] {
            let bucket = Bucket::new();
            let repo = bucket.open();
            repo.land(&repo.commit(&[], "base", vec![]));
            save(&repo, vec![write("f", b"1"), write("g", b"1")]);
            repo.land("workspace:agent");
            save(&repo, vec![write(edited, b"2")]);
            repo.land("workspace:agent");
            repo.land(&repo.commit(&["main"], "revert", revert));
            let mut expected = repo.files("main");
            expected.extend(files([("h", b"3")]));
            save(&repo, vec![write("h", b"3")]);
            repo.land("workspace:agent");
            assert_eq!(repo.files("main"), expected);
        }
    }
}

/// A cold start waits for the oldest shard before it applies a commit. It must
/// not hold the files of all the others until then: each shard has every file.
#[test]
fn recovery_writes_the_files_of_a_shard_before_it_reads_the_next() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    diverged_main(&repo);
    let cold = bucket.open();
    let one = save(&repo, vec![write("f", b"1")]);
    repo.land("workspace:agent");
    let two = save(&repo, vec![write("f", b"2")]);
    assert_eq!(parents(&repo, &two), std::slice::from_ref(&one));
    let (file, _) = repo.write_object_sync("file", b"2").unwrap();
    bucket.forget_shard(&one);

    let recover = || cold.recover_workspace_commit_chain(&two, &mut Default::default());
    assert!(cold.get_object_sync("file", &file).is_err());
    let error = format!("{:#}", recover().unwrap_err());
    assert!(error.contains(&one), "{error}");
    assert_eq!(cold.get_object_sync("file", &file).unwrap(), b"2");
    assert!(cold.commit_by_hex(&two).is_err(), "it has no parent yet");
}

/// Neither workspace ever sees the lines of the other.
#[test]
fn two_workspaces_edit_other_lines_of_one_file_in_turns() {
    let bucket = Bucket::new();
    let mut repo = bucket.open();
    let text = |top: usize, bottom: usize| format!("{top}\n2\n3\n4\n5\n{bottom}\n").into_bytes();
    repo.land(&repo.commit(&[], "base", vec![write("f", &text(0, 0))]));
    for round in 1..=5 {
        save_in(&repo, "top", None, vec![write("f", &text(round, 0))]);
        save_in(&repo, "bottom", None, vec![write("f", &text(0, round))]);
        if round == 3 {
            drop(repo);
            repo = bucket.open();
        }
        repo.land("workspace:top");
        assert_eq!(repo.files("main")["f"], text(round, round - 1));
        repo.land("workspace:bottom");
        assert_eq!(repo.files("main")["f"], text(round, round));
    }
}

#[test]
fn a_workspace_commit_names_the_one_that_it_replaces() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let (base, ahead) = diverged_main(&repo);
    let request = NewCommitRequest {
        expected_version: None,
        parents: Some(vec![base.clone()]),
        description: Some("one".to_string()),
    };
    let new = repo.new_workspace_commit_sync("agent", &request, &ADMIN);
    let mut last = new.unwrap().commit_id;
    assert_eq!(commit(&repo, &last).store_commit().predecessors, []);
    let mut check = |id: String, with: &[&str]| {
        let mut replaced = vec![commit(&repo, &last).id().clone()];
        replaced.extend(with.iter().map(|id| commit(&repo, id).id().clone()));
        assert_eq!(commit(&repo, &id).store_commit().predecessors, replaced);
        last = id;
    };
    check(save(&repo, vec![write("f", b"1")]), &[]);
    check(save(&repo, vec![write("f", b"2")]), &[]);
    let request = DescribeRequest {
        expected_version: None,
        description: "described".to_string(),
    };
    let described = repo.describe_workspace_sync("agent", &request, &ADMIN);
    check(described.unwrap().commit_id, &[]);
    let request = RebaseRequest {
        expected_version: None,
        destination: ahead.clone(),
    };
    let rebased = repo.rebase_workspace_sync("agent", &request, &ADMIN);
    check(rebased.unwrap().commit_id, &[]);
    let request = SquashRequest {
        expected_version: None,
        description: None,
    };
    let squash = || repo.squash_workspace_sync("agent", &request, &ADMIN);
    // It takes in "ahead", and then "base". The root commit is no version.
    check(squash().unwrap().commit_id, &[&ahead]);
    check(squash().unwrap().commit_id, &[&base]);
    check(squash().unwrap().commit_id, &[]);
}

/// jj rebases the squashed commit, and so its other value for the line that
/// landed is a conflict.
#[test]
fn a_squash_into_a_landed_parent_is_a_plain_rebase() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    diverged_main(&repo);
    save(&repo, vec![write("f", b"1"), write("h", b"1")]);
    repo.land("workspace:agent");
    let request = SquashRequest {
        expected_version: None,
        description: None,
    };
    for (path, is_clean) in [("g", true), ("f", false)] {
        save(&repo, vec![write(path, b"2")]);
        let squashed = repo.squash_workspace_sync("agent", &request, &ADMIN);
        let landed = land_as_jj_rebase(&repo, &squashed.unwrap().commit_id);
        assert_eq!(landed.is_some(), is_clean, "{path}");
    }
}

#[test]
fn a_save_can_give_a_landed_commit_a_new_description() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    repo.land(&repo.commit(&[], "base", vec![]));
    let one = save_in(&repo, "agent", Some("one"), vec![write("f", b"1")]);
    repo.land("workspace:agent");
    let two = commit(&repo, &save_in(&repo, "agent", Some("two"), vec![]));
    assert_eq!(two.description(), "two");
    assert_eq!(two.parent_ids(), [commit(&repo, &one).id().clone()]);
}

#[test]
fn a_blank_base_is_no_base() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let [none, blank] = [None, Some(" ".to_string())].map(|base_rev| {
        let request = SnapshotRequest {
            expected_version: None,
            base_rev,
            description: None,
            sparse_paths: None,
            changes: vec![write("f", b"1")],
        };
        let workspace = format!("agent-{}", request.base_rev.is_some());
        let saved = repo.snapshot_workspace_sync(&workspace, &request, &ADMIN);
        parents(&repo, &saved.unwrap().commit_id)
    });
    assert_eq!(none, blank);
}

#[test]
fn a_squash_joins_different_descriptions() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    for (i, (parent, child, expected)) in [
        ("", "child", "child"),
        ("parent", "", "parent"),
        ("same", "same", "same"),
        ("parent", "child", "parent\n\nchild"),
    ]
    .into_iter()
    .enumerate()
    {
        let workspace = format!("agent-{i}");
        let request = NewCommitRequest {
            expected_version: None,
            parents: Some(vec![repo.commit(&[], parent, vec![write("f", b"1")])]),
            description: Some(child.to_string()),
        };
        repo.new_workspace_commit_sync(&workspace, &request, &ADMIN)
            .unwrap();
        let request = SquashRequest {
            expected_version: None,
            description: None,
        };
        let squashed = repo.squash_workspace_sync(&workspace, &request, &ADMIN);
        let squashed = commit(&repo, &squashed.unwrap().commit_id);
        assert_eq!(squashed.description(), expected);
    }
}
