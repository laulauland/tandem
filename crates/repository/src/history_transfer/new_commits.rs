//! Which commits an operation brings.
//!
//! jj indexes every commit that an operation or its view names. An operation
//! does not list all that is new in it: a land on the server moves a bookmark to
//! a commit that no operation says it wrote. What the views of the parents do
//! not name is new too, as far as the caller can know.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use jj_lib::object_id::ObjectId as _;
use jj_tandem_jj::ids;
use jj_tandem_jj::protos::simple_op_store;
use jj_tandem_protocol::history_stream::{CommitKey, MAX_RECORD_COMMITS};
use prost::Message as _;

use super::{readable, HistoryLimits};
use crate::Repository;

type Names = Arc<HashSet<CommitKey>>;

pub(super) struct NewCommits<'a> {
    repository: &'a Repository,
    /// What each view names. Empty for a parent that cannot be read.
    views: HashMap<Vec<u8>, Names>,
    /// What is left for one response: the bytes of the views in `views` and of
    /// the parents, and the reads of parents.
    limits: HistoryLimits,
}

impl<'a> NewCommits<'a> {
    pub(super) fn new(repository: &'a Repository, limits: HistoryLimits) -> Self {
        Self {
            repository,
            views: HashMap::new(),
            limits,
        }
    }

    /// The commits that `operation` wrote, then others that are new in `view`,
    /// its view. No more than `most`, and none if that is not enough for the
    /// written ones.
    pub(super) fn of(
        &mut self,
        operation: &simple_op_store::Operation,
        view: Option<&[u8]>,
        most: usize,
    ) -> Vec<CommitKey> {
        let most = most.min(MAX_RECORD_COMMITS);
        if operation.commit_predecessors.len() > most {
            return Vec::new();
        }
        let Some(mut commits) = written_commits(operation) else {
            return Vec::new();
        };
        let new = view.and_then(|view| self.only_viewed(operation, view, &commits));
        let room = most - commits.len();
        commits.extend(new.into_iter().flatten().take(room));
        commits
    }

    /// `None` if the limits do not allow to find out.
    fn only_viewed(
        &mut self,
        operation: &simple_op_store::Operation,
        view: &[u8],
        written: &[CommitKey],
    ) -> Option<Vec<CommitKey>> {
        let viewed = self.names(&operation.view_id, || Some(view.to_vec()))?;
        let parents = operation.parents.iter();
        new_in(written, &viewed, parents.map(|id| self.names_of_parent(id)))
    }

    fn names_of_parent(&mut self, id: &[u8]) -> Option<Names> {
        // The root operation is not stored anywhere.
        if id.iter().all(|byte| *byte == 0) {
            return Some(Names::default());
        }
        self.limits.operation_reads = self.limits.operation_reads.checked_sub(1)?;
        let repository = self.repository;
        let data = readable("operation", id, || repository.get_operation_sync(id));
        let data = data.unwrap_or_default();
        self.spend(data.len())?;
        let Ok(operation) = simple_op_store::Operation::decode(&data[..]) else {
            return Some(Names::default());
        };
        let id = &operation.view_id;
        self.names(id, || readable("view", id, || repository.get_view_sync(id)))
    }

    fn names(&mut self, view_id: &[u8], read: impl FnOnce() -> Option<Vec<u8>>) -> Option<Names> {
        if let Some(names) = self.views.get(view_id) {
            return Some(names.clone());
        }
        let data = read().unwrap_or_default();
        self.spend(data.len())?;
        let names: Names = match ids::view_with_id(&data) {
            Ok((_, view)) => Arc::new(
                jj_lib::view::View::new(view, false)
                    .all_referenced_commit_ids()
                    .filter_map(|id| id.as_bytes().try_into().ok())
                    .collect(),
            ),
            Err(_) => Names::default(),
        };
        self.views.insert(view_id.to_vec(), Arc::clone(&names));
        Some(names)
    }

    fn spend(&mut self, bytes: usize) -> Option<()> {
        let left = self.limits.bytes.checked_sub(bytes);
        self.limits.bytes = left.unwrap_or(0);
        left.map(|_| ())
    }
}

