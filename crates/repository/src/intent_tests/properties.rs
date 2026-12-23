//! Random histories, landed under random failures, against a simple model.
//!
//! The model knows nothing of trees or object IDs. A file is a sum of values:
//! rebasing adds the new parents and subtracts the old ones, and a file is
//! resolved when a single value remains. The model remembers what landed from
//! what, and so which commits a land must leave out. For the other commits a
//! land must give what `jj rebase` gives, and jj-lib itself says what that is:
//! see `plain_rebase`.

use super::{land_request, noise, remove, write, Bucket, TestRepo, ADMIN};
use crate::LandConflict;
use jj_lib::commit::Commit;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPath;
use jj_lib::rewrite::{
    move_commits, EmptyBehavior, MoveCommitsLocation, MoveCommitsTarget, RebaseOptions,
    RebasedCommit,
};
use jj_tandem_protocol::forge::LandRequest;
use proptest::prelude::*;
use std::collections::{BTreeMap, BTreeSet, HashMap};

const PATHS: [&str; 3] = ["a", "dir/b", "dir/c"];
/// Single lines, so that a file merges as a whole or not at all.
const CONTENTS: [&[u8]; 4] = [b"", b"one\n", b"two\n", b"\xff\x00 no newline"];

/// How often each value counts. `None` is an absent file.
type Value = BTreeMap<Option<usize>, i32>;
type Files = Vec<Value>;

fn combine(terms: &[(&Files, i32)]) -> Files {
    (0..PATHS.len())
        .map(|path| {
            let mut sum = Value::new();
            for (files, sign) in terms {
                for (content, count) in &files[path] {
                    *sum.entry(*content).or_default() += sign * count;
                }
            }
            sum.retain(|_, count| *count != 0);
            sum
        })
        .collect()
}

/// A value that every side changed to is the result, as in jj.
fn resolve(files: Files) -> Files {
    files
        .into_iter()
        .map(|value| {
            let winner = value.iter().find(|(_, count)| **count > 0).unwrap().0;
            if value.len() <= 2 && value.values().filter(|count| **count > 0).count() == 1 {
                Value::from([(*winner, 1)])
            } else {
                value
            }
        })
        .collect()
}

fn is_resolved(value: &Value) -> bool {
    value.len() == 1
}

#[derive(Clone, Debug)]
struct Node {
    parents: Vec<usize>,
    files: Files,
    description: String,
    /// The node this one was landed from, which has the same change ID.
    origin: usize,
    /// The node that this one is the land of.
    source: Option<usize>,
}

/// Every commit there is. Node 0 is the root commit.
struct Model {
    nodes: Vec<Node>,
    main: Option<usize>,
}

enum Outcome {
    NoChange,
    Conflict(Vec<String>),
    Moved(usize),
}

impl Model {
    fn new() -> Self {
        Self {
            nodes: vec![Node {
                parents: vec![],
                files: vec![Value::from([(None, 1)]); PATHS.len()],
                description: String::new(),
                origin: 0,
                source: None,
            }],
            main: None,
        }
    }

    fn ancestors(&self, heads: &[usize]) -> BTreeSet<usize> {
        let mut seen = BTreeSet::new();
        let mut pending = heads.to_vec();
        while let Some(node) = pending.pop() {
            if seen.insert(node) {
                pending.extend(&self.nodes[node].parents);
            }
        }
        seen
    }

    /// The merged files of several commits, conflicts included.
    fn merged(&self, commits: &[usize]) -> Files {
        let mut result = self.nodes[commits[0]].files.clone();
        for index in 1..commits.len() {
            let before = self.ancestors(&commits[..index]);
            let common: BTreeSet<_> = self
                .ancestors(&commits[index..=index])
                .intersection(&before)
                .copied()
                .collect();
            let heads: Vec<_> = common
                .iter()
                .copied()
                .filter(|node| {
                    !common
                        .iter()
                        .any(|other| other != node && self.ancestors(&[*other]).contains(node))
                })
                .collect();
            let base = self.merged(&heads);
            let side = &self.nodes[commits[index]].files;
            result = combine(&[(&result, 1), (&base, -1), (side, 1)]);
        }
        result
    }

