//! Landing: put every commit of `target..source` on the target bookmark.
//!
//! `plan_landing` decides what the target becomes and writes the rebased
//! commits to the local object store, where nothing refers to them. Only
//! `land_sync` publishes.

use anyhow::{anyhow, Result};
use futures::TryStreamExt as _;
use jj_lib::backend::{ChangeId, CommitId};
use jj_lib::commit::Commit;
use jj_lib::commit_builder::DetachedCommitBuilder;
use jj_lib::index::IndexError;
use jj_lib::merged_tree::MergedTree;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::RefName;
use jj_lib::repo::{MutableRepo, ReadonlyRepo, Repo as _};
use jj_lib::revset::{ResolvedRevsetExpression, RevsetExpression};
use jj_lib::rewrite::{merge_commit_trees, CommitRewriter};
use jj_lib::settings::SignBehavior;
use jj_tandem_protocol::forge::{ForgeEvent, LandRequest, LandResponse};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::group::{Draft, Turn};
use super::trees::{conflicted_paths, same_files};
use super::{Caller, LandConflict, Repository};

/// What the target bookmark should name after a land.
enum Landing {
    /// The target already contains the changes of the source.
    AlreadyThere(Commit),
    Move(Commit),
}

/// Decide what landing `source` makes of `target`.
///
/// - No target, or a target the source is built on: the source lands as it is.
/// - A target that has the source: there is nothing to land.
/// - Otherwise the commits of `target..source` are rebased: see `rebase_stack`.
fn plan_landing(
    repo: &Arc<ReadonlyRepo>,
    source: &Commit,
    target: Option<&Commit>,
    message: Option<&str>,
) -> Result<Landing> {
    // A scratch transaction, never written. It indexes the source commits,
    // which may exist only in a workspace shard, so the published index need not
    // have them.
    let mut scratch = repo.start_transaction();
    let scratch = scratch.repo_mut();
    pollster::block_on(scratch.add_head(source)).map_err(|e| anyhow!("index land source: {e}"))?;

    if let Some(target) = target {
        if is_ancestor(scratch, source.id(), target)? {
            return Ok(Landing::AlreadyThere(target.clone()));
        }
        if !is_ancestor(scratch, target.id(), source)? {
            let tip = rebase_stack(scratch, source, target, message)?;
            return Ok(if tip.id() == target.id() {
                Landing::AlreadyThere(tip)
            } else {
                Landing::Move(tip)
            });
        }
    }
    match message {
        Some(message) if message != source.description() => {
            if source.id() == repo.store().root_commit_id() {
                return Err(Repository::invalid_request(
                    "the root commit cannot take a landed description",
                ));
            }
            let mut builder = pollster::block_on(scratch.rewrite_commit(source)).detach();
            builder.set_description(message);
            write_landed(source, builder).map(Landing::Move)
        }
        _ => Ok(Landing::Move(source.clone())),
    }
}

/// A commit that the index does not know is no ancestor of one that it knows.
fn is_ancestor(repo: &MutableRepo, ancestor: &CommitId, descendant: &Commit) -> Result<bool> {
    pollster::block_on(async {
        let index = repo.index();
        Ok(index.has_id(ancestor).await? && index.is_ancestor(ancestor, descendant.id()).await?)
    })
    .map_err(|e: IndexError| anyhow!("compare land source and target: {e}"))
}

