//! Workspaces that save at the same time, each on the heads that it saw last.
//! Their operations are siblings, and the server merges them in each group.

use super::{write, Bucket, TestRepo, ADMIN};
use crate::settle::HeadChange;
use crate::{PublishAuthority, ScopeDenied};
use anyhow::Result;
use jj_lib::backend::{ChangeId, CommitId};
use jj_lib::merged_tree::MergedTree;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::OperationId;
use jj_lib::ref_name::WorkspaceNameBuf;
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use proptest::prelude::*;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

/// What a client knows of its workspace.
struct Client {
    name: String,
    /// The number of the group whose heads it loads next.
    seen: usize,
    saves: usize,
    commit: Option<CommitId>,
    has_landed: bool,
    operation: Option<OperationId>,
}

struct Fleet {
    repo: TestRepo,
    /// The head after each group.
    heads: Vec<OperationId>,
    clients: Vec<Client>,
}

enum Publish {
    Save(OperationId),
    Land(CommitId),
}

/// Publish all of these in one group, in this order.
fn in_one_group<T: Sync>(repo: &TestRepo, publishes: &[T], publish: impl Fn(&T) + Sync) {
    let publish = &publish;
    // A group of its own holds the lane while the others arrive.
    repo.faults.hold_next_wal_write();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            repo.set_bookmark_sync("tick", &repo.bookmark("main").unwrap(), &ADMIN)
                .unwrap();
        });
        repo.faults.wait_for_held_wal_write();
        for (before, member) in publishes.iter().enumerate() {
            scope.spawn(move || publish(member));
            while repo.lane.waiting() <= before {
                std::thread::yield_now();
            }
        }
        repo.faults.release_wal_write();
    });
    // The next holder needs something to publish.
    repo.delete_bookmark_sync("tick", &ADMIN).unwrap();
}

fn file(id: jj_lib::backend::FileId) -> jj_lib::backend::TreeValue {
    jj_lib::backend::TreeValue::File {
        id,
        executable: false,
        copy_id: jj_lib::backend::CopyId::placeholder(),
    }
}

/// Write an operation above `base` that gives this workspace a new commit.
fn write_operation(base: &Arc<ReadonlyRepo>, workspace: &str, content: &str) -> Arc<ReadonlyRepo> {
    let root = pollster::block_on(base.store().root_commit());
    write_operation_with(base, workspace, content, root.tree())
}

fn write_operation_with(
    base: &Arc<ReadonlyRepo>,
    workspace: &str,
    content: &str,
    tree: MergedTree,
) -> Arc<ReadonlyRepo> {
    let mut tx = base.start_transaction();
    let root = base.store().root_commit_id().clone();
    let builder = tx
        .repo_mut()
        .new_commit(vec![root], tree)
        .set_description(content);
    let commit = pollster::block_on(builder.write()).unwrap();
    tx.repo_mut()
        .set_wc_commit(workspace.into(), commit.id().clone())
        .unwrap();
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.write(content))
        .unwrap()
        .leave_unpublished()
}

fn publish_scoped(repo: &TestRepo, operation: &ReadonlyRepo, workspace: &str) -> Result<()> {
    let version = repo.get_heads_sync()?.version;
    let own = PublishAuthority::Workspace(workspace.to_owned());
    let id = operation.op_id().to_bytes();
    repo.update_op_heads_sync(id, version, Some(workspace.to_owned()), &own)?;
    Ok(())
}

impl Fleet {
    fn new(bucket: &Bucket, clients: usize) -> Self {
        let repo = bucket.open();
        let base = repo.commit(&[], "base", vec![write("base", b"base")]);
        repo.land(&base);
        let heads = repo.op_head_ids().unwrap();
        assert_eq!(heads.len(), 1);
        let client = |number| Client {
            name: format!("client-{number}"),
            seen: 0,
            saves: 0,
            commit: None,
            has_landed: false,
            operation: None,
        };
        Self {
            repo,
            heads,
            clients: (0..clients).map(client).collect(),
        }
    }

