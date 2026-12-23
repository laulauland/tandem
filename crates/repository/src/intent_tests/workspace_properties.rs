//! Random saves and lands of workspaces. One property says what each land does
//! while the bookmarks move in every way. The other says what this is for:
//! agents that share no file never see a conflict.

use super::land::{commit, diverged_main};
use super::workspaces::{save, save_in};
use super::{land_request, remove, write, Bucket, TestRepo, ADMIN};
use crate::LandConflict;
use jj_lib::backend::{CommitId, MillisSinceEpoch};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::rewrite::CommitRewriter;
use jj_tandem_protocol::forge::{
    DescribeRequest, FileChange, LandRequest, RebaseRequest, SquashRequest,
};
use proptest::prelude::*;
use std::collections::{BTreeMap, HashSet};

type Files = BTreeMap<String, Vec<u8>>;

/// Give each file below `prefix` a value, or delete it. The last edit of a file
/// wins.
fn edit(files: &mut Files, prefix: &str, edits: Vec<(usize, Option<u8>)>) -> Vec<FileChange> {
    let mut changes = BTreeMap::new();
    for (file, value) in edits {
        let path = format!("{prefix}{file}");
        let change = match value {
            Some(value) => {
                files.insert(path.clone(), vec![value]);
                write(&path, &[value])
            }
            None => {
                files.remove(&path);
                remove(&path)
            }
        };
        changes.insert(path, change);
    }
    changes.into_values().collect()
}

const TARGETS: [&str; 2] = ["main", "release"];

#[derive(Clone, Debug)]
enum Turn {
    Save(Vec<(usize, Option<u8>)>),
    Land(usize, bool),
    /// Somebody else gives a file on a bookmark a value, or deletes it.
    Other(usize, usize, Option<u8>),
    /// Point a bookmark at one of its earlier commits, or at any older one.
    MoveBack(usize, prop::sample::Index),
    Delete(usize),
    Describe,
    Squash,
    Rebase(usize),
    Restart(bool),
}

fn turn() -> impl Strategy<Value = Turn> {
    let value = || prop::option::weighted(0.75, b'0'..=b'2');
    prop_oneof![
        8 => prop::collection::vec((0..3usize, value()), 0..3).prop_map(Turn::Save),
        8 => (0..2usize, prop::bool::weighted(0.2)).prop_map(|(to, m)| Turn::Land(to, m)),
        4 => (0..2usize, 0..4usize, value()).prop_map(|(to, f, v)| Turn::Other(to, f, v)),
        1 => (0..2usize, any::<prop::sample::Index>()).prop_map(|(to, i)| Turn::MoveBack(to, i)),
        1 => (1..2usize).prop_map(Turn::Delete),
        1 => Just(Turn::Describe),
        1 => Just(Turn::Squash),
        1 => (0..2usize).prop_map(Turn::Rebase),
        1 => any::<bool>().prop_map(Turn::Restart),
    ]
}

/// All ancestors of `heads`, with the predecessors in the stored commit.
fn walk(repo: &TestRepo, heads: Vec<CommitId>) -> BTreeMap<CommitId, Vec<CommitId>> {
    let mut seen = BTreeMap::new();
    let mut pending = heads;
    while let Some(id) = pending.pop() {
        if seen.contains_key(&id) {
            continue;
        }
        let at = repo.store.get_commit(&id).unwrap();
        pending.extend(at.parent_ids().iter().cloned());
        seen.insert(id, at.store_commit().predecessors.clone());
    }
    seen
}

fn recorded(commits: &BTreeMap<CommitId, Vec<CommitId>>) -> HashSet<CommitId> {
    let twice = |of: &&Vec<CommitId>| of.len() == 2 && of[0] == of[1];
    commits
        .values()
        .filter(twice)
        .map(|of| of[0].clone())
        .collect()
}