    fn parent_files(&self, parents: &[usize]) -> Files {
        match parents {
            [parent] => self.nodes[*parent].files.clone(),
            _ => resolve(self.merged(parents)),
        }
    }

    /// The files of `node` on new parents.
    fn rebased(&self, node: &Node, parents: &[usize]) -> Files {
        let files_of = |nodes: &[usize]| -> Vec<Files> {
            let files = nodes.iter().map(|node| self.nodes[*node].files.clone());
            files.collect()
        };
        // As in `jj rebase`, a commit whose parents look the same keeps its
        // files, even a merge whose sides now have another common ancestor.
        if files_of(&node.parents) == files_of(parents) {
            return node.files.clone();
        }
        let old_base = self.parent_files(&node.parents);
        let new_base = self.parent_files(parents);
        resolve(combine(&[
            (&new_base, 1),
            (&old_base, -1),
            (&node.files, 1),
        ]))
    }

    /// The commits that `source` has and `main` has not, parents first.
    fn stack(&self, source: usize, main: usize) -> Vec<usize> {
        let there = self.ancestors(&[main]);
        let stack = self.ancestors(&[source]);
        stack.difference(&there).copied().collect()
    }

    /// The part of the stack that has to land. A source built on `main` lands
    /// as it is. Else a commit is left out if it landed, or one above it did.
    fn to_land(&self, source: usize, main: usize) -> Vec<usize> {
        let mut stack = self.stack(source, main);
        if !self.ancestors(&[source]).contains(&main) {
            let mut landed: Vec<_> = self
                .ancestors(&[main])
                .iter()
                .filter_map(|node| self.nodes[*node].source)
                .collect();
            landed.retain(|node| stack.contains(node));
            let landed = self.ancestors(&landed);
            stack.retain(|node| !landed.contains(node));
        }
        stack
    }

    fn add(&mut self, node: Node) -> usize {
        self.nodes.push(node);
        self.nodes.len() - 1
    }

    /// What the stack of `source` becomes on `main`, commit by commit.
    fn rebase_stack(&mut self, source: usize, main: usize) -> usize {
        let to_land = self.to_land(source, main);
        let mut landed: HashMap<usize, usize> = HashMap::new();
        // Parents have lower numbers than their children.
        for old in to_land {
            let node = self.nodes[old].clone();
            // As in jj, a commit keeps a parent that main has.
            let on_main = self.ancestors(&[main]);
            let mut parents = Vec::new();
            for parent in &node.parents {
                let is_there = on_main.contains(parent);
                let is_there = is_there.then_some(parent);
                let parent = *landed.get(parent).or(is_there).unwrap_or(&main);
                if !parents.contains(&parent) {
                    parents.push(parent);
                }
            }
            if !node.parents.iter().any(|node| landed.contains_key(node)) {
                parents = vec![main];
            }
            let files = self.rebased(&node, &parents);
            // But the land says only once that a commit is on main.
            parents.retain(|parent| !on_main.contains(parent));
            if parents.is_empty() {
                parents.push(main);
            }
            let was_empty = node.files == self.parent_files(&node.parents);
            let is_empty = files == self.parent_files(&parents);
            let new = if parents.len() == 1 && is_empty && !was_empty {
                parents[0]
            } else {
                self.add(Node {
                    parents,
                    files,
                    source: Some(old),
                    ..node
                })
            };
            landed.insert(old, new);
        }
        landed.get(&source).copied().unwrap_or(main)
    }