    /// Write a save as jj does: the same change, rewritten, on the main that
    /// this workspace sees. `lag` is how many groups it has not seen, as far as
    /// it can miss them: it has seen its own last save or land.
    fn save(&mut self, client: usize, lag: usize) -> OperationId {
        let client = &mut self.clients[client];
        client.seen = client.seen.max((self.heads.len() - 1).saturating_sub(lag));
        client.saves += 1;
        let base = self.repo.load_repo_at(&self.heads[client.seen]).unwrap();
        let name = WorkspaceNameBuf::from(client.name.clone());
        let main = base.view().get_local_bookmark("main".as_ref());
        let main = main.as_normal().unwrap().clone();

        let content = format!("{} {}", client.name, client.saves);
        let (id, _) = self
            .repo
            .write_object_sync("file", content.as_bytes())
            .unwrap();
        let old = base.view().get_wc_commit_id(&name).cloned();
        assert_eq!(old, client.commit, "a client sees its own last save");
        let old = old.map(|id| base.store().get_commit(&id).unwrap());
        let below = match &old {
            Some(old) => old.tree(),
            None => base.store().get_commit(&main).unwrap().tree(),
        };
        let mut tree = jj_lib::merged_tree_builder::MergedTreeBuilder::new(below);
        tree.set_or_remove(
            jj_lib::repo_path::RepoPathBuf::from_internal_string(&client.name).unwrap(),
            Some(file(jj_lib::backend::FileId::new(id))),
        );
        let tree = pollster::block_on(tree.write_tree()).unwrap();

        let mut tx = base.start_transaction();
        // What landed stays as it is, and the work goes on above it.
        let builder = match &old {
            Some(old) if std::mem::take(&mut client.has_landed) => {
                tx.repo_mut().new_commit(vec![old.id().clone()], tree)
            }
            Some(old) => pollster::block_on(tx.repo_mut().rewrite_commit(old)).set_tree(tree),
            None => tx.repo_mut().new_commit(vec![main], tree),
        };
        let builder = builder.set_description(&content);
        let commit = pollster::block_on(builder.write()).unwrap();
        tx.repo_mut()
            .set_wc_commit(name, commit.id().clone())
            .unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        let written = pollster::block_on(tx.write("snapshot working copy")).unwrap();
        let operation = written.leave_unpublished().op_id().clone();
        client.commit = Some(commit.id().clone());
        client.operation = Some(operation.clone());
        operation
    }

    fn publish(&self, client: usize, publish: &Publish) {
        match publish {
            Publish::Save(operation) => {
                let version = self.repo.get_heads_sync().unwrap().version;
                let workspace = Some(self.clients[client].name.clone());
                let id = operation.to_bytes();
                let answer = self
                    .repo
                    .update_op_heads_sync(id, version, workspace, &ADMIN);
                assert!(answer.unwrap().ok);
            }
            Publish::Land(commit) => {
                self.repo.land(&commit.hex());
            }
        }
    }

    /// Publish all of these in one group.
    fn publish_together(&mut self, publishes: Vec<(usize, Publish)>) {
        let this = &*self;
        in_one_group(&self.repo, &publishes, |(client, publish)| {
            this.publish(*client, publish)
        });
        for (client, publish) in &publishes {
            let client = &mut self.clients[*client];
            client.seen = self.heads.len();
            client.has_landed |= matches!(publish, Publish::Land(_));
        }
        let heads = self.repo.op_head_ids().unwrap();
        assert_eq!(heads.len(), 1, "one head after each group");
        self.heads.extend(heads);
    }

    fn save_together(&mut self, clients: impl IntoIterator<Item = usize>, lag: usize) {
        let publishes = clients
            .into_iter()
            .map(|client| (client, Publish::Save(self.save(client, lag))))
            .collect();
        self.publish_together(publishes);
    }

    /// Name an operation in the record of its workspace, and nowhere else.
    fn record(&self, client: usize, operation: &OperationId) {
        let mut metadata = self.repo.read_heads_metadata().unwrap();
        let name = self.clients[client].name.clone();
        metadata.workspace_heads.insert(name, operation.hex());
        self.repo.write_heads_metadata(&metadata).unwrap();
        // The server looks for such records when it starts.
        *self.repo.lock_heads().unwrap() = None;
    }

    fn lose_a_save(&mut self, client: usize) -> OperationId {
        let lost = self.save(client, 0);
        self.record(client, &lost);
        lost
    }

