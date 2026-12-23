//! The commit index of the server's cache.
//!
//! jj's own store syncs two files for each operation. The bucket has all that
//! an index is made from, so this store writes them without a sync, and jj
//! reads the files as its own.
//!
//! An index that this store builds from the operations has the same bytes as
//! one that jj builds. An index that it writes with a new operation has the same
//! commits, but perhaps in another order and in other segments: it does not
//! have the commits of a transaction in the order of their creation.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::slice;
use std::sync::{Arc, OnceLock};

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use futures::{StreamExt as _, TryStreamExt as _};
use jj_lib::backend::CommitId;
use jj_lib::commit::CommitByCommitterTimestamp;
use jj_lib::default_index::DefaultIndexStore;
use jj_lib::index::{MutableIndex, ReadonlyIndex};
use jj_lib::index_store::{IndexStore, IndexStoreResult};
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::OperationId;
use jj_lib::operation::Operation;
use jj_lib::store::Store;
use jj_lib::{dag_walk_async, op_walk};
use prost::Message as _;

use crate::index_segment::{Draft, Segment};
use crate::storage_v2::write_bytes_overwrite;
use crate::write_bytes_if_missing;
use jj_tandem_protocol::hex::to_hex;

/// What jj keeps for an operation in `op_links`.
#[derive(Clone, PartialEq, prost::Message)]
pub(super) struct Link {
    #[prost(bytes = "vec", tag = "1")]
    pub(super) segment: Vec<u8>,
    /// Set if the index also has the paths that each commit changes. The server
    /// never turns that on, but a user can in a workspace.
    #[prost(uint32, optional, tag = "2")]
    changed_paths_start: Option<u32>,
    #[prost(bytes = "vec", repeated, tag = "3")]
    pub(super) changed_paths: Vec<Vec<u8>>,
}

#[derive(Debug)]
pub(super) struct CacheIndexStore {
    dir: PathBuf,
    jj: DefaultIndexStore,
    /// The store that jj reads this index with. jj does not give it to
    /// `write_index`.
    store: OnceLock<Arc<Store>>,
}

impl CacheIndexStore {
    pub(super) fn load(dir: &Path) -> Self {
        Self {
            dir: dir.to_owned(),
            jj: DefaultIndexStore::load(dir),
            store: OnceLock::new(),
        }
    }

    fn link_path(&self, operation: &OperationId) -> PathBuf {
        self.dir.join("op_links").join(operation.hex())
    }

    fn has_index(&self, operation: &OperationId) -> bool {
        self.link_path(operation).is_file()
    }

    fn segment(&self, operation: &OperationId, store: &Store) -> Result<Arc<Segment>> {
        let path = self.link_path(operation);
        let bytes = std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        let link = Link::decode(&*bytes).with_context(|| format!("decode {}", path.display()))?;
        anyhow::ensure!(
            link.changed_paths_start.is_none(),
            "the index of operation {operation} has changed paths"
        );
        let (commit, change) = (store.commit_id_length(), store.change_id_length());
        let segment = Segment::load(&self.dir.join("segments"), &link.segment, commit, change)?;
        Ok(Arc::new(segment))
    }

    /// Write the index of `operation`: all that its parents have, and what it
    /// adds itself. All its parents must have an index.
    async fn write_above_parents(&self, operation: &Operation, store: &Arc<Store>) -> Result<()> {
        let mut parents = operation.parent_ids().iter();
        let base = parents.next().map(|id| self.segment(id, store));
        let mut draft = Draft::on(base.transpose()?);
        for parent in parents {
            draft.merge(&self.segment(parent, store)?)?;
        }
        add_commits_of(&mut draft, slice::from_ref(operation), store).await?;
        self.save(draft, operation.id())
    }

