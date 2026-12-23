use std::collections::{BTreeMap, BTreeSet, HashMap};

use jj_lib::object_id::ObjectId as _;
use jj_tandem_jj::ids;
use jj_tandem_jj::protos::simple_store::{tree, tree_value, Tree, TreeValue};
use jj_tandem_protocol::object_stream::{ObjectKey, ObjectKind};
use proptest::prelude::*;

use super::{Scope, Step, Walk};

/// A directory as a person would draw it. Few names and few contents, so that
/// equal subtrees turn up at different paths.
#[derive(Debug, Clone)]
enum Node {
    File(u8),
    Symlink(u8),
    Dir(BTreeMap<String, Node>),
}

fn dir(entries: impl IntoIterator<Item = (&'static str, Node)>) -> Node {
    Node::Dir(
        entries
            .into_iter()
            .map(|(name, node)| (name.to_string(), node))
            .collect(),
    )
}

/// Every object of a model tree, and every path that reaches one.
#[derive(Debug, Default)]
struct Model {
    trees: HashMap<[u8; 20], Tree>,
    paths: Vec<(Vec<String>, ObjectKey)>,
}

impl Model {
    fn new(root: &Node) -> (Self, [u8; 20]) {
        let mut model = Self::default();
        let key = model.add(root, &mut Vec::new());
        assert_eq!(key.kind, ObjectKind::Tree);
        (model, key.id)
    }

    fn add(&mut self, node: &Node, path: &mut Vec<String>) -> ObjectKey {
        let key = match node {
            Node::File(byte) => key(ObjectKind::File, *byte),
            Node::Symlink(byte) => key(ObjectKind::Symlink, *byte),
            Node::Dir(children) => {
                let entries = children
                    .iter()
                    .map(|(name, child)| {
                        path.push(name.clone());
                        let child = self.add(child, path);
                        path.pop();
                        entry(name, child)
                    })
                    .collect();
                let tree = Tree { entries };
                let id = ids::git_tree(&tree).unwrap().as_bytes().try_into().unwrap();
                self.trees.insert(id, tree);
                ObjectKey {
                    kind: ObjectKind::Tree,
                    id,
                }
            }
        };
        self.paths.push((path.clone(), key));
        key
    }

    /// The specification: compare whole paths, and stop at each tree that the
    /// server would not give.
    fn wanted(&self, sparse: &[Vec<String>], refused: &BTreeSet<ObjectKey>) -> BTreeSet<ObjectKey> {
        let refused_paths: Vec<_> = self
            .paths
            .iter()
            .filter(|(_, key)| key.kind == ObjectKind::Tree && refused.contains(key))
            .map(|(path, _)| path)
            .collect();
        self.paths
            .iter()
            .filter(|(path, key)| {
                sparse.iter().any(|pattern| {
                    path.starts_with(pattern)
                        || (key.kind == ObjectKind::Tree && pattern.starts_with(path))
                }) && !refused_paths
                    .iter()
                    .any(|refused| path.starts_with(refused) && path != *refused)
            })
            .map(|(_, key)| *key)
            .collect()
    }
}

fn key(kind: ObjectKind, byte: u8) -> ObjectKey {
    ObjectKey {
        kind,
        id: [byte; 20],
    }
}

fn entry(name: &str, key: ObjectKey) -> tree::Entry {
    let id = key.id.to_vec();
    let value = match key.kind {
        ObjectKind::Tree => tree_value::Value::TreeId(id),
        ObjectKind::Symlink => tree_value::Value::SymlinkId(id),
        ObjectKind::File => tree_value::Value::File(tree_value::File {
            id,
            ..Default::default()
        }),
    };
    tree::Entry {
        name: name.into(),
        value: Some(TreeValue { value: Some(value) }),
    }
}

#[derive(Debug, Default)]
struct Trace {
    looked: Vec<ObjectKey>,
    fetches: Vec<Vec<ObjectKey>>,
    answered: Vec<ObjectKey>,
}

/// Drive a walk to its end. `answers[i]` is how many ids the server answers in
/// round `i` before the stream stops; 0 is a stream that broke at once.
fn drive(
    walk: &mut Walk,
    model: &Model,
    held: &BTreeSet<ObjectKey>,
    refused: &BTreeSet<ObjectKey>,
    answers: &[usize],
    batch_limit: usize,
) -> Trace {
    let mut trace = Trace::default();
    let mut held = held.clone();
    let mut answers = answers.iter().copied().chain(std::iter::repeat(usize::MAX));
    let arrive = |walk: &mut Walk, key: ObjectKey| match key.kind {
        ObjectKind::Tree => walk.tree_arrived(key.id, &model.trees[&key.id]),
        _ => walk.leaf_arrived(key),
    };
    loop {
        match walk.next(batch_limit) {
            Step::Look(key) => {
                trace.looked.push(key);
                if held.contains(&key) {
                    arrive(walk, key);
                } else {
                    walk.absent(key);
                }
            }
            Step::Fetch(batch) => {
                for key in batch.iter().take(answers.next().unwrap()) {
                    trace.answered.push(*key);
                    if refused.contains(key) {
                        walk.give_up(*key);
                    } else {
                        arrive(walk, *key);
                        held.insert(*key);
                    }
                }
                trace.fetches.push(batch);
            }
            Step::Done => return trace,
        }
    }
}

fn scope(sparse: &[Vec<String>]) -> Scope {
    Scope::paths(sparse.iter().cloned())
}

fn pattern(path: &str) -> Vec<String> {
    path.split('/').map(str::to_string).collect()
}

fn arb_node() -> impl Strategy<Value = Node> {
    let leaf = prop_oneof![
        3 => (0..6u8).prop_map(Node::File),
        // The same ids as the files: the kind is part of the key.
        1 => (0..6u8).prop_map(Node::Symlink),
    ];
    leaf.prop_recursive(4, 40, 4, |inner| {
        prop::collection::btree_map("[a-d]", inner, 0..4).prop_map(Node::Dir)
    })
}

fn arb_root() -> impl Strategy<Value = Node> {
    prop::collection::btree_map("[a-d]", arb_node(), 0..5).prop_map(Node::Dir)
}

fn arb_sparse() -> impl Strategy<Value = Vec<Vec<String>>> {
    prop::collection::vec(prop::collection::vec("[a-d]", 0..4), 0..4)
}

proptest! {
    #[test]
    fn a_walk_asks_for_exactly_the_wanted_objects_that_are_absent(
        root in arb_root(),
        sparse in arb_sparse(),
        held in prop::collection::vec(any::<prop::sample::Index>(), 0..12),
        refused in prop::collection::vec(any::<prop::sample::Index>(), 0..3),
        answers in prop::collection::vec(0..5usize, 0..12),
        batch_limit in 1..8usize,
    ) {
        let (model, root) = Model::new(&root);
        let pick = |indexes: Vec<prop::sample::Index>| -> BTreeSet<ObjectKey> {
            indexes.iter().map(|index| index.get(&model.paths).1).collect()
        };
        let held = pick(held);
        let refused: BTreeSet<_> = pick(refused).difference(&held).copied().collect();
        let wanted = model.wanted(&sparse, &refused);

        let mut walk = Walk::default();
        walk.want_tree(root, scope(&sparse));
        let trace = drive(&mut walk, &model, &held, &refused, &answers, batch_limit);

        // The root is looked at if any path is wanted, also one that is not there.
        let root = ObjectKey { kind: ObjectKind::Tree, id: root };
        let mut expected: BTreeSet<_> = wanted.difference(&held).copied().collect();
        if !sparse.is_empty() && !held.contains(&root) {
            expected.insert(root);
        }
        let mut answered = trace.answered.clone();
        answered.sort();
        prop_assert_eq!(answered, expected.into_iter().collect::<Vec<_>>());
        for batch in &trace.fetches {
            prop_assert!(!batch.is_empty() && batch.len() <= batch_limit);
            prop_assert!(batch.is_sorted_by(|a, b| a < b), "sorted, no duplicates");
        }
        prop_assert_eq!(walk.next(batch_limit), Step::Done);
    }

    #[test]
    fn without_sparse_paths_each_object_is_handled_once(
        root in arb_root(),
        answers in prop::collection::vec(0..5usize, 0..12),
        batch_limit in 1..8usize,
    ) {
        let (model, root) = Model::new(&root);
        let mut walk = Walk::default();
        walk.want_tree(root, Scope::All);
        let none = BTreeSet::new();
        let trace = drive(&mut walk, &model, &none, &none, &answers, batch_limit);
        let mut answered = trace.answered.clone();
        answered.sort();
        let every: BTreeSet<_> = model.paths.iter().map(|(_, key)| *key).collect();
        prop_assert_eq!(answered, every.into_iter().collect::<Vec<_>>());
    }
}

#[test]
fn a_level_is_one_batch() {
    let root = dir([
        ("a", dir([("x", Node::File(1)), ("y", Node::File(2))])),
        ("b", dir([("z", Node::File(3))])),
        ("c", Node::File(4)),
    ]);
    let (model, root) = Model::new(&root);
    let mut walk = Walk::default();
    walk.want_tree(root, Scope::All);
    let none = BTreeSet::new();
    let trace = drive(&mut walk, &model, &none, &none, &[], 100);
    let sizes: Vec<_> = trace.fetches.iter().map(Vec::len).collect();
    assert_eq!(sizes, [1, 3, 3]);
}

#[test]
fn a_broken_batch_asks_only_for_the_rest() {
    let mut walk = Walk::default();
    let keys = [1, 2, 3].map(|byte| key(ObjectKind::File, byte));
    for key in keys {
        walk.want_leaf(key);
        walk.absent(key);
    }
    assert_eq!(walk.next(10), Step::Fetch(keys.to_vec()));
    assert_eq!(
        walk.next(10),
        Step::Fetch(keys.to_vec()),
        "asking changes nothing"
    );
    walk.leaf_arrived(keys[0]);
    walk.give_up(keys[1]);
    assert_eq!(walk.next(10), Step::Fetch(vec![keys[2]]));
    // Wanting an object again does not bring it back.
    walk.want_leaf(keys[0]);
    walk.leaf_arrived(keys[2]);
    assert_eq!(walk.next(10), Step::Done);
}

#[test]
fn nested_shared_trees_take_linear_work() {
    // Each level names the level below twice: 2^40 paths, 41 objects.
    let mut trees = HashMap::new();
    let mut below = key(ObjectKind::File, 1);
    for _ in 0..40 {
        let tree = Tree {
            entries: vec![entry("a", below), entry("b", below)],
        };
        let id = ids::git_tree(&tree).unwrap().as_bytes().try_into().unwrap();
        trees.insert(id, tree);
        below = ObjectKey {
            kind: ObjectKind::Tree,
            id,
        };
    }
    let model = Model {
        trees,
        paths: Vec::new(),
    };
    let mut walk = Walk::default();
    walk.want_tree(below.id, Scope::All);
    let none = BTreeSet::new();
    let trace = drive(&mut walk, &model, &none, &none, &[], 100);
    assert_eq!(trace.answered.len(), 41);
    assert_eq!(trace.looked.len(), 41);
}

#[test]
fn a_tree_wanted_again_with_more_paths_is_read_again() {
    let root = dir([("a", dir([("x", Node::File(1)), ("y", Node::File(2))]))]);
    let (model, root) = Model::new(&root);
    let none = BTreeSet::new();
    let mut walk = Walk::default();
    walk.want_tree(root, scope(&[pattern("a/x")]));
    let first = drive(&mut walk, &model, &none, &none, &[], 100);
    assert!(first.answered.contains(&key(ObjectKind::File, 1)));
    assert!(!first.answered.contains(&key(ObjectKind::File, 2)));
    walk.want_tree(root, scope(&[pattern("a/y")]));
    let second = drive(&mut walk, &model, &none, &none, &[], 100);
    assert!(second.answered.contains(&key(ObjectKind::File, 2)));
}

#[test]
fn a_refused_tree_is_not_asked_for_again_at_another_path() {
    let empty = || dir([]);
    let root = dir([("b", empty()), ("d", dir([("d", empty())]))]);
    let (model, root) = Model::new(&root);
    let empty_id = *model
        .trees
        .iter()
        .find(|(_, tree)| tree.entries.is_empty())
        .unwrap()
        .0;
    let refused = BTreeSet::from([ObjectKey {
        kind: ObjectKind::Tree,
        id: empty_id,
    }]);
    let mut walk = Walk::default();
    // The two paths want different parts of the one tree.
    walk.want_tree(root, scope(&[pattern("b/a"), pattern("d")]));
    let trace = drive(&mut walk, &model, &BTreeSet::new(), &refused, &[], 1);
    assert_eq!(trace.answered.len(), 3);
}