    #[track_caller]
    fn check(&self) {
        let head = self.repo.load_head_repo().unwrap();
        let mut below = HashSet::new();
        let mut pending = vec![head.op_id().clone()];
        while let Some(id) = pending.pop() {
            if below.insert(id.clone()) {
                let operation = pollster::block_on(self.repo.repo_loader.load_operation(&id));
                pending.extend(operation.unwrap().parent_ids().iter().cloned());
            }
        }
        for client in self.clients.iter().filter(|client| client.saves > 0) {
            let name = WorkspaceNameBuf::from(client.name.clone());
            assert_eq!(
                head.view().get_wc_commit_id(&name),
                client.commit.as_ref(),
                "the last save of {}",
                client.name
            );
            let content = format!("{} {}", client.name, client.saves);
            let files = self.repo.files(&client.commit.as_ref().unwrap().hex());
            assert_eq!(files[&client.name], content.as_bytes());
            assert!(below.contains(client.operation.as_ref().unwrap()));
        }
        // No change has two visible commits, except one that landed: main has a
        // copy of it, which names the original twice. See `land`.
        let mut changes: BTreeMap<ChangeId, CommitId> = BTreeMap::new();
        let mut seen = HashSet::new();
        let mut pending: Vec<_> = head.view().heads().iter().cloned().collect();
        while let Some(id) = pending.pop() {
            if id == *self.repo.store.root_commit_id() || !seen.insert(id.clone()) {
                continue;
            }
            let commit = self.repo.store.get_commit(&id).unwrap();
            pending.extend(commit.parent_ids().iter().cloned());
            let predecessors = &commit.store_commit().predecessors;
            if matches!(&predecessors[..], [one, two] if one == two) {
                continue;
            }
            let other = changes.insert(commit.change_id().clone(), id.clone());
            assert_eq!(other, None, "{id} is divergent: {}", commit.description());
        }
    }
}

#[derive(Clone, Debug)]
enum Step {
    Group(Vec<(usize, usize, bool)>),
    Restart,
}

const CLIENTS: usize = 6;

fn step() -> impl Strategy<Value = Step> {
    let publish = (0..CLIENTS, 0..5usize, prop::bool::weighted(0.25));
    prop_oneof![
        9 => prop::collection::vec(publish, 1..7).prop_map(Step::Group),
        1 => Just(Step::Restart),
    ]
}

proptest! {
    #![proptest_config(super::properties::config())]

    #[test]
    fn concurrent_saves_and_lands_all_stay(steps in prop::collection::vec(step(), 1..8)) {
        let bucket = Bucket::new();
        let mut fleet = Fleet::new(&bucket, CLIENTS);
        for step in steps {
            match step {
                Step::Group(members) => {
                    let mut busy = HashSet::new();
                    let mut publishes = Vec::new();
                    for (client, lag, lands) in members {
                        if !busy.insert(client) {
                            continue;
                        }
                        let publish = match fleet.clients[client].commit.clone() {
                            Some(commit) if lands => Publish::Land(commit),
                            _ => Publish::Save(fleet.save(client, lag)),
                        };
                        publishes.push((client, publish));
                    }
                    fleet.publish_together(publishes);
                }
                Step::Restart => {
                    fleet.repo = bucket.open();
                }
            }
            fleet.check();
        }
    }
}

/// The objects that the server reads for one group of saves do not grow with the
/// history, and not with the workspaces that are not in the group.
#[test]
fn the_work_of_a_merge_does_not_grow() {
    let reads_of_a_group = |clients: usize, groups: usize| {
        let bucket = Bucket::new();
        let mut fleet = Fleet::new(&bucket, clients);
        let all: Vec<usize> = (0..clients).collect();
        for some in all.chunks(8) {
            fleet.save_together(some.iter().copied(), 3);
        }
        for group in 0..groups {
            fleet.save_together((0..4).map(|member| (group * 4 + member) % clients), 3);
        }
        let members: Vec<_> = (0..4)
            .map(|client| (client, Publish::Save(fleet.save(client, 3))))
            .collect();
        let before = reads(&fleet.repo);
        let head = fleet.heads.len();
        fleet.publish_together(members);
        assert_eq!(fleet.heads.len(), head + 1);
        let after = reads(&fleet.repo);
        fleet.check();
        after - before
    };
    let small = reads_of_a_group(8, 2);
    let long = reads_of_a_group(8, 30);
    let wide = reads_of_a_group(40, 2);
    assert_eq!((long, wide), (small, small));
}

/// An older server could stop between two writes. Then only the record of the
/// workspace names its last operation.
#[test]
fn a_head_that_only_a_workspace_record_names_is_merged() {
    let bucket = Bucket::new();
    let mut fleet = Fleet::new(&bucket, 3);
    fleet.save_together([0, 1], 0);
    fleet.lose_a_save(1);
    // One operation arrives, and it has seen all that the index names.
    let save = Publish::Save(fleet.save(2, 0));
    fleet.publish(2, &save);
    fleet.clients[2].seen = 1;
    assert_eq!(fleet.repo.op_head_ids().unwrap().len(), 1);
    fleet.check();
    fleet.repo = bucket.open();
    fleet.check();
}