    /// Write the index of `operation` from the nearest operation below it that
    /// has one.
    async fn build(&self, operation: &Operation, store: &Arc<Store>) -> Result<()> {
        let mut operations = Vec::new();
        let mut base = None;
        {
            let mut ancestors = pin!(op_walk::walk_ancestors(slice::from_ref(operation)));
            while let Some(ancestor) = ancestors.next().await {
                let ancestor = ancestor?;
                if self.has_index(ancestor.id()) {
                    base = Some(ancestor);
                    break;
                }
                operations.push(ancestor);
            }
        }
        let mut draft = Draft::default();
        if let Some(base) = base {
            draft = Draft::on(Some(self.segment(base.id(), store)?));
            // Concurrent operations can come after `base` in the first walk.
            let above =
                op_walk::walk_ancestors_range(slice::from_ref(operation), slice::from_ref(&base));
            operations = above.try_collect().await?;
        }
        add_commits_of(&mut draft, &operations, store).await?;
        self.save(draft, operation.id())
    }

    fn save(&self, draft: Draft, operation: &OperationId) -> Result<()> {
        let segment = match draft.finish() {
            Ok(new) => {
                let path = self.dir.join("segments").join(to_hex(&new.id));
                write_bytes_if_missing(&path, &new.bytes)?;
                new.id
            }
            Err(unchanged) => unchanged,
        };
        let link = Link {
            segment,
            ..Link::default()
        };
        // The link comes last: it says that the index is there.
        write_bytes_overwrite(&self.link_path(operation), &link.encode_to_vec())
    }
}

/// Add the commits that `operations` name, and all below them.
async fn add_commits_of(
    draft: &mut Draft,
    operations: &[Operation],
    store: &Arc<Store>,
) -> Result<()> {
    let mut named: BTreeSet<CommitId> = BTreeSet::new();
    for operation in operations {
        let view = operation.view().await?;
        named.extend(operation.all_referenced_commit_ids().cloned());
        named.extend(view.all_referenced_commit_ids().cloned());
    }
    let read = async |ids: Vec<CommitId>| {
        let mut commits = Vec::with_capacity(ids.len());
        for id in ids {
            let commit = store.get_commit_async(&id).await;
            commits.push(commit.map(CommitByCommitterTimestamp));
        }
        commits
    };
    let is_new = |id: &&CommitId| !draft.has(id);
    let heads = read(named.iter().filter(is_new).cloned().collect()).await;
    let commits = dag_walk_async::topo_order_reverse_ord(
        heads,
        |CommitByCommitterTimestamp(commit)| commit.id().clone(),
        async |CommitByCommitterTimestamp(commit)| {
            read(commit.parent_ids().iter().filter(is_new).cloned().collect()).await
        },
        |_| panic!("graph has cycle"),
    )
    .await
    .context("read the commits to index")?;
    for CommitByCommitterTimestamp(commit) in commits.iter().rev() {
        draft.add(commit.id(), commit.change_id(), commit.parent_ids())?;
    }
    Ok(())
}

#[async_trait(?Send)]
impl IndexStore for CacheIndexStore {
    fn name(&self) -> &str {
        self.jj.name()
    }

    async fn get_index_at_op(
        &self,
        operation: &Operation,
        store: &Arc<Store>,
    ) -> IndexStoreResult<Box<dyn ReadonlyIndex>> {
        self.store.get_or_init(|| store.clone());
        if !self.has_index(operation.id()) {
            if let Err(error) = self.build(operation, store).await {
                // Another release can have left files here that only jj reads,
                // or that it throws away and builds again.
                tracing::warn!(
                    operation = %operation.id(),
                    error = format!("{error:#}"),
                    "jj builds the commit index itself"
                );
            }
        }
        self.jj.get_index_at_op(operation, store).await
    }

