//! Which objects a publish has to write.
//!
//! An operation is restorable when the bucket holds everything its commits
//! reach. This module decides what is still missing for that, as a pure walk
//! over object ids: it reads an [`ObjectGraph`], asks which objects are known
//! to be there with all that they name, and lists the rest. It writes nothing
//! and knows no bucket.
//!
//! The cost follows the change. The walk stops at each known object, and below
//! a new commit it enters only the subtrees that differ from the same path in a
//! parent commit.

use anyhow::Result;
use jj_lib::backend::{CommitId, Tree, TreeId, TreeValue};
use jj_lib::object_id::ObjectId as _;
use jj_tandem_wal::RecordKind;
use std::collections::HashSet;

pub(super) type ObjectKey = (RecordKind, Vec<u8>);

/// The ids that a commit holds.
#[derive(Clone)]
pub(super) struct CommitNode {
    pub parents: Vec<CommitId>,
    /// Every term of the root tree. More than one if the commit is conflicted.
    pub trees: Vec<TreeId>,
}

/// Read access to commits and trees. `None` means that no copy can be found.
pub(super) trait ObjectGraph {
    fn commit(&self, id: &CommitId) -> Result<Option<CommitNode>>;
    fn tree(&self, id: &TreeId) -> Result<Option<Tree>>;
}

/// What the walk found below one set of roots.
#[derive(Default)]
pub(super) struct Delta {
    /// The objects that are not known. A commit comes after its trees and after
    /// its parents, so a prefix of this list never names a commit whose contents
    /// are in the rest.
    pub objects: Vec<ObjectKey>,
    /// Commits and trees that the walk needed and could not read.
    pub missing: Vec<ObjectKey>,
}

/// A walk that continues over several sets of roots and names each object once.
pub(super) struct Walk<'a, G, K> {
    graph: &'a G,
    is_known: K,
    named: HashSet<ObjectKey>,
}

impl<'a, G, K> Walk<'a, G, K>
where
    G: ObjectGraph,
    K: Fn(&ObjectKey) -> Result<bool>,
{
    /// `is_known` tells if an object is there with all that it names.
    pub(super) fn new(graph: &'a G, is_known: K) -> Self {
        Self {
            graph,
            is_known,
            named: HashSet::new(),
        }
    }

    /// Take `objects`, the result of another walk, as named.
    pub(super) fn skip(&mut self, objects: &[ObjectKey]) {
        self.named.extend(objects.iter().cloned());
    }

    pub(super) fn extend(&mut self, roots: impl IntoIterator<Item = CommitId>) -> Result<Delta> {
        enum Step {
            Visit(CommitId),
            Name(ObjectKey, CommitNode),
        }

        let mut delta = Delta::default();
        let mut stack: Vec<Step> = roots.into_iter().map(Step::Visit).collect();
        while let Some(step) = stack.pop() {
            match step {
                Step::Visit(id) => {
                    let key = (RecordKind::Commit, id.to_bytes());
                    if !self.is_new(&key)? {
                        continue;
                    }
                    let Some(node) = self.graph.commit(&id)? else {
                        delta.missing.push(key);
                        continue;
                    };
                    let parents = node.parents.clone();
                    stack.push(Step::Name(key, node));
                    stack.extend(parents.into_iter().map(Step::Visit));
                }
                Step::Name(key, node) => {
                    self.name_changed_trees(&node, &mut delta)?;
                    delta.objects.push(key);
                }
            }
        }
        Ok(delta)
    }

    /// True once for each object that is not known.
    fn is_new(&mut self, key: &ObjectKey) -> Result<bool> {
        Ok(!self.named.contains(key) && !(self.is_known)(key)? && self.named.insert(key.clone()))
    }

    /// Name what the trees of `node` add to the trees of its parents.
    fn name_changed_trees(&mut self, node: &CommitNode, delta: &mut Delta) -> Result<()> {
        let mut parent_trees = Vec::new();
        for parent in &node.parents {
            if let Some(parent) = self.graph.commit(parent)? {
                parent_trees.extend(parent.trees);
            }
        }

        let mut pending: Vec<(TreeId, Vec<TreeId>)> = node
            .trees
            .iter()
            .map(|tree| (tree.clone(), parent_trees.clone()))
            .collect();
        while let Some((id, bases)) = pending.pop() {
            let key = (RecordKind::Tree, id.to_bytes());
            if bases.contains(&id) || !self.is_new(&key)? {
                continue;
            }
            let Some(tree) = self.graph.tree(&id)? else {
                delta.missing.push(key);
                continue;
            };
            delta.objects.push(key);

            // A base that cannot be read only makes the walk name more.
            let mut base_trees = Vec::new();
            for base in &bases {
                base_trees.extend(self.graph.tree(base)?);
            }
            for entry in tree.entries() {
                let same_path = |base: &Tree| base.value(entry.name()).cloned();
                let base_values: Vec<TreeValue> = base_trees.iter().filter_map(same_path).collect();
                match entry.value() {
                    TreeValue::Tree(child) => {
                        pending.push((child.clone(), subtrees(&base_values)));
                    }
                    value => {
                        let Some(key) = content_key(value) else {
                            continue;
                        };
                        let unchanged = base_values
                            .iter()
                            .any(|base| content_key(base).as_ref() == Some(&key));
                        if !unchanged && self.is_new(&key)? {
                            delta.objects.push(key);
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

/// What the trees of one commit add to those of its parents, without what
/// `is_known`. The commit itself is not in the result.
pub(super) fn objects_in_commit<G: ObjectGraph>(
    graph: &G,
    node: &CommitNode,
    is_known: impl Fn(&ObjectKey) -> Result<bool>,
) -> Result<Delta> {
    let mut delta = Delta::default();
    Walk::new(graph, is_known).name_changed_trees(node, &mut delta)?;
    Ok(delta)
}

fn subtrees(values: &[TreeValue]) -> Vec<TreeId> {
    values
        .iter()
        .filter_map(|value| match value {
            TreeValue::Tree(id) => Some(id.clone()),
            _ => None,
        })
        .collect()
}

/// The object behind a tree entry that is not a directory. A submodule names a
/// commit of another repository, which is not ours to store.
fn content_key(value: &TreeValue) -> Option<ObjectKey> {
    match value {
        TreeValue::File { id, .. } => Some((RecordKind::File, id.to_bytes())),
        TreeValue::Symlink(id) => Some((RecordKind::Symlink, id.to_bytes())),
        TreeValue::Tree(_) | TreeValue::GitSubmodule(_) => None,
    }
}

#[cfg(test)]
mod tests;