/// A workspace may be far behind, but may not bring an operation of somebody
/// that this server did not accept.
#[test]
fn a_workspace_publishes_only_above_what_the_server_has() {
    let bucket = Bucket::new();
    let mut fleet = Fleet::new(&bucket, 2);
    for _ in 0..4 {
        fleet.save_together([0, 1], 0);
    }
    let repo = &fleet.repo;
    let old = repo.load_repo_at(&fleet.heads[1]).unwrap();
    publish_scoped(repo, &write_operation(&old, "behind", "late"), "behind").unwrap();

    let foreign = write_operation(&old, "foreign", "not accepted");
    let above = write_operation(&foreign, "own", "above it");
    let refused = publish_scoped(repo, &above, "own").unwrap_err();
    assert!(refused.is::<ScopeDenied>(), "{refused:#}");

    // What the same group accepted before is good too, however deep.
    let head = repo.load_head_repo().unwrap();
    let first = write_operation(&head, "first", "1");
    let second = write_operation(&first, "second", "2");
    let third = write_operation(&second, "third", "3");
    let beside = write_operation(&first, "beside", "on 1");
    let members = [
        (&first, "first"),
        (&second, "second"),
        (&third, "third"),
        (&beside, "beside"),
    ];
    in_one_group(repo, &members, |(operation, workspace)| {
        publish_scoped(repo, operation, workspace).unwrap();
    });
    let settled = repo.load_head_repo().unwrap();
    for (operation, workspace) in members {
        let of = |repo: &ReadonlyRepo| repo.view().get_wc_commit_id(workspace.as_ref()).cloned();
        assert!(of(operation).is_some());
        assert_eq!(of(&settled), of(operation), "{workspace}");
    }
    fleet.check();
}

/// Two new operations give a workspace that nobody knew two commits. The one
/// that arrived first decides, and not the clocks of the clients.
#[test]
fn the_order_of_arrival_decides_who_a_new_workspace_belongs_to() {
    let bucket = Bucket::new();
    let fleet = Fleet::new(&bucket, 0);
    let base = fleet.repo.load_head_repo().unwrap();
    let [one, two] = ["one", "two"].map(|content| write_operation(&base, "new", content));
    let ids = [&one, &two].map(|repo| repo.op_id().clone());
    for (arriving, winner) in [
        ([ids[0].clone(), ids[1].clone()], &one),
        ([ids[1].clone(), ids[0].clone()], &two),
    ] {
        let settled = fleet.repo.settle_heads(&HeadChange {
            before: &fleet.heads,
            after: &ids,
            arriving: &arriving,
        });
        let [settled] = &settled[..] else {
            panic!("not merged: {settled:?}")
        };
        let settled = fleet.repo.load_repo_at(settled).unwrap();
        assert_eq!(
            settled.view().get_wc_commit_id("new".as_ref()),
            winner.view().get_wc_commit_id("new".as_ref())
        );
    }
}

/// If the merged head cannot be stored, the group publishes its own heads. The
/// head that only a workspace record names has to be one of them.
#[test]
fn a_lost_head_stays_when_the_merge_cannot_be_stored() {
    let bucket = Bucket::new();
    let mut fleet = Fleet::new(&bucket, 3);
    fleet.save_together([0, 1], 0);
    let lost = fleet.lose_a_save(1);
    let save = Publish::Save(fleet.save(2, 0));
    fleet.repo.faults.fail_derived_head_wal(true);
    fleet.publish(2, &save);
    let heads = fleet.repo.op_head_ids().unwrap();
    assert!(heads.len() == 2 && heads.contains(&lost), "{heads:?}");
    assert!(fleet.repo.is_operation_published(&lost).unwrap());
    fleet.check();
    fleet.repo = bucket.open();
    fleet.check();
}

/// Before the first publish, a read gives the lost head too, and changes
/// nothing. A workspace that merges it may publish that.
#[test]
fn a_read_gives_a_head_that_only_a_workspace_record_names() {
    let bucket = Bucket::new();
    let mut fleet = Fleet::new(&bucket, 3);
    fleet.save_together([0, 1], 0);
    let lost = fleet.lose_a_save(1);
    let repo = &fleet.repo;
    let published = repo.op_head_ids().unwrap();
    let version = repo.read_heads_metadata().unwrap().version;
    let mut both = vec![published[0].clone(), lost.clone()];
    both.sort();
    for _ in 0..2 {
        let state = repo.get_heads_sync().unwrap();
        let hex: Vec<_> = both.iter().map(|id| id.hex()).collect();
        assert_eq!((state.version, state.heads), (version, hex));
        assert!(state.unseen_workspaces.is_empty());
    }
    assert_eq!(repo.op_head_ids().unwrap(), published);
    assert!(!repo.is_operation_published(&lost).unwrap());

    let merged = repo.load_repo_at_heads(&both).unwrap();
    publish_scoped(repo, &write_operation(&merged, "own", "above both"), "own").unwrap();
    let state = repo.get_heads_sync().unwrap();
    assert_eq!(state.heads.len(), 1);
    fleet.check();
}