    /// What landing `source` should do. New nodes are added in either case;
    /// `main` moves only when the caller says that the land succeeded.
    fn land(&mut self, source: usize, message: Option<&str>, allow_conflicts: bool) -> Outcome {
        let mut tip = source;
        if let Some(main) = self.main {
            if self.ancestors(&[main]).contains(&source) {
                return Outcome::NoChange;
            }
            if !self.ancestors(&[source]).contains(&main) {
                tip = self.rebase_stack(source, main);
                if tip == main {
                    return Outcome::NoChange;
                }
            }
        }
        let is_there = tip == source || self.nodes[tip].source == Some(source);
        if let Some(message) = message.filter(|_| is_there) {
            let mut node = self.nodes[tip].clone();
            node.description = message.to_string();
            node.source = Some(source);
            tip = self.add(node);
        }
        let conflicts: Vec<_> = PATHS
            .iter()
            .zip(&self.nodes[tip].files)
            .filter(|(_, value)| !is_resolved(value))
            .map(|(path, _)| path.to_string())
            .collect();
        if !conflicts.is_empty() && !allow_conflicts {
            return Outcome::Conflict(conflicts);
        }
        Outcome::Moved(tip)
    }
}

#[derive(Clone, Copy, Debug)]
enum Fault {
    WalWrite,
    IndexWrite,
    IndexConflict,
    TooLarge,
}

#[derive(Clone, Debug)]
enum Step {
    Commit {
        parents: Vec<prop::sample::Index>,
        edits: Vec<(usize, Option<usize>)>,
    },
    /// Give a commit other files or just another description, and perhaps
    /// another parent before that.
    Amend {
        commit: prop::sample::Index,
        onto: Option<prop::sample::Index>,
        edits: Vec<(usize, Option<usize>)>,
    },
    /// Make another change of a commit, with some other files.
    Duplicate {
        commit: prop::sample::Index,
        edits: Vec<(usize, Option<usize>)>,
    },
    /// Leave one file in a commit, and put the rest in a new change on top.
    Split {
        commit: prop::sample::Index,
        path: usize,
    },
    /// Take one file out of a commit, into a new change next to it. Another new
    /// commit merges the two.
    MoveToSibling {
        commit: prop::sample::Index,
        path: usize,
    },
    /// A client amends the tip of main, conflicted or not, and moves main.
    AmendMain {
        edits: Vec<(usize, Option<usize>)>,
    },
    /// Undo one commit of main on top of it, in all files or in one.
    Revert {
        commit: prop::sample::Index,
        only: Option<usize>,
    },
    /// Give every conflicted file of main a value with a commit that lands.
    Settle(Option<usize>),
    /// Give a file the content it has in another commit, or none, by amending
    /// a commit or with a new one that lands.
    Copy {
        commit: Option<prop::sample::Index>,
        path: usize,
        from: prop::sample::Index,
    },
    Land {
        source: prop::sample::Index,
        message: bool,
        allow_conflicts: bool,
        fault: Option<Fault>,
    },
    Upload,
    PublishUploads,
}

fn step() -> impl Strategy<Value = Step> {
    let edit = (
        0..PATHS.len(),
        prop::option::weighted(0.75, 0..CONTENTS.len()),
    );
    let fault = prop_oneof![
        Just(Fault::WalWrite),
        Just(Fault::IndexWrite),
        Just(Fault::IndexConflict),
        Just(Fault::TooLarge),
    ];
    prop_oneof![
        8 => (
            prop::collection::vec(any::<prop::sample::Index>(), 1..=2),
            prop::collection::vec(edit.clone(), 0..3),
        )
            .prop_map(|(parents, edits)| Step::Commit { parents, edits }),
        4 => (
            any::<prop::sample::Index>(),
            prop::option::weighted(0.3, any::<prop::sample::Index>()),
            prop::collection::vec(edit.clone(), 0..3),
        )
            .prop_map(|(commit, onto, edits)| Step::Amend { commit, onto, edits }),
        1 => (any::<prop::sample::Index>(), prop::collection::vec(edit.clone(), 0..3))
            .prop_map(|(commit, edits)| Step::Duplicate { commit, edits }),
        1 => (any::<prop::sample::Index>(), 0..PATHS.len())
            .prop_map(|(commit, path)| Step::Split { commit, path }),
        1 => (any::<prop::sample::Index>(), 0..PATHS.len())
            .prop_map(|(commit, path)| Step::MoveToSibling { commit, path }),
        1 => prop::collection::vec(edit, 0..3).prop_map(|edits| Step::AmendMain { edits }),
        2 => (any::<prop::sample::Index>(), prop::option::of(0..PATHS.len()))
            .prop_map(|(commit, only)| Step::Revert { commit, only }),
        1 => prop::option::of(0..CONTENTS.len()).prop_map(Step::Settle),
        2 => (
            prop::option::weighted(0.7, any::<prop::sample::Index>()),
            0..PATHS.len(),
            any::<prop::sample::Index>(),
        )
            .prop_map(|(commit, path, from)| Step::Copy { commit, path, from }),
        4 => (
            any::<prop::sample::Index>(),
            prop::bool::weighted(0.2),
            prop::bool::weighted(0.3),
            prop::option::weighted(0.5, fault),
        )
            .prop_map(|(source, message, allow_conflicts, fault)| Step::Land {
                source,
                message,
                allow_conflicts,
                fault,
            }),
        1 => Just(Step::Upload),
        1 => Just(Step::PublishUploads),
    ]
}