/// Put what `target` lacks of `source` on it, as `jj rebase` does. The result is
/// `target` when no commit had anything left to add. `message` is for the
/// source only, and is not used when the source itself has nothing left.
///
/// Only a record makes a land differ from `jj rebase`: a commit that landed is
/// left out, together with everything below it. Nothing is inferred from what a
/// commit contains or from the version it was made from.
fn rebase_stack(
    repo: &mut MutableRepo,
    source: &Commit,
    target: &Commit,
    message: Option<&str>,
) -> Result<Commit> {
    let stack = range_parents_first(repo, &commits([target.id()]), source)?;
    let landed_before = find_landed(repo, &stack, target)?;
    let there = commits(landed_before.iter().chain([target.id()]));

    // Where the children of each commit in the stack now belong.
    let mut landed: HashMap<CommitId, Commit> = HashMap::new();
    let mut tip = target.clone();
    for (id, _) in range_parents_first(repo, &there, source)? {
        let old = read_commit(repo, &id)?;
        let parents = landed_parents(repo, &old, &landed, target)?;
        let mut rebased = rebase(repo, &old, &parents)?;
        let parents = without_target(repo, &parents, target)?;
        rebased.set_parents(parents.clone());
        tip = if is_landed_already(repo, &rebased, &old)? {
            // Only a commit with one parent is ever dropped.
            read_commit(repo, &parents[0])?
        } else {
            if let Some(message) = message.filter(|_| id == *source.id()) {
                rebased.set_description(message);
            }
            let new = write_landed(&old, rebased)?;
            pollster::block_on(repo.add_head(&new))
                .map_err(|e| anyhow!("index rebased commit: {e}"))?;
            new
        };
        landed.insert(id, tip.clone());
    }
    // The source comes last, so its result is the one that stays.
    Ok(tip)
}

/// The commits of `stack` that a commit on `target` landed from.
fn find_landed(
    repo: &MutableRepo,
    stack: &[(CommitId, ChangeId)],
    target: &Commit,
) -> Result<Vec<CommitId>> {
    let stack: HashMap<_, _> = stack
        .iter()
        .map(|(id, change_id)| (id, change_id))
        .collect();
    let changes: HashSet<_> = stack.values().collect();
    // The source may be a merge with a target where a part of it landed. So the
    // land of a commit can be below the source, but not below that commit.
    let below = commits(stack.keys().copied()).fork_point();
    let mut landed = Vec::new();
    for (id, change_id) in range_parents_first(repo, &below, target)? {
        if changes.contains(&&change_id) {
            let commit = read_commit(repo, &id)?;
            landed.extend(landed_from(&commit));
        }
    }
    landed.retain(|source| stack.contains_key(source));
    Ok(landed)
}

/// Whether `rebased` would be an empty duplicate, because the target has the
/// change of `old` already. A commit that was empty before stays: somebody made
/// it so. So does a merge, which joins its parents.
fn is_landed_already(
    repo: &MutableRepo,
    rebased: &DetachedCommitBuilder,
    old: &Commit,
) -> Result<bool> {
    let parents = rebased.parents();
    Ok(parents.len() == 1
        && same_files(&rebased.tree(), &merged_tree(repo, parents)?)?
        && !same_files(&old.tree(), &merged_tree(repo, old.parent_ids())?)?)
}

/// The files of `parents` together.
fn merged_tree(repo: &MutableRepo, parents: &[CommitId]) -> Result<MergedTree> {
    let commits = parents.iter().map(|id| read_commit(repo, id));
    let commits = commits.collect::<Result<Vec<_>>>()?;
    pollster::block_on(merge_commit_trees(repo, &commits))
        .map_err(|e| anyhow!("merge the files of parents: {e}"))
}

fn commits<'a>(ids: impl IntoIterator<Item = &'a CommitId>) -> Arc<ResolvedRevsetExpression> {
    RevsetExpression::commits(ids.into_iter().cloned().collect())
}

/// Everything in `from..to`, parents first. It reads only the index.
fn range_parents_first(
    repo: &MutableRepo,
    from: &Arc<ResolvedRevsetExpression>,
    to: &Commit,
) -> Result<Vec<(CommitId, ChangeId)>> {
    let revset = from
        .range(&RevsetExpression::commit(to.id().clone()))
        .evaluate(repo)
        .map_err(|e| anyhow!("find the commits between target and source: {e}"))?;
    let mut commits: Vec<_> = pollster::block_on(revset.commit_change_ids().try_collect())
        .map_err(|e| anyhow!("find the commits between target and source: {e}"))?;
    commits.reverse();
    Ok(commits)
}