/// The server cannot read what a record names, or a part of it. It tells the
/// workspace, serves the others, and still publishes.
#[test]
fn a_workspace_hears_that_its_head_cannot_be_read() {
    let bucket = Bucket::new();
    let mut fleet = Fleet::new(&bucket, 3);
    fleet.save_together([0, 1], 0);
    let published = fleet.repo.op_head_ids().unwrap();
    let base = fleet.repo.load_head_repo().unwrap();
    let root = pollster::block_on(base.store().root_commit());
    let mut tree = jj_lib::merged_tree_builder::MergedTreeBuilder::new(root.tree());
    tree.set_or_remove(
        jj_lib::repo_path::RepoPathBuf::from_internal_string("absent").unwrap(),
        Some(file(jj_lib::backend::FileId::new(vec![9; 20]))),
    );
    let tree = pollster::block_on(tree.write_tree()).unwrap();
    let partly = write_operation_with(&base, "client-1", "without its file", tree);
    let partly = partly.op_id().clone();
    for unreadable in [OperationId::new(vec![7; 64]), partly] {
        fleet.record(1, &unreadable);
        let state = fleet.repo.get_heads_sync().unwrap();
        assert_eq!(state.unseen_workspaces, ["client-1"]);
        assert_eq!(state.workspace_heads["client-1"], unreadable.hex());
        assert_eq!(state.heads.len(), 1);
    }
    let save = Publish::Save(fleet.save(2, 0));
    fleet.publish(2, &save);
    assert_ne!(fleet.repo.op_head_ids().unwrap(), published);
    let state = fleet.repo.get_heads_sync().unwrap();
    assert_eq!(state.unseen_workspaces, ["client-1"]);
    fleet.check();
}

/// An operation above the root that only names a workspace, as a clone makes it
/// first. It has seen nothing.
fn add_workspace(repo: &TestRepo, workspace: &str) -> Arc<ReadonlyRepo> {
    let root = repo.repo_loader.op_store().root_operation_id().clone();
    let root = repo.load_repo_at(&root).unwrap();
    write_operation(&root, workspace, "")
}

fn commit_of(repo: &ReadonlyRepo, workspace: &str) -> Option<CommitId> {
    repo.view().get_wc_commit_id(workspace.as_ref()).cloned()
}

fn reads(repo: &TestRepo) -> u64 {
    let stats = repo.storage_stats_sync().unwrap();
    stats.nvme_cache_hits + stats.nvme_cache_misses
}

/// A clone of a workspace name writes the record of it anew. That was the only
/// place that named the lost operation, so this has to be published first.
#[test]
fn a_new_record_does_not_drop_a_lost_head() {
    let bucket = Bucket::new();
    let mut fleet = Fleet::new(&bucket, 2);
    fleet.save_together([0, 1], 0);
    let lost = fleet.lose_a_save(1);
    let served = fleet.repo.get_heads_sync().unwrap().heads;
    assert!(served.contains(&lost.hex()));
    // Another workspace merges what the server gives, before the clone.
    let mut heads = fleet.repo.op_head_ids().unwrap();
    heads.push(lost.clone());
    heads.sort();
    let merged = fleet.repo.load_repo_at_heads(&heads).unwrap();
    let above = write_operation(&merged, "other", "above both");

    let added = add_workspace(&fleet.repo, "client-1");
    publish_scoped(&fleet.repo, &added, "client-1").unwrap();
    assert!(fleet.repo.is_operation_published(&lost).unwrap());
    let state = fleet.repo.get_heads_sync().unwrap();
    assert_eq!(state.heads.len(), 1);
    assert_eq!(state.workspace_heads["client-1"], added.op_id().hex());
    fleet.check();

    publish_scoped(&fleet.repo, &above, "other").unwrap();
    fleet.check();
    fleet.repo = bucket.open();
    assert!(fleet.repo.is_operation_published(&lost).unwrap());
    fleet.check();
}