    /// The commits of `index` are not read: they are those of the parents of
    /// `operation` and those that `operation` itself names.
    fn write_index(
        &self,
        index: Box<dyn MutableIndex>,
        operation: &Operation,
    ) -> IndexStoreResult<Box<dyn ReadonlyIndex>> {
        let Some(store) = self.store.get() else {
            return self.jj.write_index(index, operation);
        };
        if let Err(error) = pollster::block_on(self.write_above_parents(operation, store)) {
            tracing::warn!(
                operation = %operation.id(),
                error = format!("{error:#}"),
                "jj writes the commit index itself"
            );
            return self.jj.write_index(index, operation);
        }
        pollster::block_on(self.jj.get_index_at_op(operation, store))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use jj_lib::config::StackedConfig;
    use jj_lib::op_store::{OpStore as _, RootOperationData};
    use jj_lib::settings::UserSettings;
    use jj_lib::simple_op_store::SimpleOpStore;
    use proptest::prelude::*;

    use super::*;
    use crate::Repository;

    /// One new operation. The numbers choose from what is there, modulo its count.
    #[derive(Clone, Debug)]
    enum Step {
        /// Each commit has the listed parents, and the change id of an old
        /// commit if there is one to replace.
        Commits(usize, Vec<(Vec<usize>, Option<usize>)>),
        Merge(Vec<usize>),
    }

    fn steps() -> impl Strategy<Value = Vec<Step>> {
        let any = || 0..1000usize;
        let commit = (prop::collection::vec(any(), 1..5), prop::option::of(any()));
        let commits = (any(), prop::collection::vec(commit, 0..6));
        let step = prop_oneof![
            4 => commits.prop_map(|(base, commits)| Step::Commits(base, commits)),
            1 => prop::collection::vec(any(), 2..4).prop_map(Step::Merge),
        ];
        prop::collection::vec(step, 1..14)
    }

    /// Run the steps with the store of the repository, which writes an index
    /// for each operation.
    async fn run(repo: &Repository, steps: &[Step]) -> Vec<Operation> {
        let loader = &repo.repo_loader;
        let store = loader.store();
        let mut operations = vec![loader.load_at_head(None).await.unwrap().operation().clone()];
        for step in steps {
            let pick = |number: &usize| operations[number % operations.len()].clone();
            let new = match step {
                Step::Merge(numbers) => {
                    let sides = numbers.iter().map(pick).collect();
                    let merged = loader
                        .merge_operations(sides, None, None, [])
                        .await
                        .unwrap();
                    merged.0.operation().clone()
                }
                Step::Commits(base, commits) => {
                    let base = loader.load_at(&pick(base)).await.unwrap();
                    let mut known: Vec<_> = base.view().heads().iter().cloned().collect();
                    known.push(store.root_commit_id().clone());
                    let mut transaction = base.start_transaction();
                    for (number, (parents, replaced)) in commits.iter().enumerate() {
                        let mut ids: Vec<CommitId> = Vec::new();
                        for parent in parents {
                            let id = &known[parent % known.len()];
                            if !ids.contains(id) && (id != store.root_commit_id()) {
                                ids.push(id.clone());
                            }
                        }
                        if ids.is_empty() {
                            ids.push(store.root_commit_id().clone());
                        }
                        let mut builder = transaction
                            .repo_mut()
                            .new_commit(ids, store.empty_merged_tree())
                            .set_description(format!("{number} {parents:?}"));
                        if let Some(replaced) = replaced {
                            let old = store.get_commit(&known[replaced % known.len()]).unwrap();
                            builder = builder.set_change_id(old.change_id().clone());
                        }
                        known.push(builder.write().await.unwrap().id().clone());
                    }
                    // Only an old operation names this commit then.
                    if let Some((_, Some(hidden))) = commits.first() {
                        let hidden = &known[hidden % known.len()];
                        transaction.repo_mut().remove_head(hidden);
                    }
                    let written = transaction.write("step").await.unwrap();
                    written.leave_unpublished().operation().clone()
                }
            };
            operations.push(new);
        }
        operations
    }

    fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = BTreeMap::new();
        for part in ["segments", "op_links"] {
            for entry in std::fs::read_dir(dir.join(part)).unwrap() {
                let path = entry.unwrap().path();
                let name = path.strip_prefix(dir).unwrap().to_owned();
                files.insert(name, std::fs::read(path).unwrap());
            }
        }
        files
    }