struct Harness {
    bucket: Bucket,
    repo: TestRepo,
    model: Model,
    /// The commit ID of each node that exists in the repository.
    ids: BTreeMap<usize, String>,
    /// Every source that landed. Landing one again must do nothing, whatever
    /// landed after it.
    landed: BTreeSet<usize>,
    uploads: Vec<(Vec<u8>, Vec<u8>)>,
    unpublished_bytes: usize,
}

impl Harness {
    fn new() -> Self {
        let bucket = Bucket::new();
        let repo = bucket.open();
        let ids = BTreeMap::from([(0, repo.root_commit_id())]);
        Self {
            bucket,
            repo,
            model: Model::new(),
            ids,
            landed: BTreeSet::new(),
            uploads: Vec::new(),
            unpublished_bytes: 0,
        }
    }

    /// Prefer recent commits, so that stacks grow deep.
    fn pick(&self, index: prop::sample::Index) -> usize {
        let nodes: Vec<_> = self.ids.keys().rev().take(6).copied().collect();
        *index.get(&nodes)
    }

    fn run(&mut self, number: usize, step: Step) {
        match step {
            Step::Commit { parents, edits } => {
                let mut nodes = Vec::new();
                for parent in parents {
                    let node = self.pick(parent);
                    // Git has no merge with the root commit.
                    if !nodes.contains(&node) && (nodes.is_empty() || node != 0) {
                        nodes.push(node);
                    }
                }
                if nodes.len() > 1 {
                    nodes.retain(|node| *node != 0);
                }
                self.commit(number, nodes, edits);
            }
            Step::Amend {
                commit,
                onto,
                edits,
            } => {
                let onto = onto.map(|onto| self.pick(onto));
                self.amend(number, self.pick(commit), onto, edits);
            }
            Step::Duplicate { commit, edits } => {
                let old = self.pick(commit);
                if old != 0 {
                    let parents = self.model.nodes[old].parents.clone();
                    let copy = self.commit(number, vec![old], edits);
                    self.made_from(old, parents, copy, false);
                }
            }
            Step::Split { commit, path } => self.split(number, self.pick(commit), path),
            Step::MoveToSibling { commit, path } => {
                self.move_to_sibling(number, self.pick(commit), path);
            }
            Step::AmendMain { edits } => {
                let Some(amended) = self
                    .model
                    .main
                    .and_then(|main| self.amend(number, main, None, edits))
                else {
                    return;
                };
                let id = &self.ids[&amended];
                self.repo.set_bookmark_sync("main", id, &ADMIN).unwrap();
                self.model.main = Some(amended);
                // Nothing on main says any more what the old tip landed from.
                self.landed.clear();
            }
            Step::Revert { commit, only } => self.revert(number, commit, only),
            Step::Settle(content) => {
                let Some(main) = self.model.main else {
                    return;
                };
                let files = &self.model.nodes[main].files;
                let conflicted = (0..PATHS.len()).filter(|path| !is_resolved(&files[*path]));
                let edits: Vec<_> = conflicted.map(|path| (path, content)).collect();
                if !edits.is_empty() {
                    let settle = self.commit(number, vec![main], edits);
                    self.land(settle, None, true, None);
                }
            }
            Step::Copy { commit, path, from } => {
                let nodes: Vec<_> = self.ids.keys().copied().collect();
                let value = &self.model.nodes[*from.get(&nodes)].files[path];
                if !is_resolved(value) {
                    return;
                }
                let edits = vec![(path, *value.keys().next().unwrap())];
                match (commit, self.model.main) {
                    (Some(commit), _) => {
                        self.amend(number, self.pick(commit), None, edits);
                    }
                    (None, Some(main)) => {
                        let copy = self.commit(number, vec![main], edits);
                        self.land(copy, None, true, None);
                    }
                    (None, None) => {}
                }
            }
            Step::Land {
                source,
                message,
                allow_conflicts,
                fault,
            } => {
                let message = message.then(|| format!("landed at {number}"));
                self.land(self.pick(source), message, allow_conflicts, fault);
            }
            Step::Upload => {
                let bytes = noise(number as u64 + 1, 100);
                let (id, _) = self.repo.put_object_sync("file", &bytes).unwrap();
                self.unpublished_bytes += bytes.len();
                self.uploads.push((id, bytes));
            }
            Step::PublishUploads => {
                self.publish_uploads();
                self.unpublished_bytes = 0;
            }
        }
        assert_eq!(self.repo.budget.used(), self.unpublished_bytes);
    }