/// Two saves of one workspace in one group both stay.
#[test]
fn two_saves_of_one_workspace_in_one_group_stay() {
    let bucket = Bucket::new();
    let fleet = Fleet::new(&bucket, 0);
    let head = fleet.repo.load_head_repo().unwrap();
    let pair = ["one", "two"].map(|content| write_operation(&head, "client-1", content));
    in_one_group(&fleet.repo, &pair, |operation| {
        publish_scoped(&fleet.repo, operation, "client-1").unwrap()
    });
    for operation in &pair {
        let id = operation.op_id();
        assert!(fleet.repo.is_operation_published(id).unwrap());
    }
}

/// The bucket has the merge of the lost head, and the local heads do not. A read
/// gives all that the old heads lack.
#[test]
fn a_read_after_the_index_write_still_gives_the_lost_head() {
    let bucket = Bucket::new();
    let mut fleet = Fleet::new(&bucket, 3);
    fleet.save_together([0, 1], 0);
    let lost = fleet.lose_a_save(1);
    let save = fleet.save(2, 0);
    let window = Some(crate::CrashWindow::AfterIndexWrite);
    fleet.repo.faults.fail_at(window);
    let workspace = Some("client-2".to_owned());
    fleet
        .repo
        .update_op_heads_sync(save.to_bytes(), 0, workspace, &ADMIN)
        .err()
        .unwrap();
    fleet.repo.faults.fail_at(None);

    assert!(fleet.repo.is_operation_published(&lost).unwrap());
    let state = fleet.repo.get_heads_sync().unwrap();
    let mut both = vec![fleet.heads.last().unwrap().hex(), lost.hex()];
    both.sort();
    assert_eq!(state.heads, both);
    assert!(state.unseen_workspaces.is_empty());

    fleet.repo.catch_up().unwrap();
    assert_eq!(fleet.repo.get_heads_sync().unwrap().heads.len(), 1);
    fleet.check();
}

/// A tree with one file, whether the server has that or not.
fn tree_with_file(base: &ReadonlyRepo, file_id: Vec<u8>) -> MergedTree {
    let root = pollster::block_on(base.store().root_commit());
    let mut tree = jj_lib::merged_tree_builder::MergedTreeBuilder::new(root.tree());
    tree.set_or_remove(
        jj_lib::repo_path::RepoPathBuf::from_internal_string("late").unwrap(),
        Some(file(jj_lib::backend::FileId::new(file_id))),
    );
    pollster::block_on(tree.write_tree()).unwrap()
}

const LATE: &[u8] = b"sent late";

/// An operation with a file that the server does not have: [`LATE`].
fn write_late_operation(base: &Arc<ReadonlyRepo>, workspace: &str) -> Arc<ReadonlyRepo> {
    let (id, _) = Bucket::new()
        .open()
        .write_object_sync("file", LATE)
        .unwrap();
    write_operation_with(base, workspace, "bad", tree_with_file(base, id))
}

/// The server looks at a bad record once, not at each read and in each group.
/// The publish of the workspace looks again: its client may have sent what was
/// missing. Until then nobody writes over the record.
#[test]
fn a_bad_record_is_read_once_and_again_when_its_workspace_publishes() {
    let bucket = Bucket::new();
    let mut fleet = Fleet::new(&bucket, 3);
    fleet.save_together([0], 0);
    let base = fleet.repo.load_head_repo().unwrap();
    let bad = write_late_operation(&base, "client-1");
    fleet.record(1, bad.op_id());

    let unseen = |fleet: &Fleet| fleet.repo.get_heads_sync().unwrap().unseen_workspaces;
    assert_eq!(unseen(&fleet), ["client-1"]);
    let before = reads(&fleet.repo);
    for _ in 0..5 {
        assert_eq!(unseen(&fleet), ["client-1"]);
    }
    assert_eq!(reads(&fleet.repo), before);
    // Also after a write that failed.
    let main = fleet.repo.bookmark("main").unwrap();
    let mark = || fleet.repo.set_bookmark_sync("mark", &main, &ADMIN);
    fleet.repo.faults.fail_wal_writes(10);
    assert!(mark().is_err());
    fleet.repo.faults.fail_wal_writes(0);
    let slot = fleet.repo.lock_heads().unwrap();
    assert!(slot.as_ref().unwrap().unreadable.contains("client-1"));
    drop(slot);
    let save = Publish::Save(fleet.save(2, 0));
    fleet.publish(2, &save);
    assert_eq!(unseen(&fleet), ["client-1"]);

    let added = add_workspace(&fleet.repo, "client-1");
    let refused = publish_scoped(&fleet.repo, &added, "client-1").unwrap_err();
    assert!(refused.is::<crate::MissingObject>(), "{refused:#}");
    let text = format!("{refused:#}");
    assert!(
        text.contains("client-1") && text.contains("another"),
        "{text}"
    );
    let state = fleet.repo.get_heads_sync().unwrap();
    assert_eq!(state.workspace_heads["client-1"], bad.op_id().hex());

    fleet.repo.write_object_sync("file", LATE).unwrap();
    publish_scoped(&fleet.repo, &added, "client-1").unwrap();
    assert!(unseen(&fleet).is_empty());
    assert!(fleet.repo.is_operation_published(bad.op_id()).unwrap());
    let head = fleet.repo.load_head_repo().unwrap();
    assert_eq!(commit_of(&head, "client-1"), commit_of(&bad, "client-1"));
}

