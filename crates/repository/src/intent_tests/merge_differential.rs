//! The merge of a group against the merge of jj, over random operation graphs:
//! clients that lag, clients that merged operations themselves, operations that
//! arrive before what is below them, and several heads before the group.

use super::{Bucket, TestRepo, ADMIN};
use crate::settle::HeadChange;
use crate::{by_end_time, order_op_heads};
use jj_lib::backend::{CommitId, CopyId, FileId, TreeValue};
use jj_lib::commit::Commit;
use jj_lib::merged_tree_builder::MergedTreeBuilder;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::{OperationId, RefTarget};
use jj_lib::operation::Operation;
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use jj_lib::repo_path::RepoPathBuf;
use pollster::block_on;
use proptest::prelude::*;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

#[derive(Clone, Debug)]
struct NewOperation {
    base: usize,
    /// The client merges this operation into `base` first.
    other: Option<usize>,
    edit: u8,
    pick: usize,
    workspace: usize,
    arrives: bool,
    /// Orders the arrivals.
    turn: u16,
}

#[derive(Clone, Debug)]
struct Round {
    operations: Vec<NewOperation>,
    /// The server does not merge at the first so many publishes.
    degraded: u64,
    reopen: bool,
}

fn new_operation() -> impl Strategy<Value = NewOperation> {
    (
        0..7usize,
        prop::option::weighted(0.3, 0..7usize),
        0..8u8,
        any::<usize>(),
        0..4usize,
        prop::bool::weighted(0.8),
        any::<u16>(),
    )
        .prop_map(
            |(base, other, edit, pick, workspace, arrives, turn)| NewOperation {
                base,
                other,
                edit,
                pick,
                workspace,
                arrives,
                turn,
            },
        )
}

fn round() -> impl Strategy<Value = Round> {
    (
        prop::collection::vec(new_operation(), 1..6),
        prop_oneof![3 => Just(0u64), 2 => 1..5u64],
        prop::bool::weighted(0.15),
    )
        .prop_map(|(operations, degraded, reopen)| Round {
            operations,
            degraded,
            reopen,
        })
}

fn visible(repo: &ReadonlyRepo) -> Vec<Commit> {
    let mut seen = BTreeSet::new();
    let mut commits = Vec::new();
    let mut pending: Vec<CommitId> = repo.view().heads().iter().cloned().collect();
    while let Some(id) = pending.pop() {
        if id != *repo.store().root_commit_id() && seen.insert(id.clone()) {
            let commit = repo.store().get_commit(&id).unwrap();
            pending.extend(commit.parent_ids().iter().cloned());
            commits.push(commit);
        }
    }
    commits.sort_by(|a, b| {
        a.description()
            .cmp(b.description())
            .then(a.id().cmp(b.id()))
    });
    commits
}

struct Model {
    repo: TestRepo,
    saves: usize,
}

impl Model {
    fn load(&self, id: &OperationId) -> Operation {
        block_on(self.repo.repo_loader.load_operation(id)).unwrap()
    }

    fn below(&self, heads: &[OperationId]) -> HashSet<OperationId> {
        let mut below = HashSet::new();
        let mut pending = heads.to_vec();
        while let Some(id) = pending.pop() {
            if below.insert(id.clone()) {
                pending.extend(self.load(&id).parent_ids().iter().cloned());
            }
        }
        below
    }