/// The tree that jj gives main when it rebases what has no record, and whether
/// the source itself stays. The stack of one agent is a line.
///
/// The ID of a commit does not cover its predecessors. So these commits are of
/// another time: in the same second they could take the ID of a landed one.
fn oracle(repo: &TestRepo, source: &str, target: &str) -> (Vec<CommitId>, jj_lib::commit::Commit) {
    let source = commit(repo, source);
    let there = walk(repo, vec![commit(repo, target).id().clone()]);
    let landed = recorded(&there);
    let mut to_land = vec![];
    let mut at = source.clone();
    while !there.contains_key(at.id()) && !landed.contains(at.id()) {
        assert_eq!(at.parent_ids().len(), 1);
        to_land.push(at.id().clone());
        at = repo.store.get_commit(&at.parent_ids()[0]).unwrap();
    }
    to_land.reverse();
    let mut tip = commit(repo, target);
    if at.id() == tip.id() {
        return (to_land, source);
    }
    let mut tx = repo.load_head_repo().unwrap().start_transaction();
    pollster::block_on(tx.repo_mut().add_head(&source)).unwrap();
    for id in &to_land {
        let old = repo.store.get_commit(id).unwrap();
        let was_empty = pollster::block_on(old.is_empty(tx.repo_mut().index())).unwrap();
        let rewriter = CommitRewriter::new(tx.repo_mut(), old, vec![tip.id().clone()]);
        let builder = pollster::block_on(rewriter.rebase()).unwrap();
        let mut committer = builder.committer().clone();
        committer.timestamp.timestamp = MillisSinceEpoch(0);
        let new = pollster::block_on(builder.set_committer(committer).write()).unwrap();
        if was_empty || !pollster::block_on(new.is_empty(tx.repo_mut().index())).unwrap() {
            tip = new;
        }
    }
    (to_land, tip)
}

#[derive(Clone, Debug)]
enum Step {
    /// Give some of the workspace's files a value, or delete them.
    Save(Vec<(usize, Option<u8>)>),
    Land,
    Restart,
}

fn step() -> impl Strategy<Value = Step> {
    let edit = (0..3usize, prop::option::weighted(0.7, b'0'..=b'2'));
    prop_oneof![
        6 => prop::collection::vec(edit, 0..4).prop_map(Step::Save),
        3 => Just(Step::Land),
        1 => Just(Step::Restart),
    ]
}