/// The client of a workspace adds the head that the server could not read, and
/// sends what was missing. The server then knows that head, also if it stops
/// before it writes the new ones.
#[test]
fn a_workspace_repairs_its_bad_record() {
    let bucket = Bucket::new();
    let mut fleet = Fleet::new(&bucket, 2);
    fleet.save_together([0], 0);
    let base = fleet.repo.load_head_repo().unwrap();
    let bad = write_late_operation(&base, "client-1");
    fleet.record(1, bad.op_id());
    let state = fleet.repo.get_heads_sync().unwrap();
    assert_eq!(state.unseen_workspaces, ["client-1"]);
    let mut both = vec![base.op_id().clone(), bad.op_id().clone()];
    both.sort();
    let merged = fleet.repo.load_repo_at_heads(&both).unwrap();
    let above = write_operation(&merged, "client-1", "above both");

    fleet.repo.write_object_sync("file", LATE).unwrap();
    let window = Some(crate::CrashWindow::AfterIndexWrite);
    fleet.repo.faults.fail_at(window);
    publish_scoped(&fleet.repo, &above, "client-1").unwrap_err();
    fleet.repo.faults.fail_at(None);
    assert!(fleet.repo.is_operation_published(above.op_id()).unwrap());
    let state = fleet.repo.get_heads_sync().unwrap();
    let hex: Vec<_> = both.iter().map(|id| id.hex()).collect();
    assert_eq!(state.heads, hex);
    assert!(state.unseen_workspaces.is_empty());

    fleet.repo.catch_up().unwrap();
    let heads = fleet.repo.op_head_ids().unwrap();
    assert_eq!(heads, [above.op_id().clone()]);
}

/// Somebody else published above the bad operation before its workspace came
/// back. It is below a head then, and no head.
#[test]
fn a_bad_record_that_somebody_published_is_no_head() {
    let bucket = Bucket::new();
    let mut fleet = Fleet::new(&bucket, 2);
    fleet.save_together([0], 0);
    let base = fleet.repo.load_head_repo().unwrap();
    let bad = write_late_operation(&base, "client-1");
    fleet.record(1, bad.op_id());
    let state = fleet.repo.get_heads_sync().unwrap();
    assert_eq!(state.unseen_workspaces, ["client-1"]);
    fleet.repo.write_object_sync("file", LATE).unwrap();
    let above = write_operation(&bad, "other", "above it");
    let id = above.op_id().to_bytes();
    let other = Some("other".to_owned());
    fleet
        .repo
        .update_op_heads_sync(id, 0, other, &ADMIN)
        .map(drop)
        .unwrap();

    let added = add_workspace(&fleet.repo, "client-1");
    fleet.repo.faults.fail_reconciles(1);
    publish_scoped(&fleet.repo, &added, "client-1").unwrap();
    let mut both = vec![above.op_id().clone(), added.op_id().clone()];
    both.sort();
    let mut heads = fleet.repo.op_head_ids().unwrap();
    heads.sort();
    assert_eq!(heads, both);
}