    fn commit(&mut self, repo: &Arc<ReadonlyRepo>, new: &NewOperation) -> Option<OperationId> {
        self.saves += 1;
        let text = format!("save {}", self.saves);
        let name = format!("w{}", new.workspace);
        let commits = visible(repo);
        let picked = (!commits.is_empty()).then(|| commits[new.pick % commits.len()].clone());
        let own = repo
            .view()
            .get_wc_commit_id(name.as_str().as_ref())
            .map(|id| repo.store().get_commit(id).unwrap());
        let (file, _) = self
            .repo
            .write_object_sync("file", text.as_bytes())
            .unwrap();
        let tree_on = |tree| {
            let mut builder = MergedTreeBuilder::new(tree);
            builder.set_or_remove(
                RepoPathBuf::from_internal_string(text.replace(' ', "-")).unwrap(),
                Some(TreeValue::File {
                    id: FileId::new(file.clone()),
                    executable: false,
                    copy_id: CopyId::placeholder(),
                }),
            );
            block_on(builder.write_tree()).unwrap()
        };
        let mut tx = repo.start_transaction();
        let edited = tx.repo_mut();
        let root = block_on(repo.store().root_commit());
        match (new.edit, own, picked) {
            // Save: rewrite the commit of the workspace.
            (0..=2, Some(own), _) => {
                let rewritten = block_on(edited.rewrite_commit(&own))
                    .set_tree(tree_on(own.tree()))
                    .set_description(text);
                block_on(rewritten.write()).unwrap();
            }
            // Rewrite any commit, also one of another workspace.
            (3, _, Some(picked)) => {
                let rewritten = block_on(edited.rewrite_commit(&picked))
                    .set_tree(tree_on(picked.tree()))
                    .set_description(text);
                block_on(rewritten.write()).unwrap();
            }
            (4, _, Some(picked)) => {
                edited.record_abandoned_commit(&picked);
            }
            (5, _, Some(picked)) => {
                let bookmark = format!("b{}", new.workspace % 2);
                edited.set_local_bookmark_target(
                    bookmark.as_str().as_ref(),
                    RefTarget::normal(picked.id().clone()),
                );
            }
            (6, Some(_), _) if new.workspace > 1 => {
                block_on(edited.remove_workspace(name.as_str().as_ref())).unwrap();
            }
            // A new commit on any commit.
            (_, _, picked) => {
                let below = picked.unwrap_or(root);
                let commit = edited
                    .new_commit(vec![below.id().clone()], tree_on(below.tree()))
                    .set_description(text);
                let commit = block_on(commit.write()).unwrap();
                edited
                    .set_wc_commit(name.as_str().into(), commit.id().clone())
                    .unwrap();
            }
        }
        // The git backend cannot write some merges with the root commit.
        block_on(tx.repo_mut().rebase_descendants()).ok()?;
        let written = block_on(tx.write("client")).ok()?;
        Some(written.leave_unpublished().op_id().clone())
    }

    fn merge_as_client(&self, ids: &[OperationId]) -> Option<Arc<ReadonlyRepo>> {
        let heads = order_op_heads(ids.iter().map(|id| self.load(id)).collect()).unwrap();
        let merged = self
            .repo
            .repo_loader
            .merge_operations(heads, None, None, []);
        Some(block_on(merged).ok()?.0)
    }

    /// A view without the IDs that differ from merge to merge: of rewritten
    /// commits, and of the changes that jj makes for an abandoned working copy.
    fn view(&self, id: &OperationId) -> BTreeMap<String, String> {
        let repo = self.repo.load_repo_at(id).unwrap();
        let mut names = HashMap::new();
        let mut name = |id: &CommitId| name_of(&repo, id, &mut names);
        let mut view = BTreeMap::new();
        let mut heads: Vec<_> = repo.view().heads().iter().map(&mut name).collect();
        heads.sort();
        view.insert("heads".to_owned(), heads.join("\n"));
        for (workspace, id) in repo.view().wc_commit_ids() {
            view.insert(format!("@{}", workspace.as_str()), name(id));
        }
        for (bookmark, target) in repo.view().local_bookmarks() {
            let mut adds: Vec<_> = target
                .adds()
                .filter_map(|id| id.as_ref())
                .map(&mut name)
                .collect();
            let mut removes: Vec<_> = target
                .removes()
                .filter_map(|id| id.as_ref())
                .map(&mut name)
                .collect();
            adds.sort();
            removes.sort();
            view.insert(
                format!("bookmark {}", bookmark.as_str()),
                format!("{adds:?} - {removes:?}"),
            );
        }
        view
    }
}

fn name_of(repo: &ReadonlyRepo, id: &CommitId, names: &mut HashMap<CommitId, String>) -> String {
    if id == repo.store().root_commit_id() {
        return "root".to_owned();
    }
    if let Some(name) = names.get(id) {
        return name.clone();
    }
    let commit = repo.store().get_commit(id).unwrap();
    let parents: Vec<_> = commit
        .parent_ids()
        .iter()
        .map(|id| name_of(repo, id, names))
        .collect();
    let change = match commit.description() {
        "" => "new".to_owned(),
        _ => commit.change_id().hex()[..8].to_owned(),
    };
    let tree = commit.tree_ids();
    let name = format!(
        "{change}:{}:{tree:?}({})",
        commit.description(),
        parents.join(",")
    );
    names.insert(id.clone(), name.clone());
    name
}