    fn publish_uploads(&self) {
        let head_repo = self.repo.load_head_repo().unwrap();
        self.repo.publish_as_client(&head_repo, |_| {});
    }

    fn amend(
        &mut self,
        number: usize,
        old: usize,
        onto: Option<usize>,
        edits: Vec<(usize, Option<usize>)>,
    ) -> Option<usize> {
        if old == 0 {
            return None;
        }
        let node = &self.model.nodes[old];
        let rebased = onto
            .filter(|onto| !self.model.ancestors(&[*onto]).contains(&old))
            .map(|onto| (onto, self.model.rebased(node, &[onto])))
            .filter(|(_, files)| files.iter().all(is_resolved));
        // The amended files come from a commit that nobody else sees.
        let (parents, child) = match rebased {
            Some((onto, files)) => {
                let values = files.iter().map(|value| *value.keys().next().unwrap());
                let edits = values.enumerate().chain(edits).collect();
                (vec![onto], self.commit(number, vec![onto], edits))
            }
            None => (node.parents.clone(), self.commit(number, vec![old], edits)),
        };
        Some(self.made_from(old, parents, child, true))
    }

    /// Put the files of `child`, which nobody else sees, on `parents`: as a new
    /// version of `old`, or as another change.
    fn made_from(
        &mut self,
        old: usize,
        parents: Vec<usize>,
        child: usize,
        is_amendment: bool,
    ) -> usize {
        let files_from = self.ids.remove(&child).unwrap();
        let node = self.model.nodes.pop().unwrap();
        let parent_ids: Vec<_> = parents.iter().map(|node| &self.ids[node][..]).collect();
        let (id, origin) = if is_amendment {
            let description = &node.description;
            let id = self
                .repo
                .amend_onto(&parent_ids, &self.ids[&old], &files_from, description);
            (id, self.model.nodes[old].origin)
        } else {
            let id = self
                .repo
                .duplicate_onto(&parent_ids, &self.ids[&old], &files_from);
            (id, node.origin)
        };
        let node = self.model.add(Node {
            parents,
            origin,
            ..node
        });
        self.ids.insert(node, id);
        node
    }