/// Operations that a record can name and the server cannot publish with the rest:
/// one that jj cannot merge with the heads, one with an object that no entry can
/// hold, one with the content of another, and one that does not exist. Everybody
/// else goes on.
#[test]
fn a_bad_record_does_not_stop_the_others() {
    for bad in [
        "cannot merge",
        "too large",
        "not its content",
        "absent",
        "no ID",
    ] {
        let bucket = Bucket::new();
        let mut fleet = Fleet::new(&bucket, 3);
        fleet.save_together([0], 0);
        let base = fleet.repo.load_head_repo().unwrap();
        match bad {
            "cannot merge" => {
                fleet.lose_a_save(1);
                fleet.repo.faults.fail_reconciles(1);
            }
            "too large" => {
                let (id, _) = fleet.repo.write_object_sync("file", &[7; 4096]).unwrap();
                let tree = tree_with_file(&base, id);
                let large = write_operation_with(&base, "client-1", "large", tree);
                fleet.repo.limit_entries(2048);
                fleet.record(1, large.op_id());
            }
            "not its content" => {
                let id = OperationId::new(vec![7; 64]);
                let operations = fleet.repo.op_store_path.join("operations");
                let from = operations.join(base.op_id().hex());
                std::fs::copy(from, operations.join(id.hex())).unwrap();
                fleet.record(1, &id);
            }
            "absent" => fleet.record(1, &OperationId::new(vec![7; 64])),
            _ => fleet.record(1, &OperationId::new(vec![7; 3])),
        }
        let state = fleet.repo.get_heads_sync().unwrap();
        assert_eq!(state.heads.len(), 1, "{bad}");
        assert_eq!(state.unseen_workspaces, ["client-1"], "{bad}");

        let save = Publish::Save(fleet.save(2, 0));
        fleet.publish(2, &save);
        let main = fleet.repo.bookmark("main").unwrap();
        fleet.repo.set_bookmark_sync("mark", &main, &ADMIN).unwrap();
        let commit = fleet.clients[2].commit.clone().unwrap();
        fleet.repo.land(&commit.hex());
        assert_eq!(fleet.repo.op_head_ids().unwrap().len(), 1, "{bad}");
        let state = fleet.repo.get_heads_sync().unwrap();
        assert_eq!(state.unseen_workspaces, ["client-1"], "{bad}");
    }
}

/// A lost head can become bad after the server read it. That fails one group, and
/// not each one after it.
#[test]
fn a_lost_head_that_becomes_bad_fails_one_group() {
    let bucket = Bucket::new();
    let mut fleet = Fleet::new(&bucket, 3);
    fleet.save_together([0], 0);
    let base = fleet.repo.load_head_repo().unwrap();
    let (id, _) = fleet.repo.write_object_sync("file", b"goes away").unwrap();
    let tree = tree_with_file(&base, id.clone());
    let lost = write_operation_with(&base, "client-1", "lost", tree);
    fleet.record(1, lost.op_id());
    let unseen = |fleet: &Fleet| fleet.repo.get_heads_sync().unwrap().unseen_workspaces;
    assert!(unseen(&fleet).is_empty());

    let hex = jj_lib::hex_util::encode_hex(&id);
    let objects = fleet.repo.git_backend().unwrap().git_repo_path();
    let object = objects.join("objects").join(&hex[..2]).join(&hex[2..]);
    std::fs::remove_file(object).unwrap();
    std::fs::remove_dir_all(fleet.repo.repo_dir().join("tandem/nvme-cache")).unwrap();
    let main = fleet.repo.bookmark("main").unwrap();
    let mark = || fleet.repo.set_bookmark_sync("mark", &main, &ADMIN);
    assert!(mark().is_err());
    mark().unwrap();
    assert_eq!(unseen(&fleet), ["client-1"]);
}

/// When the bucket is away, the server cannot say what a record names. The
/// caller hears that, and the next one gets the real answer.
#[test]
fn a_bucket_that_is_away_makes_no_head_unseen() {
    let bucket = Bucket::new();
    let mut fleet = Fleet::new(&bucket, 2);
    fleet.save_together([0, 1], 0);
    let lost = fleet.lose_a_save(1);
    *fleet.repo.evidence.write().unwrap() = None;
    bucket.set_mode(0o000);
    let error = fleet.repo.get_heads_sync();
    bucket.set_mode(0o755);
    assert!(error.is_err());
    let state = fleet.repo.get_heads_sync().unwrap();
    assert!(state.unseen_workspaces.is_empty());
    assert!(state.heads.contains(&lost.hex()));

    // Nor does it tell a workspace to take another name.
    fleet.record(1, &OperationId::new(vec![7; 64]));
    let state = fleet.repo.get_heads_sync().unwrap();
    assert_eq!(state.unseen_workspaces, ["client-1"]);
    *fleet.repo.evidence.write().unwrap() = None;
    bucket.set_mode(0o000);
    let error = fleet
        .repo
        .recover_unreadable("client-1", &fleet.heads, &state.workspace_heads);
    bucket.set_mode(0o755);
    let error = format!("{:#}", error.unwrap_err());
    assert!(!error.contains("workspace name"), "{error}");
}
