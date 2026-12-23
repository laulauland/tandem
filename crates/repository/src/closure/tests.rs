use super::*;
use jj_lib::backend::{CopyId, FileId, SymlinkId};
use jj_lib::repo_path::RepoPathComponentBuf;
use proptest::prelude::*;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};

/// A content-addressed store in memory that counts what the walk reads.
#[derive(Default)]
struct Store {
    commits: HashMap<CommitId, CommitNode>,
    trees: HashMap<TreeId, Tree>,
    tree_ids: BTreeMap<String, TreeId>,
    read_trees: RefCell<Vec<TreeId>>,
}

impl ObjectGraph for Store {
    fn commit(&self, id: &CommitId) -> Result<Option<CommitNode>> {
        Ok(self.commits.get(id).cloned())
    }

    fn tree(&self, id: &TreeId) -> Result<Option<Tree>> {
        self.read_trees.borrow_mut().push(id.clone());
        Ok(self.trees.get(id).cloned())
    }
}

type Files = BTreeMap<String, TreeValue>;

impl Store {
    fn write_tree(&mut self, files: &Files) -> TreeId {
        let mut names: BTreeMap<&str, Files> = BTreeMap::new();
        for (path, value) in files {
            let (name, rest) = path.split_once('/').unwrap_or((path, ""));
            names
                .entry(name)
                .or_default()
                .insert(rest.to_string(), value.clone());
        }
        let entries = names
            .into_iter()
            .map(|(name, below)| {
                let value = match below.get("") {
                    Some(value) => value.clone(),
                    None => TreeValue::Tree(self.write_tree(&below)),
                };
                (RepoPathComponentBuf::new(name).unwrap(), value)
            })
            .collect();
        let tree = Tree::from_sorted_entries(entries);
        let next = self.tree_ids.len() as u32;
        let id = self
            .tree_ids
            .entry(format!("{tree:?}"))
            .or_insert_with(|| TreeId::new(next.to_be_bytes().to_vec()))
            .clone();
        self.trees.insert(id.clone(), tree);
        id
    }

    fn write_commit(&mut self, parents: &[&CommitId], terms: &[&Files]) -> CommitId {
        let trees = terms.iter().map(|files| self.write_tree(files)).collect();
        let id = CommitId::new((self.commits.len() as u32).to_be_bytes().to_vec());
        let node = CommitNode {
            parents: parents.iter().map(|id| (*id).clone()).collect(),
            trees,
        };
        self.commits.insert(id.clone(), node);
        id
    }

    /// The model: read everything below `roots`, with no shortcut.
    fn everything_below(&self, roots: &[CommitId]) -> HashSet<ObjectKey> {
        let mut found = HashSet::new();
        let mut commits = roots.to_vec();
        while let Some(id) = commits.pop() {
            if !found.insert((RecordKind::Commit, id.to_bytes())) {
                continue;
            }
            let node = &self.commits[&id];
            commits.extend(node.parents.iter().cloned());
            let mut trees = node.trees.clone();
            while let Some(id) = trees.pop() {
                found.insert((RecordKind::Tree, id.to_bytes()));
                for entry in self.trees[&id].entries() {
                    match entry.value() {
                        TreeValue::Tree(id) => trees.push(id.clone()),
                        TreeValue::File { id, .. } => {
                            found.insert((RecordKind::File, id.to_bytes()));
                        }
                        TreeValue::Symlink(id) => {
                            found.insert((RecordKind::Symlink, id.to_bytes()));
                        }
                        TreeValue::GitSubmodule(_) => {}
                    }
                }
            }
        }
        found
    }

    fn walk(&self, known: &HashSet<ObjectKey>, roots: &[CommitId]) -> Delta {
        Walk::new(self, |key: &ObjectKey| Ok(known.contains(key)))
            .extend(roots.iter().cloned())
            .unwrap()
    }
}

fn commit_key(id: &CommitId) -> ObjectKey {
    (RecordKind::Commit, id.to_bytes())
}

fn file(content: u8) -> TreeValue {
    TreeValue::File {
        id: FileId::new(vec![content]),
        executable: false,
        copy_id: CopyId::placeholder(),
    }
}

fn files(entries: &[(&str, TreeValue)]) -> Files {
    entries
        .iter()
        .map(|(path, value)| (path.to_string(), value.clone()))
        .collect()
}

fn keys(objects: &[ObjectKey]) -> HashSet<ObjectKey> {
    let keys: HashSet<_> = objects.iter().cloned().collect();
    assert_eq!(keys.len(), objects.len(), "an object is named twice");
    keys
}

// ─── Random histories ─────────────────────────────────────────────────────────

/// `d` and `e` are a file in some commits and a directory in others.
const PATHS: [&str; 8] = ["a", "b", "d", "d/a", "d/b", "d/e/a", "e", "e/a"];