proptest! {
    #![proptest_config(super::properties::config())]

    /// One agent saves and lands on two bookmarks that others edit, revert, move
    /// and delete. A land always gives the target what `jj rebase` makes of the
    /// commits without a record there, and a save never loses a file.
    #[test]
    fn a_land_rebases_what_the_target_has_no_record_of(turns in prop::collection::vec(turn(), 1..30)) {
        let bucket = Bucket::new();
        let mut repo = bucket.open();
        let (base, _) = diverged_main(&repo);
        repo.set_bookmark_sync("release", &base, &ADMIN).unwrap();
        save(&repo, vec![write("0", b"s")]);
        let mut own = repo.files("workspace:agent");
        for turn in turns {
            let tip = commit(&repo, "workspace:agent");
            match turn {
                Turn::Save(edits) => {
                    let changes = edit(&mut own, "", edits);
                    let heads = repo.load_head_repo().unwrap().view().heads().iter().cloned().collect();
                    let visible = walk(&repo, heads);
                    let is_published = visible.contains_key(tip.id()) || recorded(&visible).contains(tip.id());
                    let new = commit(&repo, &save(&repo, changes));
                    if !is_published {
                        prop_assert_eq!(new.parent_ids(), tip.parent_ids());
                        prop_assert_eq!(new.change_id(), tip.change_id());
                    } else if new.id() != tip.id() {
                        prop_assert_eq!(new.parent_ids(), &[tip.id().clone()][..]);
                        prop_assert_ne!(new.change_id(), tip.change_id());
                    }
                }
                Turn::Land(to, message) => {
                    let request = LandRequest {
                        target_bookmark: Some(TARGETS[to].to_string()),
                        message: message.then(|| "message".to_string()),
                        ..land_request("workspace:agent")
                    };
                    let source = tip.id().hex();
                    let before = repo.bookmark(TARGETS[to]);
                    if before.is_none() {
                        repo.land_sync(request, &ADMIN).unwrap();
                        prop_assert_eq!(&repo.files(TARGETS[to]), &own);
                        continue;
                    }
                    let (to_land, plain) = oracle(&repo, &source, TARGETS[to]);
                    match repo.land_sync(request.clone(), &ADMIN) {
                        Err(error) => {
                            prop_assert!(error.is::<LandConflict>(), "{error:#}");
                            prop_assert!(plain.has_conflict());
                            prop_assert_eq!(repo.bookmark(TARGETS[to]), before);
                        }
                        Ok(landed) => {
                            let main = commit(&repo, TARGETS[to]);
                            prop_assert_eq!(main.tree_ids(), plain.tree_ids());
                            if to_land.is_empty() {
                                prop_assert_eq!(Some(&landed.landed_commit_id), before.as_ref());
                            }
                            // Each commit is on the target once: itself, its
                            // record, or it had nothing left.
                            let there = walk(&repo, vec![main.id().clone()]);
                            let sources: Vec<_> = there.values()
                                .filter(|of| of.len() == 2 && of[0] == of[1]).map(|of| &of[0]).collect();
                            let once: HashSet<_> = sources.iter().collect();
                            prop_assert_eq!(once.len(), sources.len(), "landed twice");
                            if there.contains_key(tip.id()) || sources.contains(&tip.id()) {
                                let again = repo.land_sync(request, &ADMIN).unwrap();
                                prop_assert_eq!(again.landed_commit_id, landed.landed_commit_id);
                                prop_assert_eq!(again.head_version, landed.head_version);
                            }
                        }
                    }
                }
                Turn::Other(to, file, value) => {
                    if repo.bookmark(TARGETS[to]).is_some() {
                        let path = file.to_string();
                        let change = value.map_or_else(|| remove(&path), |v| write(&path, &[v]));
                        let other = repo.commit(&[TARGETS[to]], "other", vec![change]);
                        repo.set_bookmark_sync(TARGETS[to], &other, &ADMIN).unwrap();
                    }
                }
                Turn::MoveBack(to, index) => {
                    if let Some(now) = repo.bookmark(TARGETS[to]) {
                        let all: Vec<_> = walk(&repo, vec![commit(&repo, &now).id().clone()])
                            .into_keys().filter(|id| id != repo.store.root_commit_id()).collect();
                        repo.set_bookmark_sync(TARGETS[to], &index.get(&all).hex(), &ADMIN).unwrap();
                    }
                }
                Turn::Delete(to) => {
                    if repo.bookmark(TARGETS[to]).is_some() {
                        repo.delete_bookmark_sync(TARGETS[to], &ADMIN).unwrap();
                    }
                }
                Turn::Describe => {
                    let request = DescribeRequest { expected_version: None, description: "d".into() };
                    repo.describe_workspace_sync("agent", &request, &ADMIN).unwrap();
                }
                Turn::Squash => {
                    let request = SquashRequest { expected_version: None, description: None };
                    repo.squash_workspace_sync("agent", &request, &ADMIN).unwrap();
                }
                Turn::Rebase(to) => {
                    if repo.bookmark(TARGETS[to]).is_some() {
                        let request = RebaseRequest {
                            expected_version: None,
                            destination: TARGETS[to].to_string(),
                        };
                        let rebased = repo.rebase_workspace_sync("agent", &request, &ADMIN).unwrap();
                        if rebased.has_conflict {
                            // A conflicted workspace is another subject.
                            return Ok(());
                        }
                        own = repo.files("workspace:agent");
                    }
                }
                Turn::Restart(compact) => {
                    let before = TARGETS.map(|name| repo.bookmark(name));
                    if compact {
                        repo.compact_sync(true).unwrap();
                    }
                    drop(repo);
                    repo = bucket.open();
                    prop_assert_eq!(TARGETS.map(|name| repo.bookmark(name)), before);
                }
            }
            prop_assert_eq!(&repo.files("workspace:agent"), &own);
        }
    }

    /// Three workspaces share no files, so no land may conflict, and `main` has
    /// what each of them had when it landed last.
    #[test]
    fn main_is_the_last_landed_state_of_every_workspace(
        steps in prop::collection::vec((0..3usize, step()), 1..40),
    ) {
        let bucket = Bucket::new();
        let mut repo = bucket.open();
        repo.land(&repo.commit(&[], "base", vec![]));
        let mut saved = vec![None; 3];
        let mut main = vec![BTreeMap::new(); 3];
        for (agent, step) in steps {
            let workspace = format!("agent-{agent}");
            match step {
                Step::Save(edits) => {
                    let files: &mut BTreeMap<_, _> = saved[agent].get_or_insert_default();
                    let changes = edit(files, &format!("{agent}/"), edits);
                    save_in(&repo, &workspace, None, changes);
                }
                Step::Land => {
                    let Some(files) = &saved[agent] else {
                        continue;
                    };
                    main[agent] = files.clone();
                    repo.land(&format!("workspace:{workspace}"));
                    let expected: BTreeMap<_, _> = main.iter().flatten()
                        .map(|(path, bytes)| (path.clone(), bytes.clone()))
                        .collect();
                    prop_assert_eq!(repo.files("main"), expected);
                }
                Step::Restart => {
                    drop(repo);
                    repo = bucket.open();
                }
            }
        }
    }
}