fn written_commits(operation: &simple_op_store::Operation) -> Option<Vec<CommitKey>> {
    let written = &operation.commit_predecessors;
    let id = |commit: &simple_op_store::CommitPredecessors| commit.commit_id[..].try_into().ok();
    written.iter().map(id).collect()
}

/// What `viewed` has besides `written` and besides `parents`, in order. Takes no
/// more parents than it needs: an operation can have very many.
fn new_in(
    written: &[CommitKey],
    viewed: &HashSet<CommitKey>,
    mut parents: impl Iterator<Item = Option<Names>>,
) -> Option<Vec<CommitKey>> {
    let written: HashSet<&CommitKey> = written.iter().collect();
    let mut new: Vec<CommitKey> = viewed
        .iter()
        .filter(|id| !written.contains(id))
        .copied()
        .collect();
    while !new.is_empty() {
        let Some(parent) = parents.next() else { break };
        let parent = parent?;
        new.retain(|id| !parent.contains(id));
    }
    new.sort_unstable();
    Some(new)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    fn keys(bytes: &[u8]) -> Vec<CommitKey> {
        bytes.iter().map(|byte| [*byte; 20]).collect()
    }

    fn names(bytes: &[u8]) -> Names {
        Arc::new(keys(bytes).into_iter().collect())
    }

    /// What is new, and how many parents were looked at.
    fn new(written: &[u8], viewed: &[u8], parents: &[&[u8]]) -> (Vec<CommitKey>, usize) {
        let taken = Cell::new(0);
        let parents = parents.iter().map(|parent| {
            taken.set(taken.get() + 1);
            Some(names(parent))
        });
        let new = new_in(&keys(written), &names(viewed), parents).unwrap();
        (new, taken.get())
    }

    #[test]
    fn what_no_parent_names_is_new() {
        // A land: nobody wrote 5, and the view names it instead of 1.
        assert_eq!(new(&[], &[5, 2], &[&[1, 2]]), (keys(&[5]), 1));
        assert_eq!(new(&[9, 3], &[5, 4, 3, 2], &[&[2]]), (keys(&[4, 5]), 1));
        // A merge brings nothing that one of its parents has.
        assert_eq!(new(&[], &[1, 2], &[&[1], &[2]]), (keys(&[]), 2));
        assert_eq!(new(&[], &[1, 2, 3], &[&[1], &[2]]), (keys(&[3]), 2));
        assert_eq!(new(&[], &[1], &[]), (keys(&[1]), 0));
    }

    #[test]
    fn no_more_parents_are_read_than_needed() {
        // The first parent has the same view, as after a merge on the server.
        let many = [&[1, 2][..]; 100];
        assert_eq!(new(&[], &[1, 2], &many), (keys(&[]), 1));
        assert_eq!(new(&[1, 2], &[1, 2], &many), (keys(&[]), 0));
    }

    fn repository() -> (tempfile::TempDir, Repository) {
        let root = tempfile::tempdir().unwrap();
        let settings = jj_lib::settings::UserSettings::from_config_and_home_dir(
            jj_lib::config::StackedConfig::with_defaults(),
            None,
        )
        .unwrap();
        let repository = Repository::new(&settings, root.path().join("repo"), None).unwrap();
        (root, repository)
    }

    fn view(heads: impl IntoIterator<Item = CommitKey>) -> Vec<u8> {
        simple_op_store::View {
            head_ids: heads.into_iter().map(|id| id.to_vec()).collect(),
            ..Default::default()
        }
        .encode_to_vec()
    }

    fn operation(parents: Vec<Vec<u8>>, written: Vec<Vec<u8>>) -> simple_op_store::Operation {
        let written = written.into_iter();
        simple_op_store::Operation {
            view_id: vec![1; 64],
            parents,
            commit_predecessors: written
                .map(|commit_id| simple_op_store::CommitPredecessors {
                    commit_id,
                    predecessor_ids: Vec::new(),
                })
                .collect(),
            ..Default::default()
        }
    }

    const NO_LIMITS: HistoryLimits = HistoryLimits {
        bytes: usize::MAX,
        operation_reads: usize::MAX,
    };

    #[test]
    fn written_commits_come_first_and_all_or_none() {
        let (_root, repository) = repository();
        let named = |written: Vec<Vec<u8>>, viewed: &[u8], most| {
            let operation = operation(vec![vec![0; 64]], written);
            let view = view(keys(viewed));
            NewCommits::new(&repository, NO_LIMITS).of(&operation, Some(&view), most)
        };
        let two = || vec![vec![9; 20], vec![3; 20]];
        assert_eq!(named(two(), &[5, 4, 3], 9), keys(&[9, 3, 4, 5]));
        assert_eq!(named(two(), &[5, 4, 3], 3), keys(&[9, 3, 4]));
        assert_eq!(named(two(), &[5, 4, 3], 2), keys(&[9, 3]));
        assert_eq!(named(two(), &[5, 4, 3], 1), keys(&[]));
        assert_eq!(named(vec![vec![1; 20], vec![2; 19]], &[5], 9), keys(&[]));

        let many = |count| named(vec![vec![1; 20]; count], &[5], usize::MAX).len();
        assert_eq!(many(MAX_RECORD_COMMITS - 1), 16_384);
        assert_eq!(many(MAX_RECORD_COMMITS), 16_384);
        assert_eq!(many(MAX_RECORD_COMMITS + 1), 0);
    }

    #[test]
    fn the_limits_hold_for_all_that_is_read_and_kept() {
        let (_root, repository) = repository();
        let own = view(keys(&[255]));
        let mut sizes = own.len();
        let parents: Vec<Vec<u8>> = (0..4)
            .map(|parent| {
                let view = view(
                    (0..100)
                        .map(|nth| [[parent; 10], [nth; 10]].concat())
                        .map(|id| CommitKey::try_from(id).unwrap()),
                );
                let operation = simple_op_store::Operation {
                    view_id: repository.put_view_sync(&view).unwrap(),
                    parents: vec![vec![0; 64]],
                    ..Default::default()
                }
                .encode_to_vec();
                sizes += view.len() + operation.len();
                repository.put_operation_sync(&operation).unwrap()
            })
            .collect();
        let merge = operation(parents, vec![vec![7; 20]]);
        let named = |bytes, operation_reads| {
            let limits = HistoryLimits {
                bytes,
                operation_reads,
            };
            let mut new_commits = NewCommits::new(&repository, limits);
            let commits = new_commits.of(&merge, Some(&own), usize::MAX);
            let kept: usize = new_commits.views.values().map(|names| names.len()).sum();
            assert!(kept * size_of::<CommitKey>() <= bytes);
            commits
        };
        assert_eq!(named(sizes, 4), keys(&[7, 255]));
        assert_eq!(named(sizes - 1, 4), keys(&[7]));
        assert_eq!(named(sizes, 3), keys(&[7]));
        assert_eq!(named(0, 4), keys(&[7]));
    }

    #[test]
    fn each_term_of_a_conflict_is_new_after_a_parent_that_is_missing() {
        use simple_op_store::{ref_conflict::Term, ref_target::Value, RefConflict, RefTarget, Tag};
        let (_root, repository) = repository();
        let term = |byte| Term {
            value: Some(vec![byte; 20]),
        };
        let conflict = RefConflict {
            adds: vec![term(1), term(3)],
            removes: vec![term(2)],
        };
        let view = simple_op_store::View {
            local_tags: vec![Tag {
                name: "v1".into(),
                target: Some(RefTarget {
                    value: Some(Value::Conflict(conflict)),
                }),
            }],
            ..Default::default()
        }
        .encode_to_vec();
        let operation = operation(vec![vec![8; 64]], Vec::new());
        let mut new_commits = NewCommits::new(&repository, NO_LIMITS);
        assert_eq!(
            new_commits.of(&operation, Some(&view), usize::MAX),
            keys(&[1, 2, 3])
        );
    }
}