fn rebase(
    repo: &mut MutableRepo,
    commit: &Commit,
    parents: &[CommitId],
) -> Result<DetachedCommitBuilder> {
    let rewriter = CommitRewriter::new(repo, commit.clone(), parents.to_vec());
    let builder = pollster::block_on(rewriter.rebase())
        .map_err(|e| anyhow!("rebase {}: {e}", commit.id().hex()))?;
    Ok(builder.detach())
}

fn read_commit(repo: &MutableRepo, id: &CommitId) -> Result<Commit> {
    repo.store()
        .get_commit(id)
        .map_err(|e| anyhow!("read commit {}: {e}", id.hex()))
}

/// The parents of `old` after the land, as `jj rebase` gives them.
fn landed_parents(
    repo: &MutableRepo,
    old: &Commit,
    landed: &HashMap<CommitId, Commit>,
    target: &Commit,
) -> Result<Vec<CommitId>> {
    if !old.parent_ids().iter().any(|id| landed.contains_key(id)) {
        return Ok(vec![target.id().clone()]);
    }
    let mut parents: Vec<CommitId> = Vec::new();
    for parent in old.parent_ids() {
        let id = match landed.get(parent) {
            Some(commit) => commit.id(),
            None if is_ancestor(repo, parent, target)? => parent,
            // It landed before, as a part of the target.
            None => target.id(),
        };
        if !parents.contains(id) {
            parents.push(id.clone());
        }
    }
    Ok(parents)
}

/// `parents` without the target and its ancestors. Every landed commit descends
/// from the target, so to name one of these next to it says nothing.
fn without_target(
    repo: &MutableRepo,
    parents: &[CommitId],
    target: &Commit,
) -> Result<Vec<CommitId>> {
    let mut landed = Vec::new();
    for id in parents {
        if !is_ancestor(repo, id, target)? {
            landed.push(id.clone());
        }
    }
    if landed.is_empty() {
        landed.push(target.id().clone());
    }
    Ok(landed)
}

/// The predecessors that record a land of `source`. It is there twice. Clients
/// name predecessors too, but each only once, and a commit that they amended or
/// split did not land with the new one.
pub(super) fn record_of(source: &CommitId) -> Vec<CommitId> {
    vec![source.clone(), source.clone()]
}

/// The commit that `commit` is the land of. It may exist only in a workspace,
/// so nothing may need the object behind this ID.
pub(super) fn landed_from(commit: &Commit) -> Option<CommitId> {
    match &commit.store_commit().predecessors[..] {
        [source, again] if source == again => Some(source.clone()),
        _ => None,
    }
}

/// Write `builder` as the commit that `source` lands as.
fn write_landed(source: &Commit, mut builder: DetachedCommitBuilder) -> Result<Commit> {
    builder.set_predecessors(record_of(source.id()));
    // jj refreshes the author of some rewritten commits. A land is not an
    // edit, so the author stays exactly as it was.
    builder.set_author(source.author().clone());
    builder.set_sign_behavior(SignBehavior::Drop);
    pollster::block_on(builder.write_hidden()).map_err(|e| anyhow!("write landed commit: {e}"))
}