#[derive(Debug, Clone)]
struct NewCommit {
    /// Which earlier commits are the parents. None makes a root.
    parents: Vec<prop::sample::Index>,
    /// Edits per tree term. Three terms make a conflicted commit.
    terms: Vec<Vec<(usize, Option<TreeValue>)>>,
}

fn value() -> impl Strategy<Value = TreeValue> {
    // Few contents, so that equal files and equal directories are common.
    prop_oneof![
        6 => (0..4u8, any::<bool>()).prop_map(|(content, executable)| TreeValue::File {
            id: FileId::new(vec![content]),
            executable,
            copy_id: CopyId::placeholder(),
        }),
        1 => (0..2u8).prop_map(|target| TreeValue::Symlink(SymlinkId::new(vec![target]))),
        1 => (0..2u8).prop_map(|commit| TreeValue::GitSubmodule(CommitId::new(vec![commit]))),
    ]
}

fn new_commit() -> impl Strategy<Value = NewCommit> {
    let edits = || prop::collection::vec((0..PATHS.len(), prop::option::of(value())), 0..4);
    (
        prop::collection::vec(any::<prop::sample::Index>(), 0..3),
        prop_oneof![
            4 => prop::collection::vec(edits(), 1),
            1 => prop::collection::vec(edits(), 3),
        ],
    )
        .prop_map(|(parents, terms)| NewCommit { parents, terms })
}

fn edit(files: &mut Files, path: &str, value: &Option<TreeValue>) {
    let inside = format!("{path}/");
    files.retain(|other, _| {
        other != path && !other.starts_with(&inside) && !path.starts_with(&format!("{other}/"))
    });
    if let Some(value) = value {
        files.insert(path.to_string(), value.clone());
    }
}

fn build(history: &[NewCommit]) -> (Store, Vec<CommitId>) {
    let mut store = Store::default();
    let mut commits: Vec<CommitId> = Vec::new();
    let mut contents: Vec<Files> = Vec::new();
    for new in history {
        let parents: Vec<usize> = match commits.len() {
            0 => Vec::new(),
            len => new.parents.iter().map(|parent| parent.index(len)).collect(),
        };
        let mut base = Files::new();
        for parent in &parents {
            for (path, value) in &contents[*parent] {
                edit(&mut base, path, &Some(value.clone()));
            }
        }
        let terms: Vec<Files> = new
            .terms
            .iter()
            .map(|edits| {
                let mut files = base.clone();
                for (path, value) in edits {
                    edit(&mut files, PATHS[*path], value);
                }
                files
            })
            .collect();
        let parents: Vec<&CommitId> = parents.iter().map(|parent| &commits[*parent]).collect();
        let id = store.write_commit(&parents, &terms.iter().collect::<Vec<_>>());
        commits.push(id);
        contents.push(terms[0].clone());
    }
    (store, commits)
}

fn pick(commits: &[CommitId], indexes: &[prop::sample::Index]) -> Vec<CommitId> {
    indexes
        .iter()
        .map(|index| index.get(commits).clone())
        .collect()
}

fn commits_of(objects: &HashSet<ObjectKey>) -> HashSet<ObjectKey> {
    let commits = objects
        .iter()
        .filter(|(kind, _)| *kind == RecordKind::Commit);
    commits.cloned().collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn the_delta_and_the_restorable_history_are_the_full_history(
        history in prop::collection::vec(new_commit(), 1..10),
        restorable in prop::collection::vec(any::<prop::sample::Index>(), 0..3),
        only_commits: bool,
        roots in prop::collection::vec(any::<prop::sample::Index>(), 1..4),
    ) {
        let (store, commits) = build(&history);
        let before = store.everything_below(&pick(&commits, &restorable));
        // What a checkpoint proves is only the commits, from which all else
        // follows.
        let known = if only_commits { commits_of(&before) } else { before.clone() };
        let roots = pick(&commits, &roots);
        let wanted = store.everything_below(&roots);

        let delta = store.walk(&known, &roots);

        prop_assert!(delta.missing.is_empty());
        let added = keys(&delta.objects);
        prop_assert!(added.is_subset(&wanted));
        prop_assert!(wanted.is_subset(&added.union(&before).cloned().collect()));
        let new_commits = commits_of(&wanted.difference(&before).cloned().collect());
        prop_assert_eq!(commits_of(&added), new_commits);
        prop_assert!(only_commits || added.is_disjoint(&before));

        // Every prefix that ends in a commit completes that commit.
        let mut written = before.clone();
        for key in &delta.objects {
            written.insert(key.clone());
            if key.0 == RecordKind::Commit {
                let below = store.everything_below(&[CommitId::new(key.1.clone())]);
                prop_assert!(below.is_subset(&written));
            }
        }

        // One walk over the roots in turn adds the same objects, each once. If
        // only commits are known, another order can name other known trees.
        let mut walk = Walk::new(&store, |key: &ObjectKey| Ok(known.contains(key)));
        let mut in_turn = Vec::new();
        for root in roots {
            in_turn.extend(walk.extend([root]).unwrap().objects);
        }
        prop_assert_eq!(&keys(&in_turn) | &before, &added | &before);
    }

    #[test]
    fn a_lost_object_is_missing_exactly_when_the_delta_needs_it(
        history in prop::collection::vec(new_commit(), 1..8),
        restorable in prop::collection::vec(any::<prop::sample::Index>(), 0..3),
        root: prop::sample::Index,
        lost: prop::sample::Index,
    ) {
        let (mut store, commits) = build(&history);
        let known = commits_of(&store.everything_below(&pick(&commits, &restorable)));
        let root = root.get(&commits).clone();
        let delta = store.walk(&known, std::slice::from_ref(&root));
        let mut readable: Vec<ObjectKey> = store
            .everything_below(std::slice::from_ref(&root))
            .into_iter()
            .filter(|(kind, _)| matches!(kind, RecordKind::Commit | RecordKind::Tree))
            .collect();
        // A set has a random order, and a failing case has to repeat.
        readable.sort_by_key(|(kind, id)| (*kind == RecordKind::Tree, id.clone()));
        let lost = lost.get(&readable).clone();
        match lost.0 {
            RecordKind::Commit => {
                store.commits.remove(&CommitId::new(lost.1.clone()));
            }
            _ => {
                store.trees.remove(&TreeId::new(lost.1.clone()));
            }
        }

        let after_loss = store.walk(&known, &[root]);

        if delta.objects.contains(&lost) {
            prop_assert!(after_loss.missing.contains(&lost));
        } else {
            prop_assert!(after_loss.missing.is_empty());
        }
    }
}