    fn split(&mut self, number: usize, old: usize, path: usize) {
        let node = self.model.nodes[old].clone();
        if old == 0 || !node.files.iter().all(is_resolved) {
            return;
        }
        let edits = node.files.iter().map(|value| *value.keys().next().unwrap());
        let edits: Vec<_> = edits.enumerate().collect();
        let first = self.commit(number, node.parents.clone(), vec![edits[path]]);
        let first = self.made_from(old, node.parents, first, true);
        let second = self.commit(number, vec![first], edits);
        self.made_from(old, vec![first], second, false);
    }

    fn move_to_sibling(&mut self, number: usize, old: usize, path: usize) {
        let node = self.model.nodes[old].clone();
        if old == 0 {
            return;
        }
        let before = self.model.parent_files(&node.parents);
        if before[path] == node.files[path]
            || !is_resolved(&before[path])
            || !is_resolved(&node.files[path])
        {
            return;
        }
        let [before, after] =
            [&before, &node.files].map(|files| *files[path].keys().next().unwrap());
        let rest = self.amend(number, old, None, vec![(path, before)]);
        let moved = self.commit(number, node.parents, vec![(path, after)]);
        self.commit(number, vec![rest.unwrap(), moved], vec![]);
    }

    fn revert(&mut self, number: usize, index: prop::sample::Index, only: Option<usize>) {
        let Some(main) = self.model.main else {
            return;
        };
        let on_main: Vec<_> = self.model.ancestors(&[main]).into_iter().collect();
        let node = &self.model.nodes[*index.get(&on_main)];
        let [parent] = node.parents[..] else {
            return;
        };
        let before = &self.model.nodes[parent].files;
        let edits = (0..PATHS.len())
            .filter(|path| only.is_none_or(|only| only == *path))
            .filter(|path| node.files[*path] != before[*path] && is_resolved(&before[*path]))
            .map(|path| (path, *before[path].keys().next().unwrap()))
            .collect();
        let revert = self.commit(number, vec![main], edits);
        self.land(revert, None, true, None);
    }

    fn commit(
        &mut self,
        number: usize,
        parents: Vec<usize>,
        edits: Vec<(usize, Option<usize>)>,
    ) -> usize {
        let mut files = self.model.parent_files(&parents);
        let mut changes = Vec::new();
        for (path, content) in edits {
            files[path] = Value::from([(content, 1)]);
            changes.push(match content {
                Some(content) => write(PATHS[path], CONTENTS[content]),
                None => remove(PATHS[path]),
            });
        }
        let description = format!("commit {number}");
        let parent_ids: Vec<_> = parents.iter().map(|node| &self.ids[node][..]).collect();
        let id = self.repo.commit(&parent_ids, &description, changes);
        let origin = self.model.nodes.len();
        let node = self.model.add(Node {
            parents,
            files,
            description,
            origin,
            source: None,
        });
        self.ids.insert(node, id);
        node
    }

    fn land(
        &mut self,
        source: usize,
        message: Option<String>,
        allow_conflicts: bool,
        fault: Option<Fault>,
    ) {
        if source == 0 {
            return;
        }
        let plain = self.plain_rebase(source);
        let outcome = self.model.land(source, message.as_deref(), allow_conflicts);
        let request = LandRequest {
            message,
            allow_conflicts: Some(allow_conflicts),
            ..land_request(&self.ids[&source])
        };
        let before = (
            self.repo.bookmark("main"),
            self.repo.get_heads_sync().unwrap().version,
        );
        let unchanged = |harness: &Self| {
            let after = (
                harness.repo.bookmark("main"),
                harness.repo.get_heads_sync().unwrap().version,
            );
            assert_eq!(after, before);
        };
        match outcome {
            Outcome::NoChange => {
                let response = self.repo.land_sync(request, &ADMIN).unwrap();
                assert_eq!(Some(response.landed_commit_id), before.0);
                self.check_equals(plain);
                unchanged(self);
            }
            Outcome::Conflict(paths) => {
                let error = self.repo.land_sync(request, &ADMIN).unwrap_err();
                let conflict = error.downcast_ref::<LandConflict>().expect("a conflict");
                assert_eq!(conflict.conflicted_paths, paths);
                assert!(plain.is_none_or(|plain| plain.has_conflict()));
                unchanged(self);
            }
            Outcome::Moved(tip) => {
                if let Some(fault) = fault {
                    self.fail_land(&request, fault);
                    unchanged(self);
                }
                let response = self.repo.land_sync(request.clone(), &ADMIN).unwrap();
                assert_eq!(response.previous_commit_id, before.0);
                assert_eq!(response.head_version, before.1 + 1);
                self.check_equals(plain);
                self.model.main = Some(tip);
                self.record(tip, response.landed_commit_id.clone());
                check(&self.repo, &self.model, &self.ids, tip);
                // A source that had nothing left leaves no record of itself.
                let node = &self.model.nodes[tip];
                if tip == source || node.source == Some(source) {
                    self.landed.insert(source);
                    let again = self.repo.land_sync(request, &ADMIN).unwrap();
                    assert_eq!(again.landed_commit_id, response.landed_commit_id);
                    assert_eq!(again.head_version, response.head_version);
                }
                for source in &self.landed {
                    let again = self.model.land(*source, None, false);
                    assert!(matches!(again, Outcome::NoChange), "{source} lands again");
                }
            }
        }
    }