impl Repository {
    /// Whether everybody can see `commit`: itself, or as what it landed as, on
    /// any bookmark. A client that published something on top of it is enough.
    /// Only commits of the same change are looked at.
    pub(super) fn is_published(&self, commit: &Commit) -> Result<bool> {
        let repo = self.load_head_repo()?;
        let versions = pollster::block_on(repo.resolve_change_id(commit.change_id()))
            .map_err(|e| anyhow!("find the lands of {}: {e}", commit.id().hex()))?;
        for (_, id) in versions
            .iter()
            .flat_map(|found| found.visible_with_offsets())
        {
            let version = self
                .store
                .get_commit(id)
                .map_err(|e| anyhow!("read commit {}: {e}", id.hex()))?;
            if id == commit.id() || landed_from(&version).as_ref() == Some(commit.id()) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Land `req.source` with all its commits that the target does not have.
    ///
    /// `message` and the conflict check apply to the tip only: a conflict that
    /// a later commit of the stack resolves is part of its history, and lands.
    pub fn land_sync(&self, req: LandRequest, caller: impl Into<Caller>) -> Result<LandResponse> {
        let Caller { authority, peer } = caller.into();
        let target_bookmark = req
            .target_bookmark
            .as_deref()
            .filter(|name| !name.is_empty())
            .unwrap_or("main")
            .to_string();
        Self::validate_bookmark_name(&target_bookmark)?;
        Self::ensure_bookmark_authority(&authority, &target_bookmark)?;
        // A save that amends the commit while it lands would make a version that
        // conflicts with it. The lock is taken before the lane, and no plan in
        // the lane takes one.
        let workspace = Self::workspace_named_by(&req.source)
            .map(|name| self.workspace_lock_arc(name))
            .transpose()?;
        let _workspace = workspace
            .as_ref()
            .map(|lock| lock.lock().map_err(|e| anyhow!("workspace lock: {e}")))
            .transpose()?;
        let ((mut response, moved), committed) =
            self.publish(peer, Turn::Intent, move |repository, draft| {
                repository.plan_land(&req, &target_bookmark, draft)
            })?;
        response.head_version = committed.version;
        if moved {
            let _ = self.forge_events.send(ForgeEvent::RepoLanded {
                target_bookmark: response.target_bookmark.clone(),
                landed_commit_id: response.landed_commit_id.clone(),
                change_id: response.change_id.clone(),
                head_version: response.head_version,
            });
        }
        Ok(response)
    }

    /// The land on top of the draft, and whether it moves the target. The
    /// response has no version yet.
    fn plan_land(
        &self,
        req: &LandRequest,
        target_bookmark: &str,
        draft: &mut Draft,
    ) -> Result<(LandResponse, bool)> {
        let head_repo = self.load_draft(draft)?;
        let source = self.resolve_rev_in(&head_repo, &req.source)?;
        let target = self.bookmark_commit(&head_repo, target_bookmark)?;

        let landing = plan_landing(&head_repo, &source, target.as_ref(), req.message.as_deref())?;
        let (Landing::AlreadyThere(tip) | Landing::Move(tip)) = &landing;
        let conflicted_paths = conflicted_paths(&tip.tree())?;
        let response = LandResponse {
            landed_commit_id: tip.id().hex(),
            change_id: tip.change_id().hex(),
            target_bookmark: target_bookmark.to_string(),
            previous_commit_id: target.map(|commit| commit.id().hex()),
            head_version: 0,
            has_conflict: !conflicted_paths.is_empty(),
            conflicted_paths,
        };
        let Landing::Move(tip) = landing else {
            return Ok((response, false));
        };
        if response.has_conflict && !req.allow_conflicts.unwrap_or(false) {
            return Err(anyhow::Error::new(LandConflict {
                message: format!(
                    "landing {} onto {target_bookmark} produced {} conflict(s)",
                    req.source,
                    response.conflicted_paths.len()
                ),
                conflicted_paths: response.conflicted_paths,
            }));
        }

        let mut tx = head_repo.start_transaction();
        pollster::block_on(tx.repo_mut().add_head(&tip))
            .map_err(|e| anyhow!("index landed commit: {e}"))?;
        tx.repo_mut().set_local_bookmark_target(
            RefName::new(target_bookmark),
            RefTarget::normal(tip.id().clone()),
        );
        self.plan_transaction(tx, &format!("land onto {target_bookmark}"), draft)?;
        Ok((response, true))
    }
}