// ─── Cost ─────────────────────────────────────────────────────────────────────

#[test]
fn a_small_change_reads_only_the_directories_on_its_path() {
    let mut store = Store::default();
    let mut before = Files::new();
    for directory in 0..50 {
        for name in 0..4 {
            before.insert(format!("d{directory:02}/sub/{name}"), file(directory));
        }
    }
    let base = store.write_commit(&[], &[&before]);
    let mut after = before.clone();
    after.insert("d07/sub/1".to_string(), file(200));
    let tip = store.write_commit(&[&base], &[&after]);

    let delta = store.walk(
        &HashSet::from([commit_key(&base)]),
        std::slice::from_ref(&tip),
    );

    // The root, `d07` and `d07/sub`, each in the new commit and in its parent.
    assert_eq!(store.read_trees.borrow().len(), 6);
    let kinds: Vec<RecordKind> = delta.objects.iter().map(|(kind, _)| *kind).collect();
    assert_eq!(
        kinds
            .iter()
            .filter(|kind| **kind == RecordKind::Tree)
            .count(),
        3
    );
    assert_eq!(delta.objects.len(), 5, "three trees, one file, one commit");
}

#[test]
fn a_change_of_mode_or_name_reuses_what_a_parent_has_at_the_same_path() {
    let mut store = Store::default();
    let executable = TreeValue::File {
        id: FileId::new(vec![1]),
        executable: true,
        copy_id: CopyId::placeholder(),
    };
    let base = store.write_commit(&[], &[&files(&[("a", file(1)), ("d/b", file(2))])]);
    let mode = store.write_commit(&[&base], &[&files(&[("a", executable), ("d/b", file(2))])]);
    let link = TreeValue::Symlink(SymlinkId::new(vec![1]));
    let kind = store.write_commit(&[&base], &[&files(&[("a", link), ("d/b", file(2))])]);
    let known = HashSet::from([commit_key(&base)]);

    let contents = |commit: CommitId| -> Vec<ObjectKey> {
        let mut objects = store.walk(&known, &[commit]).objects;
        objects.retain(|(kind, _)| !matches!(kind, RecordKind::Tree | RecordKind::Commit));
        objects
    };

    assert_eq!(contents(mode), []);
    // The same id, but another kind of object.
    assert_eq!(contents(kind), [(RecordKind::Symlink, vec![1])]);
}

/// The new form of a rewritten commit is not a child of the old form, so the
/// parents alone would not show that its files are stored.
#[test]
fn a_rewritten_commit_costs_only_what_the_rewrite_changed() {
    let mut store = Store::default();
    let base = store.write_commit(&[], &[&Files::new()]);
    let mut large = Files::new();
    for name in 0..50 {
        large.insert(format!("big/{name:02}"), file(name));
    }
    let old = store.write_commit(&[&base], &[&large]);
    let described = store.write_commit(&[&base], &[&large]);
    large.insert("note".to_string(), file(200));
    let amended = store.write_commit(&[&base], &[&large]);
    let known = store.everything_below(&[old]);

    let described_delta = store.walk(&known, std::slice::from_ref(&described));
    let amended_delta = store.walk(&known, &[amended]);

    assert_eq!(described_delta.objects, [commit_key(&described)]);
    assert_eq!(amended_delta.objects.len(), 3, "root tree, note, commit");
}