    /// All that jj finds in an index: the commits and who comes before whom.
    fn content(index: &dyn ReadonlyIndex, commits: &[CommitId]) -> Vec<(CommitId, Vec<bool>)> {
        let index = index.as_index();
        let known = commits
            .iter()
            .filter(|id| pollster::block_on(index.has_id(id)).unwrap());
        let known: Vec<_> = known.collect();
        let row = |id: &CommitId| {
            let descendants = known
                .iter()
                .map(|other| pollster::block_on(index.is_ancestor(id, other)).unwrap());
            (id.clone(), descendants.collect())
        };
        known.iter().map(|id| row(id)).collect()
    }

    async fn check(steps: &[Step], order: &[usize]) {
        let (dir, ours, jjs) = (
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
        );
        let settings = UserSettings::from_config_and_home_dir(StackedConfig::with_defaults(), None);
        let settings = settings.unwrap();
        let repo = Repository::new(&settings, dir.path().join("repo"), None).unwrap();
        let operations = run(&repo, steps).await;
        let store = repo.repo_loader.store();

        // The operations and their views.
        let op_store = tempfile::tempdir().unwrap();
        let root_data = RootOperationData {
            root_commit_id: store.root_commit_id().clone(),
        };
        let stock = SimpleOpStore::init(op_store.path(), root_data).unwrap();
        for operation in &operations {
            let data = operation
                .op_store()
                .read_operation(operation.id())
                .await
                .unwrap();
            let view = operation.op_store().read_view(&data.view_id).await.unwrap();
            assert_eq!(stock.write_view(&view).await.unwrap(), data.view_id);
            assert_eq!(stock.write_operation(&data).await.unwrap(), *operation.id());
            for file in [
                Path::new("views").join(data.view_id.hex()),
                Path::new("operations").join(operation.id().hex()),
            ] {
                let read = |dir: &Path| std::fs::read(dir.join(&file)).unwrap();
                assert_eq!(read(&repo.op_store_path), read(op_store.path()), "{file:?}");
            }
        }

        // Indexes built from the operations: the same files as jj.
        DefaultIndexStore::init(ours.path()).unwrap();
        let stock = DefaultIndexStore::init(jjs.path()).unwrap();
        let cache = CacheIndexStore::load(ours.path());
        assert_eq!(cache.name(), stock.name());
        let order = order
            .iter()
            .map(|number| &operations[number % operations.len()]);
        for operation in order.chain(&operations) {
            cache.build(operation, store).await.unwrap();
            stock.get_index_at_op(operation, store).await.unwrap();
        }
        let (ours, jjs) = (files(ours.path()), files(jjs.path()));
        assert_eq!(
            ours.keys().collect::<Vec<_>>(),
            jjs.keys().collect::<Vec<_>>()
        );
        assert!(ours == jjs, "a file has other bytes");

        // Indexes written with each operation: the same content.
        let mut commits = BTreeSet::new();
        for operation in &operations {
            let view = operation.view().await.unwrap();
            commits.extend(view.all_referenced_commit_ids().cloned());
            commits.extend(operation.all_referenced_commit_ids().cloned());
        }
        let commits: Vec<_> = commits.into_iter().collect();
        for operation in &operations {
            let written = repo.repo_loader.index_store();
            let written = written.get_index_at_op(operation, store).await.unwrap();
            let built = stock.get_index_at_op(operation, store).await.unwrap();
            assert_eq!(content(&*written, &commits), content(&*built, &commits));
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]

        #[test]
        fn writes_what_jj_writes(steps in steps(), order in prop::collection::vec(0..1000usize, 0..4)) {
            pollster::block_on(check(&steps, &order));
        }
    }
}