    /// The commit that `jj rebase --skip-emptied` makes of the last commit of
    /// `source` that has to land, or nothing if no commit has to be rebased.
    fn plain_rebase(&self, source: usize) -> Option<Commit> {
        let main = self.model.main?;
        if self.model.ancestors(&[source]).contains(&main)
            || self.model.ancestors(&[main]).contains(&source)
        {
            return None;
        }
        let commit = |node: &usize| self.repo.commit_by_hex(&self.ids[node]).unwrap();
        let to_land = self.model.to_land(source, main);
        let stack = self.model.stack(source, main);
        let (source, main_commit) = (commit(&source), commit(&main));
        let mut tx = self.repo.load_head_repo().unwrap().start_transaction();
        pollster::block_on(tx.repo_mut().add_head(&source)).unwrap();
        // jj does not know that what landed is on main. As the parent of a
        // merge with something else it would stay.
        for node in stack {
            if !to_land.contains(&node) {
                let landed = commit(&node).id().clone();
                tx.repo_mut()
                    .set_rewritten_commit(landed, main_commit.id().clone());
            }
        }
        // Children first.
        let targets = to_land.iter().rev().map(|node| commit(node).id().clone());
        let location = MoveCommitsLocation {
            new_parent_ids: vec![main_commit.id().clone()],
            new_child_ids: vec![],
            target: MoveCommitsTarget::Commits(targets.collect()),
        };
        let options = RebaseOptions {
            empty: EmptyBehavior::AbandonNewlyEmpty,
            ..Default::default()
        };
        let stats = pollster::block_on(move_commits(tx.repo_mut(), &location, &options)).unwrap();
        Some(match stats.rebased_commits.get(source.id()) {
            Some(RebasedCommit::Rewritten(commit)) => commit.clone(),
            Some(RebasedCommit::Abandoned { parent_id }) => {
                self.repo.commit_by_hex(&parent_id.hex()).unwrap()
            }
            None => main_commit,
        })
    }

    /// Main has exactly the files of `plain`, with the same sides and bases in
    /// each conflict.
    fn check_equals(&self, plain: Option<Commit>) {
        if let Some(plain) = plain {
            let main = self.repo.resolve_rev_to_commit("main").unwrap();
            assert_eq!(main.tree_ids(), plain.tree_ids());
        }
    }

    fn fail_land(&self, request: &LandRequest, fault: Fault) {
        let faults = &self.repo.faults;
        let limit = self.repo.pending_blobs.lock().unwrap().encoded_limit();
        match fault {
            Fault::WalWrite => faults.fail_wal_writes(1),
            Fault::IndexWrite => faults.fail_index_writes(1),
            Fault::IndexConflict => faults.set_index_cas_conflicts(1),
            Fault::TooLarge => self.repo.limit_staging(50),
        }
        let result = self.repo.land_sync(request.clone(), &ADMIN);
        self.repo.limit_staging(limit);
        // A bookmark can move to a commit the bucket already has.
        if !(matches!(fault, Fault::TooLarge) && result.is_ok()) {
            result.unwrap_err();
        }
        assert_eq!(self.repo.budget.used(), self.unpublished_bytes);
    }

