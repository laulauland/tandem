//! Which immutable objects a checkout still needs, decided without any I/O.
//!
//! A `Walk` starts from root trees and learns of more objects only by being
//! shown the trees it asked for. The driver in `object_fetch` answers each
//! `Step`: it looks an object up on this machine, or fetches a batch from the
//! server.
//!
//! A fetch does not take anything out of the walk. Only an answer does, so a
//! batch that is lost halfway needs no bookkeeping: the next `Step` asks for
//! exactly what is still missing.

use std::collections::{BTreeSet, HashMap, HashSet};

use jj_tandem_jj::protos::simple_store;
use jj_tandem_protocol::object_stream::{ObjectKey, ObjectKind, OBJECT_ID_LEN};

type TreeKey = [u8; OBJECT_ID_LEN];

/// What to do next to finish the walk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// See whether this machine has the object already.
    Look(ObjectKey),
    /// Ask the server for these.
    Fetch(Vec<ObjectKey>),
    Done,
}

/// The part of a tree that is wanted.
///
/// The same prefix rule as jj's sparse patterns: a pattern selects the entry
/// it names and all that is below it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Scope {
    All,
    /// What is left of each path pattern below this tree. No pattern in here
    /// is empty; an empty one means `All`. No patterns select nothing.
    Below(BTreeSet<Vec<String>>),
}

impl Scope {
    /// Everything at or below any of these paths, given as path components.
    pub fn paths(paths: impl IntoIterator<Item = Vec<String>>) -> Self {
        let paths: BTreeSet<_> = paths.into_iter().collect();
        if paths.contains(&Vec::new()) {
            return Self::All;
        }
        Self::Below(paths)
    }

    /// The scope inside the entry `name`, or `None` if nothing in it is wanted.
    fn enter(&self, name: &str) -> Option<Self> {
        let Self::Below(paths) = self else {
            return Some(Self::All);
        };
        let tails: BTreeSet<_> = paths
            .iter()
            .filter(|path| path[0] == name)
            .map(|path| path[1..].to_vec())
            .collect();
        (!tails.is_empty()).then(|| Self::paths(tails))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Walk {
    /// Wanted, and not yet looked up on this machine.
    unchecked: BTreeSet<ObjectKey>,
    /// Wanted, and known to be absent from this machine. Trees sort first, so
    /// a batch that the server cuts short has already revealed more work.
    missing: BTreeSet<ObjectKey>,
    /// Which parts of each tree in the two sets above are wanted.
    awaiting: HashMap<TreeKey, Vec<Scope>>,
    /// Trees already queued per scope. One subtree can be reachable by many
    /// paths; without this, a small nest of shared trees costs exponential
    /// time.
    queued_trees: HashSet<(TreeKey, Scope)>,
    queued_leaves: HashSet<ObjectKey>,
    /// Trees that cannot be had, also when another path leads to them.
    refused_trees: HashSet<TreeKey>,
}

impl Walk {
    pub fn want_tree(&mut self, id: TreeKey, scope: Scope) {
        if scope == Scope::Below(BTreeSet::new()) {
            return;
        }
        if self.refused_trees.contains(&id) || !self.queued_trees.insert((id, scope.clone())) {
            return;
        }
        self.awaiting.entry(id).or_default().push(scope);
        let key = ObjectKey {
            kind: ObjectKind::Tree,
            id,
        };
        if !self.missing.contains(&key) {
            self.unchecked.insert(key);
        }
    }

    /// Want one file or symlink. Trees go through `want_tree`.
    pub fn want_leaf(&mut self, key: ObjectKey) {
        debug_assert_ne!(key.kind, ObjectKind::Tree);
        if self.queued_leaves.insert(key) {
            self.unchecked.insert(key);
        }
    }

    pub fn next(&self, batch_limit: usize) -> Step {
        if let Some(key) = self.unchecked.first() {
            return Step::Look(*key);
        }
        if self.missing.is_empty() {
            return Step::Done;
        }
        Step::Fetch(
            self.missing
                .iter()
                .take(batch_limit.max(1))
                .copied()
                .collect(),
        )
    }

    /// This machine does not have the object.
    pub fn absent(&mut self, key: ObjectKey) {
        if self.unchecked.remove(&key) {
            self.missing.insert(key);
        }
    }

    /// This machine has the tree now. It names what is needed next.
    pub fn tree_arrived(&mut self, id: TreeKey, tree: &simple_store::Tree) {
        let key = ObjectKey {
            kind: ObjectKind::Tree,
            id,
        };
        self.settle(&key);
        for scope in self.awaiting.remove(&id).unwrap_or_default() {
            for entry in &tree.entries {
                self.want_entry(entry, &scope);
            }
        }
    }

    /// This machine has the file or symlink now.
    pub fn leaf_arrived(&mut self, key: ObjectKey) {
        self.settle(&key);
    }

    /// The object cannot be had in a batch. Whoever needs it reads it alone.
    pub fn give_up(&mut self, key: ObjectKey) {
        self.settle(&key);
        if key.kind == ObjectKind::Tree {
            self.awaiting.remove(&key.id);
            self.refused_trees.insert(key.id);
        }
    }

    fn settle(&mut self, key: &ObjectKey) {
        self.unchecked.remove(key);
        self.missing.remove(key);
    }

    fn want_entry(&mut self, entry: &simple_store::tree::Entry, scope: &Scope) {
        use simple_store::tree_value::Value;

        let Some(scope) = scope.enter(&entry.name) else {
            return;
        };
        let value = entry.value.as_ref().and_then(|value| value.value.as_ref());
        let (kind, id) = match value {
            Some(Value::TreeId(id)) => (ObjectKind::Tree, id),
            Some(Value::File(file)) => (ObjectKind::File, &file.id),
            Some(Value::SymlinkId(id)) => (ObjectKind::Symlink, id),
            None => return,
        };
        let Ok(id) = TreeKey::try_from(id.as_slice()) else {
            return;
        };
        match kind {
            ObjectKind::Tree => self.want_tree(id, scope),
            // A pattern that goes on below a file selects nothing.
            _ if scope == Scope::All => self.want_leaf(ObjectKey { kind, id }),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests;