fn check(rounds: Vec<Round>, one_writer: bool) -> Result<(), TestCaseError> {
    let bucket = Bucket::new();
    let mut model = Model {
        repo: bucket.open(),
        saves: 0,
    };
    let mut last_of: HashMap<usize, OperationId> = HashMap::new();
    let mut pool = vec![model
        .repo
        .repo_loader
        .op_store()
        .root_operation_id()
        .clone()];
    pool.extend(model.repo.op_head_ids().unwrap());
    for round in rounds {
        if round.reopen {
            // Only what was published is still there.
            model.repo = bucket.open();
            let served = model.below(&model.repo.op_head_ids().unwrap());
            pool.retain(|id| served.contains(id));
            last_of.retain(|_, id| served.contains(id));
        }
        let mut arriving = Vec::new();
        for new in &round.operations {
            let recent = |back: usize| pool[pool.len() - 1 - back % pool.len()].clone();
            let mut ids = vec![recent(new.base)];
            ids.extend(new.other.map(recent));
            // A workspace has one writer, which has seen its own last operation.
            if one_writer {
                ids.extend(last_of.get(&new.workspace).cloned());
            }
            ids.dedup();
            let Some(base) = model.merge_as_client(&ids) else {
                continue;
            };
            let Some(id) = model.commit(&base, new) else {
                continue;
            };
            last_of.insert(new.workspace, id.clone());
            pool.push(id.clone());
            if new.arrives {
                arriving.push((new.turn, id));
            }
        }
        arriving.sort_by_key(|(turn, _)| *turn);
        let arriving: Vec<_> = arriving.into_iter().map(|(_, id)| id).collect();

        // "Published" is what is below the heads, and nothing else.
        let before = model.repo.op_head_ids().unwrap();
        let served = model.below(&before);
        for id in &pool {
            prop_assert_eq!(
                model.repo.is_operation_published(id).unwrap(),
                served.contains(id)
            );
        }

        let mut after = before.clone();
        for id in &arriving {
            let parents = model.load(id).parent_ids().to_vec();
            after.retain(|head| !parents.contains(head));
            after.push(id.clone());
        }
        // jj, on the same operations in the same order.
        let mut old: Vec<_> = before.iter().map(|id| model.load(id)).collect();
        old.sort_by_key(by_end_time);
        let mut order: Vec<Operation> = old;
        for id in arriving.iter().filter(|id| after.contains(id)) {
            let ids: Vec<_> = order.iter().map(|op| op.id().clone()).collect();
            if !model.below(&ids).contains(id) {
                order.push(model.load(id));
            }
        }
        // The bases that jj finds by its walk, each merged oldest first.
        let with_bases_of_jj = |operations: &[Operation], before: usize| -> Option<_> {
            let merge = |mut operations: Vec<Operation>| {
                operations.sort_by_key(by_end_time);
                let loader = &model.repo.repo_loader;
                Some(
                    block_on(loader.merge_operations(operations, None, None, []))
                        .ok()?
                        .0,
                )
            };
            let heads = order_op_heads(operations[..before].to_vec()).unwrap();
            let mut tx = merge(heads)?.start_transaction();
            for operation in &operations[before..] {
                let bases = block_on(jj_lib::op_walk::closest_common_ancestors(
                    tx.parent_ops().to_vec(),
                    [operation.clone()],
                ))
                .unwrap();
                let base = merge(bases)?.operation().clone();
                block_on(tx.merge_operation(&base, operation)).ok()?;
                block_on(tx.repo_mut().rebase_descendants()).ok()?;
            }
            let id = block_on(tx.write("merge"))
                .ok()?
                .leave_unpublished()
                .op_id()
                .clone();
            match &model.repo.repair_placeholder_merges(&[id])[..] {
                [id] => Some(model.view(id)),
                _ => None,
            }
        };
        let settle = || {
            model.repo.settle_heads(&HeadChange {
                before: &before,
                after: &after,
                arriving: &arriving,
            })
        };
        if let [settled] = &settle()[..] {
            let below = model.below(std::slice::from_ref(settled));
            prop_assert!(after.iter().chain(&before).all(|id| below.contains(id)));
        }
        // jj can write one rewrite twice, with another time. So look again
        // before a difference counts.
        let compare = || match &settle()[..] {
            [settled] => (
                Some(model.view(settled)),
                with_bases_of_jj(&order, before.len()),
            ),
            _ => (None, with_bases_of_jj(&order, before.len())),
        };
        let (mut ours, mut theirs) = compare();
        for _ in 0..4 {
            if ours != theirs {
                (ours, theirs) = compare();
            }
        }
        prop_assert_eq!(ours, theirs);

        model.repo.faults.fail_reconciles(round.degraded);
        for id in &arriving {
            let version = model.repo.get_heads_sync().unwrap().version;
            let answer = model
                .repo
                .update_op_heads_sync(id.to_bytes(), version, None, &ADMIN);
            prop_assert!(answer.unwrap().ok);
        }
        model.repo.faults.fail_reconciles(0);
        pool.extend(model.repo.op_head_ids().unwrap());
    }
    Ok(())
}

proptest! {
    #![proptest_config(super::properties::config())]

    #[test]
    fn the_merge_of_a_group_has_the_bases_of_jj(
        rounds in prop::collection::vec(round(), 1..6),
        one_writer in any::<bool>(),
    ) {
        check(rounds, one_writer)?;
    }
}