    /// Learn the IDs of the commits a land made, from the tip down.
    fn record(&mut self, node: usize, id: String) {
        if let Some(known) = self.ids.get(&node) {
            assert_eq!(known, &id);
            return;
        }
        let commit = self.repo.commit_by_hex(&id).unwrap();
        let parents = self.model.nodes[node].parents.clone();
        assert_eq!(
            commit.parent_ids().len(),
            parents.len(),
            "parents of {node}"
        );
        for (parent, id) in parents.into_iter().zip(commit.parent_ids()) {
            self.record(parent, id.hex());
        }
        self.ids.insert(node, id);
    }
}

/// Compare every commit below `tip` with the model: metadata, parents, and
/// exact bytes.
fn check(repo: &TestRepo, model: &Model, ids: &BTreeMap<usize, String>, tip: usize) {
    for node in model.ancestors(&[tip]) {
        if node == 0 {
            continue;
        }
        let expected = &model.nodes[node];
        let commit = repo.commit_by_hex(&ids[&node]).unwrap();
        assert_eq!(commit.description(), expected.description);
        let parents: Vec<_> = commit.parent_ids().iter().map(|id| id.hex()).collect();
        let expected_parents: Vec<_> = expected.parents.iter().map(|p| ids[p].clone()).collect();
        assert_eq!(parents, expected_parents);
        let origin = repo.commit_by_hex(&ids[&expected.origin]).unwrap();
        assert_eq!(commit.change_id(), origin.change_id());
        assert_eq!(commit.author(), origin.author());
        check_files(repo, &ids[&node], &expected.files);
    }
}

fn check_files(repo: &TestRepo, rev: &str, files: &Files) {
    let tree = repo.commit_by_hex(rev).unwrap().tree();
    for (path, value) in PATHS.iter().zip(files) {
        let path_in_tree = RepoPath::from_internal_string(path).unwrap();
        let in_tree = pollster::block_on(tree.path_value(path_in_tree)).unwrap();
        assert_eq!(in_tree.is_resolved(), is_resolved(value), "{path} of {rev}");
        if !is_resolved(value) {
            continue;
        }
        let content = value.keys().next().unwrap();
        let actual = repo.read_file_sync(rev, path).ok().map(|file| file.3);
        let expected = content.map(|content| CONTENTS[content].to_vec());
        assert_eq!(actual, expected, "{path} of {rev}");
    }
}

/// Each case opens repositories on disk, so the default is a small number.
/// `PROPTEST_CASES` asks for a deeper search.
pub(super) fn config() -> ProptestConfig {
    let mut config = ProptestConfig::default();
    if std::env::var_os("PROPTEST_CASES").is_none() {
        config.cases = 64;
    }
    config.failure_persistence = None;
    config
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn a_land_equals_the_model_and_a_failed_land_does_nothing(
        steps in prop::collection::vec(step(), 1..24),
    ) {
        let mut harness = Harness::new();
        for (number, step) in steps.into_iter().enumerate() {
            harness.run(number, step);
        }
        harness.publish_uploads();

        let Harness { bucket, repo, model, ids, landed, uploads, .. } = harness;
        drop(repo);
        let cold = bucket.open();
        prop_assert_eq!(cold.bookmark("main"), model.main.map(|main| ids[&main].clone()));
        if let Some(main) = model.main {
            check(&cold, &model, &ids, main);
            for source in landed {
                prop_assert_eq!(&cold.land(&ids[&source]).landed_commit_id, &ids[&main]);
            }
        }
        for (id, bytes) in uploads {
            prop_assert_eq!(cold.get_object_sync("file", &id).unwrap(), bytes);
        }
    }
}
