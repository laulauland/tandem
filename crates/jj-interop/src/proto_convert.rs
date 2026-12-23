//! Protobuf encoding/decoding for jj objects.
//!
//! These are reimplementations of jj-lib's private encoding functions,
//! using the vendored proto types from `crate::protos`.

use std::collections::BTreeMap;

use jj_lib::backend::*;
use jj_lib::merge::Merge;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::*;
use jj_lib::ref_name::{GitRefNameBuf, RefNameBuf, RemoteNameBuf, WorkspaceName, WorkspaceNameBuf};
use jj_lib::repo_path::RepoPathComponentBuf;
use prost::Message as _;

// ─── Backend: Tree ────────────────────────────────────────────────────────────

pub fn tree_to_proto(tree: &Tree) -> crate::protos::simple_store::Tree {
    let mut proto = crate::protos::simple_store::Tree::default();
    for entry in tree.entries() {
        proto
            .entries
            .push(crate::protos::simple_store::tree::Entry {
                name: entry.name().as_internal_str().to_owned(),
                value: Some(tree_value_to_proto(entry.value())),
            });
    }
    proto
}

/// Check untrusted Git-backed tree uploads before constructing jj's sorted tree.
pub fn validate_git_tree(tree: &crate::protos::simple_store::Tree) -> anyhow::Result<()> {
    use crate::protos::simple_store::tree_value::Value;
    let mut previous = None;
    for entry in &tree.entries {
        let name = jj_lib::repo_path::RepoPathComponent::new(&entry.name)?;
        anyhow::ensure!(previous.is_none_or(|prev| prev < name), "unsorted tree");
        previous = Some(name);
        match entry.value.as_ref().and_then(|value| value.value.as_ref()) {
            Some(Value::TreeId(id) | Value::SymlinkId(id)) if id.len() == 20 => {}
            Some(Value::File(file)) if file.id.len() == 20 => {}
            _ => anyhow::bail!("unsupported Git tree entry"),
        }
    }
    Ok(())
}

pub fn tree_from_proto(proto: crate::protos::simple_store::Tree) -> Tree {
    let entries = proto
        .entries
        .into_iter()
        .map(|proto_entry| {
            let value = tree_value_from_proto(proto_entry.value.unwrap());
            (RepoPathComponentBuf::new(proto_entry.name).unwrap(), value)
        })
        .collect();
    Tree::from_sorted_entries(entries)
}

fn tree_value_to_proto(value: &TreeValue) -> crate::protos::simple_store::TreeValue {
    let mut proto = crate::protos::simple_store::TreeValue::default();
    match value {
        TreeValue::File {
            id,
            executable,
            copy_id,
        } => {
            proto.value = Some(crate::protos::simple_store::tree_value::Value::File(
                crate::protos::simple_store::tree_value::File {
                    id: id.to_bytes(),
                    executable: *executable,
                    copy_id: copy_id.to_bytes(),
                },
            ));
        }
        TreeValue::Symlink(id) => {
            proto.value = Some(crate::protos::simple_store::tree_value::Value::SymlinkId(
                id.to_bytes(),
            ));
        }
        TreeValue::Tree(id) => {
            proto.value = Some(crate::protos::simple_store::tree_value::Value::TreeId(
                id.to_bytes(),
            ));
        }
        TreeValue::GitSubmodule(_) => {
            panic!("cannot store git submodules in tandem backend");
        }
    }
    proto
}

fn tree_value_from_proto(proto: crate::protos::simple_store::TreeValue) -> TreeValue {
    match proto.value.unwrap() {
        crate::protos::simple_store::tree_value::Value::TreeId(id) => {
            TreeValue::Tree(TreeId::new(id))
        }
        crate::protos::simple_store::tree_value::Value::File(
            crate::protos::simple_store::tree_value::File {
                id,
                executable,
                copy_id,
            },
        ) => TreeValue::File {
            id: FileId::new(id),
            executable,
            copy_id: CopyId::new(copy_id),
        },
        crate::protos::simple_store::tree_value::Value::SymlinkId(id) => {
            TreeValue::Symlink(SymlinkId::new(id))
        }
    }
}

// ─── Backend: Commit ──────────────────────────────────────────────────────────

pub fn commit_to_proto(commit: &Commit) -> crate::protos::simple_store::Commit {
    let mut proto = crate::protos::simple_store::Commit::default();
    for parent in &commit.parents {
        proto.parents.push(parent.to_bytes());
    }
    for predecessor in &commit.predecessors {
        proto.predecessors.push(predecessor.to_bytes());
    }
    proto.root_tree = commit.root_tree.iter().map(|id| id.to_bytes()).collect();
    if !commit.conflict_labels.is_resolved() {
        proto.conflict_labels = commit.conflict_labels.as_slice().to_owned();
    }
    proto.change_id = commit.change_id.to_bytes();
    proto.description = commit.description.clone();
    proto.author = Some(signature_to_proto(&commit.author));
    proto.committer = Some(signature_to_proto(&commit.committer));
    proto
}

/// Check that `commit_from_proto` and jj can take a commit, whoever wrote it.
/// jj asserts on each of these, and an imported or signed commit has them too.
pub fn validate_commit(commit: &crate::protos::simple_store::Commit) -> anyhow::Result<()> {
    let ids = [&commit.parents, &commit.predecessors, &commit.root_tree];
    anyhow::ensure!(
        ids.into_iter().flatten().all(|id| id.len() == 20) && commit.change_id.len() == 16,
        "the commit has an id of a wrong length"
    );
    let terms = commit.root_tree.len();
    anyhow::ensure!(terms % 2 == 1, "the commit has {terms} root tree terms");
    // jj takes labels that are all empty for none, whatever their number.
    let labels = &commit.conflict_labels;
    let has_labels = labels.len() > 1 && labels.iter().any(|label| !label.is_empty());
    anyhow::ensure!(
        labels.is_empty() || (labels.len() % 2 == 1 && !has_labels) || labels.len() == terms,
        "the commit has {} labels for {terms} root tree terms",
        labels.len()
    );
    Ok(())
}

/// Validate the Git upload shape before constructing merges or writing a commit.
pub fn validate_git_commit(commit: &crate::protos::simple_store::Commit) -> anyhow::Result<()> {
    validate_commit(commit)?;
    if commit.parents.is_empty()
        || (!commit.conflict_labels.is_empty()
            && commit.conflict_labels.len() != commit.root_tree.len())
        || commit
            .conflict_labels
            .iter()
            .any(|label| label.contains('\n'))
        || commit.secure_sig.is_some()
    {
        anyhow::bail!("unsupported Git commit");
    }
    Ok(())
}

pub fn commit_from_proto(mut proto: crate::protos::simple_store::Commit) -> Commit {
    // Extract secure_sig before partial moves of proto fields
    let secure_sig = proto.secure_sig.take().map(|sig| SecureSig {
        data: proto.encode_to_vec(),
        sig,
    });

    let parents = proto.parents.into_iter().map(CommitId::new).collect();
    let predecessors = proto.predecessors.into_iter().map(CommitId::new).collect();
    let merge_builder: jj_lib::merge::MergeBuilder<_> =
        proto.root_tree.into_iter().map(TreeId::new).collect();
    let root_tree = merge_builder.build();
    let conflict_labels = jj_lib::conflict_labels::ConflictLabels::from_vec(proto.conflict_labels);
    let change_id = ChangeId::new(proto.change_id);

    Commit {
        parents,
        predecessors,
        root_tree,
        conflict_labels: conflict_labels.into_merge(),
        change_id,
        description: proto.description,
        author: signature_from_proto(proto.author.unwrap_or_default()),
        committer: signature_from_proto(proto.committer.unwrap_or_default()),
        secure_sig,
    }
}

fn signature_to_proto(signature: &Signature) -> crate::protos::simple_store::commit::Signature {
    crate::protos::simple_store::commit::Signature {
        name: signature.name.clone(),
        email: signature.email.clone(),
        timestamp: Some(crate::protos::simple_store::commit::Timestamp {
            millis_since_epoch: signature.timestamp.timestamp.0,
            tz_offset: signature.timestamp.tz_offset,
        }),
    }
}

fn signature_from_proto(proto: crate::protos::simple_store::commit::Signature) -> Signature {
    let timestamp = proto.timestamp.unwrap_or_default();
    Signature {
        name: proto.name,
        email: proto.email,
        timestamp: Timestamp {
            timestamp: MillisSinceEpoch(timestamp.millis_since_epoch),
            tz_offset: timestamp.tz_offset,
        },
    }
}

// ─── OpStore: Timestamp helpers ───────────────────────────────────────────────

fn op_timestamp_to_proto(timestamp: &Timestamp) -> crate::protos::simple_op_store::Timestamp {
    crate::protos::simple_op_store::Timestamp {
        millis_since_epoch: timestamp.timestamp.0,
        tz_offset: timestamp.tz_offset,
    }
}

fn op_timestamp_from_proto(proto: crate::protos::simple_op_store::Timestamp) -> Timestamp {
    Timestamp {
        timestamp: MillisSinceEpoch(proto.millis_since_epoch),
        tz_offset: proto.tz_offset,
    }
}

// ─── OpStore: Operation ───────────────────────────────────────────────────────

pub fn operation_to_proto(operation: &Operation) -> crate::protos::simple_op_store::Operation {
    let (commit_predecessors, stores_commit_predecessors) = match &operation.commit_predecessors {
        Some(map) => (commit_predecessors_map_to_proto(map), true),
        None => (vec![], false),
    };
    let parents = operation.parents.iter().map(|id| id.to_bytes()).collect();
    crate::protos::simple_op_store::Operation {
        view_id: operation.view_id.as_bytes().to_vec(),
        parents,
        metadata: Some(operation_metadata_to_proto(&operation.metadata)),
        commit_predecessors,
        stores_commit_predecessors,
    }
}

pub fn operation_from_proto(
    proto: crate::protos::simple_op_store::Operation,
) -> anyhow::Result<Operation> {
    let parents: Vec<OperationId> = proto
        .parents
        .into_iter()
        .map(|bytes| {
            anyhow::ensure!(
                bytes.len() == 64,
                "invalid operation id length: {}",
                bytes.len()
            );
            Ok(OperationId::new(bytes))
        })
        .collect::<anyhow::Result<_>>()?;
    let view_id = {
        anyhow::ensure!(
            proto.view_id.len() == 64,
            "invalid view id length: {}",
            proto.view_id.len()
        );
        ViewId::new(proto.view_id)
    };
    let metadata = operation_metadata_from_proto(proto.metadata.unwrap_or_default());
    let commit_predecessors = proto
        .stores_commit_predecessors
        .then(|| commit_predecessors_map_from_proto(proto.commit_predecessors));
    Ok(Operation {
        view_id,
        parents,
        metadata,
        commit_predecessors,
    })
}

fn operation_metadata_to_proto(
    metadata: &OperationMetadata,
) -> crate::protos::simple_op_store::OperationMetadata {
    crate::protos::simple_op_store::OperationMetadata {
        start_time: Some(op_timestamp_to_proto(&metadata.time.start)),
        end_time: Some(op_timestamp_to_proto(&metadata.time.end)),
        description: metadata.description.clone(),
        hostname: metadata.hostname.clone(),
        username: metadata.username.clone(),
        is_snapshot: metadata.is_snapshot,
        workspace_name: metadata.workspace_name.clone().map(Into::into),
        attributes: metadata
            .attributes
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    }
}

fn operation_metadata_from_proto(
    proto: crate::protos::simple_op_store::OperationMetadata,
) -> OperationMetadata {
    let time = TimestampRange {
        start: op_timestamp_from_proto(proto.start_time.unwrap_or_default()),
        end: op_timestamp_from_proto(proto.end_time.unwrap_or_default()),
    };
    OperationMetadata {
        time,
        description: proto.description,
        hostname: proto.hostname,
        username: proto.username,
        is_snapshot: proto.is_snapshot,
        workspace_name: proto.workspace_name.map(Into::into),
        attributes: proto.attributes.into_iter().collect(),
    }
}

fn commit_predecessors_map_to_proto(
    map: &BTreeMap<CommitId, Vec<CommitId>>,
) -> Vec<crate::protos::simple_op_store::CommitPredecessors> {
    map.iter()
        .map(
            |(commit_id, predecessor_ids)| crate::protos::simple_op_store::CommitPredecessors {
                commit_id: commit_id.to_bytes(),
                predecessor_ids: predecessor_ids.iter().map(|id| id.to_bytes()).collect(),
            },
        )
        .collect()
}

fn commit_predecessors_map_from_proto(
    proto: Vec<crate::protos::simple_op_store::CommitPredecessors>,
) -> BTreeMap<CommitId, Vec<CommitId>> {
    proto
        .into_iter()
        .map(|entry| {
            let commit_id = CommitId::new(entry.commit_id);
            let predecessor_ids = entry
                .predecessor_ids
                .into_iter()
                .map(CommitId::new)
                .collect();
            (commit_id, predecessor_ids)
        })
        .collect()
}

// ─── OpStore: View ────────────────────────────────────────────────────────────

pub fn view_to_proto(view: &View) -> crate::protos::simple_op_store::View {
    let wc_commit_ids = view
        .wc_commit_ids
        .iter()
        .map(|(name, id): (&WorkspaceNameBuf, &CommitId)| {
            (AsRef::<str>::as_ref(name).to_owned(), id.to_bytes())
        })
        .collect();
    // Sorted as in jj: the same view then has the same bytes.
    let mut head_ids: Vec<_> = view.head_ids.iter().map(|id| id.to_bytes()).collect();
    head_ids.sort();

    let bookmarks = bookmark_views_to_proto_legacy(&view.local_bookmarks, &view.remote_views);

    let local_tags = view
        .local_tags
        .iter()
        .map(|(name, target)| crate::protos::simple_op_store::Tag {
            name: AsRef::<str>::as_ref(name).to_owned(),
            target: ref_target_to_proto(target),
        })
        .collect();

    let remote_views = remote_views_to_proto(&view.remote_views);

    let git_refs = view
        .git_refs
        .iter()
        .map(|(name, target)| {
            #[allow(deprecated)]
            crate::protos::simple_op_store::GitRef {
                name: AsRef::<str>::as_ref(name).to_owned(),
                commit_id: Default::default(),
                target: ref_target_to_proto(target),
            }
        })
        .collect();

    let git_head = view
        .git_heads
        .get(WorkspaceName::DEFAULT)
        .and_then(ref_target_to_proto);
    let git_heads = view
        .git_heads
        .iter()
        .map(|(name, target)| crate::protos::simple_op_store::GitHead {
            name: name.as_str().to_owned(),
            target: ref_target_to_proto(target),
        })
        .collect();

    #[allow(deprecated)]
    crate::protos::simple_op_store::View {
        head_ids,
        wc_commit_id: Default::default(),
        wc_commit_ids,
        bookmarks,
        local_tags,
        remote_views,
        git_refs,
        git_head_legacy: Default::default(),
        git_head,
        git_heads,
        has_git_refs_migrated_to_remote_tags: true,
    }
}

pub fn view_from_proto(proto: crate::protos::simple_op_store::View) -> anyhow::Result<View> {
    let mut wc_commit_ids = BTreeMap::new();
    #[allow(deprecated)]
    if !proto.wc_commit_id.is_empty() {
        wc_commit_ids.insert(
            WorkspaceName::DEFAULT.to_owned(),
            CommitId::new(proto.wc_commit_id),
        );
    }
    for (name, commit_id) in proto.wc_commit_ids {
        wc_commit_ids.insert(WorkspaceNameBuf::from(name), CommitId::new(commit_id));
    }
    let head_ids = proto.head_ids.into_iter().map(CommitId::new).collect();

    let (local_bookmarks, mut remote_views) = bookmark_views_from_proto_legacy(proto.bookmarks)?;

    let local_tags = proto
        .local_tags
        .into_iter()
        .map(|tag_proto| {
            let name: RefNameBuf = tag_proto.name.into();
            Ok((name, ref_target_from_proto(tag_proto.target)?))
        })
        .collect::<anyhow::Result<_>>()?;

    let git_refs: BTreeMap<_, _> = proto
        .git_refs
        .into_iter()
        .map(|git_ref| {
            let name: GitRefNameBuf = git_ref.name.into();
            let target = if git_ref.target.is_some() {
                ref_target_from_proto(git_ref.target)?
            } else {
                #[allow(deprecated)]
                RefTarget::normal(CommitId::new(git_ref.commit_id))
            };
            Ok((name, target))
        })
        .collect::<anyhow::Result<_>>()?;

    // Use new remote_views format when available
    if !proto.remote_views.is_empty() {
        remote_views = remote_views_from_proto(proto.remote_views)?;
    }

    let mut git_heads: BTreeMap<WorkspaceNameBuf, RefTarget> = proto
        .git_heads
        .into_iter()
        .map(|entry| {
            Ok((
                WorkspaceNameBuf::from(entry.name),
                ref_target_from_proto(entry.target)?,
            ))
        })
        .collect::<anyhow::Result<_>>()?;
    #[allow(deprecated)]
    if git_heads.is_empty() {
        let git_head = if proto.git_head.is_some() {
            ref_target_from_proto(proto.git_head)?
        } else if !proto.git_head_legacy.is_empty() {
            RefTarget::normal(CommitId::new(proto.git_head_legacy))
        } else {
            RefTarget::absent()
        };
        if git_head.is_present() {
            git_heads.insert(WorkspaceName::DEFAULT.to_owned(), git_head);
        }
    }

    Ok(View {
        head_ids,
        local_bookmarks,
        local_tags,
        remote_views,
        git_refs,
        git_heads,
        wc_commit_ids,
    })
}

// ─── RefTarget helpers ────────────────────────────────────────────────────────

fn ref_target_to_proto(value: &RefTarget) -> Option<crate::protos::simple_op_store::RefTarget> {
    let term_to_proto =
        |term: &Option<CommitId>| crate::protos::simple_op_store::ref_conflict::Term {
            value: term.as_ref().map(|id| id.to_bytes()),
        };
    let conflict_proto = crate::protos::simple_op_store::RefConflict {
        removes: value.removes().map(term_to_proto).collect(),
        adds: value.adds().map(term_to_proto).collect(),
    };
    Some(crate::protos::simple_op_store::RefTarget {
        value: Some(crate::protos::simple_op_store::ref_target::Value::Conflict(
            conflict_proto,
        )),
    })
}

fn ref_target_from_proto(
    maybe_proto: Option<crate::protos::simple_op_store::RefTarget>,
) -> anyhow::Result<RefTarget> {
    let Some(proto) = maybe_proto else {
        return Ok(RefTarget::absent());
    };
    Ok(
        match proto
            .value
            .ok_or_else(|| anyhow::anyhow!("ref target is missing its value"))?
        {
            #[allow(deprecated)]
            crate::protos::simple_op_store::ref_target::Value::CommitId(id) => {
                RefTarget::normal(CommitId::new(id))
            }
            #[allow(deprecated)]
            crate::protos::simple_op_store::ref_target::Value::ConflictLegacy(conflict) => {
                let removes = conflict.removes.into_iter().map(CommitId::new);
                let adds = conflict.adds.into_iter().map(CommitId::new);
                RefTarget::from_legacy_form(removes, adds)
            }
            crate::protos::simple_op_store::ref_target::Value::Conflict(conflict) => {
                anyhow::ensure!(
                    conflict.adds.len() == conflict.removes.len() + 1,
                    "ref target conflict must have one more add than removes"
                );
                let term_from_proto = |term: crate::protos::simple_op_store::ref_conflict::Term| {
                    term.value.map(CommitId::new)
                };
                let removes = conflict.removes.into_iter().map(term_from_proto);
                let adds = conflict.adds.into_iter().map(term_from_proto);
                Merge::from_removes_adds(removes, adds)
            }
        },
    )
}

// ─── Bookmark/RemoteView helpers ──────────────────────────────────────────────

fn bookmark_views_to_proto_legacy(
    local_bookmarks: &BTreeMap<RefNameBuf, RefTarget>,
    remote_views: &BTreeMap<RemoteNameBuf, RemoteView>,
) -> Vec<crate::protos::simple_op_store::Bookmark> {
    // Collect all bookmark names (local + remote)
    let mut all_names: std::collections::BTreeSet<RefNameBuf> = std::collections::BTreeSet::new();
    for name in local_bookmarks.keys() {
        all_names.insert(name.clone());
    }
    for remote_view in remote_views.values() {
        for name in remote_view.bookmarks.keys() {
            all_names.insert(name.clone());
        }
    }

    all_names
        .into_iter()
        .map(|name| {
            let local_target = local_bookmarks
                .get(&name)
                .map(ref_target_to_proto)
                .unwrap_or(ref_target_to_proto(&RefTarget::absent()));
            let remote_bookmarks: Vec<_> = remote_views
                .iter()
                .filter_map(|(remote_name, remote_view)| {
                    remote_view.bookmarks.get(&name).map(|remote_ref| {
                        #[allow(deprecated)]
                        crate::protos::simple_op_store::RemoteBookmark {
                            remote_name: AsRef::<str>::as_ref(remote_name).to_owned(),
                            target: ref_target_to_proto(&remote_ref.target),
                            state: Some(remote_ref_state_to_proto(remote_ref.state)),
                        }
                    })
                })
                .collect();
            #[allow(deprecated)]
            crate::protos::simple_op_store::Bookmark {
                name: AsRef::<str>::as_ref(&name).to_owned(),
                local_target,
                remote_bookmarks,
            }
        })
        .collect()
}

type BookmarkViews = (
    BTreeMap<RefNameBuf, RefTarget>,
    BTreeMap<RemoteNameBuf, RemoteView>,
);

fn bookmark_views_from_proto_legacy(
    bookmarks_legacy: Vec<crate::protos::simple_op_store::Bookmark>,
) -> anyhow::Result<BookmarkViews> {
    let mut local_bookmarks: BTreeMap<RefNameBuf, RefTarget> = BTreeMap::new();
    let mut remote_views: BTreeMap<RemoteNameBuf, RemoteView> = BTreeMap::new();
    for bookmark_proto in bookmarks_legacy {
        let bookmark_name: RefNameBuf = bookmark_proto.name.into();
        let local_target = ref_target_from_proto(bookmark_proto.local_target)?;
        #[allow(deprecated)]
        let remote_bookmarks = bookmark_proto.remote_bookmarks;
        for remote_bookmark in remote_bookmarks {
            let remote_name: RemoteNameBuf = remote_bookmark.remote_name.into();
            let state = match remote_bookmark.state {
                Some(n) => remote_ref_state_from_proto(n)?,
                None => RemoteRefState::New,
            };
            let remote_view = remote_views.entry(remote_name).or_default();
            let remote_ref = RemoteRef {
                target: ref_target_from_proto(remote_bookmark.target)?,
                state,
            };
            remote_view
                .bookmarks
                .insert(bookmark_name.clone(), remote_ref);
        }
        if local_target.is_present() {
            local_bookmarks.insert(bookmark_name, local_target);
        }
    }
    Ok((local_bookmarks, remote_views))
}

fn remote_views_to_proto(
    remote_views: &BTreeMap<RemoteNameBuf, RemoteView>,
) -> Vec<crate::protos::simple_op_store::RemoteView> {
    remote_views
        .iter()
        .map(|(name, view)| crate::protos::simple_op_store::RemoteView {
            name: AsRef::<str>::as_ref(name).to_owned(),
            bookmarks: remote_refs_to_proto(&view.bookmarks),
            tags: remote_refs_to_proto(&view.tags),
        })
        .collect()
}

fn remote_views_from_proto(
    remote_views_proto: Vec<crate::protos::simple_op_store::RemoteView>,
) -> anyhow::Result<BTreeMap<RemoteNameBuf, RemoteView>> {
    remote_views_proto
        .into_iter()
        .map(|proto| {
            let name: RemoteNameBuf = proto.name.into();
            let view = RemoteView {
                bookmarks: remote_refs_from_proto(proto.bookmarks)?,
                tags: remote_refs_from_proto(proto.tags)?,
            };
            Ok((name, view))
        })
        .collect()
}

fn remote_refs_to_proto(
    remote_refs: &BTreeMap<RefNameBuf, RemoteRef>,
) -> Vec<crate::protos::simple_op_store::RemoteRef> {
    remote_refs
        .iter()
        .map(
            |(name, remote_ref)| crate::protos::simple_op_store::RemoteRef {
                name: AsRef::<str>::as_ref(name).to_owned(),
                target_terms: ref_target_to_terms_proto(&remote_ref.target),
                state: remote_ref_state_to_proto(remote_ref.state),
            },
        )
        .collect()
}

fn remote_refs_from_proto(
    remote_refs_proto: Vec<crate::protos::simple_op_store::RemoteRef>,
) -> anyhow::Result<BTreeMap<RefNameBuf, RemoteRef>> {
    remote_refs_proto
        .into_iter()
        .map(|proto| {
            let name: RefNameBuf = proto.name.into();
            let remote_ref = RemoteRef {
                target: ref_target_from_terms_proto(proto.target_terms)?,
                state: remote_ref_state_from_proto(proto.state)?,
            };
            Ok((name, remote_ref))
        })
        .collect()
}

fn ref_target_to_terms_proto(
    value: &RefTarget,
) -> Vec<crate::protos::simple_op_store::RefTargetTerm> {
    value
        .iter()
        .map(|term| term.as_ref().map(|id| id.to_bytes()))
        .map(|value| crate::protos::simple_op_store::RefTargetTerm { value })
        .collect()
}

fn ref_target_from_terms_proto(
    proto: Vec<crate::protos::simple_op_store::RefTargetTerm>,
) -> anyhow::Result<RefTarget> {
    let terms: Vec<_> = proto
        .into_iter()
        .map(|crate::protos::simple_op_store::RefTargetTerm { value }| value.map(CommitId::new))
        .collect();
    anyhow::ensure!(
        !terms.len().is_multiple_of(2),
        "even number of ref target terms: {}",
        terms.len()
    );
    let small: smallvec::SmallVec<[_; 1]> = terms.into();
    Ok(Merge::from_vec(small))
}

fn remote_ref_state_to_proto(state: RemoteRefState) -> i32 {
    let proto_state = match state {
        RemoteRefState::New => crate::protos::simple_op_store::RemoteRefState::New,
        RemoteRefState::Tracked => crate::protos::simple_op_store::RemoteRefState::Tracked,
    };
    proto_state as i32
}

fn remote_ref_state_from_proto(proto_value: i32) -> anyhow::Result<RemoteRefState> {
    let proto_state: crate::protos::simple_op_store::RemoteRefState = proto_value
        .try_into()
        .map_err(|prost::UnknownEnumValue(n)| anyhow::anyhow!("invalid remote ref state: {n}"))?;
    Ok(match proto_state {
        crate::protos::simple_op_store::RemoteRefState::New => RemoteRefState::New,
        crate::protos::simple_op_store::RemoteRefState::Tracked => RemoteRefState::Tracked,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_metadata_and_git_heads_match_native_storage() {
        use jj_lib::content_hash::blake2b_hash;
        use jj_lib::op_store::{OpStore as _, RootOperationData};
        use jj_lib::simple_op_store::SimpleOpStore;
        use pollster::FutureExt as _;

        let directory = tempfile::tempdir().unwrap();
        let root = CommitId::new(vec![0; 20]);
        let store = SimpleOpStore::init(
            directory.path(),
            RootOperationData {
                root_commit_id: root.clone(),
            },
        )
        .unwrap();
        let mut view = View::make_root(root);
        for (name, byte) in [("default", 1), ("agent-b", 2)] {
            view.git_heads.insert(
                name.into(),
                RefTarget::normal(CommitId::new(vec![byte; 20])),
            );
        }
        let view_id = store.write_view(&view).block_on().unwrap();
        let encoded_view = view_to_proto(&view).encode_to_vec();
        let native_view =
            std::fs::read(directory.path().join("views").join(view_id.hex())).unwrap();
        assert_eq!(
            view_from_proto(
                crate::protos::simple_op_store::View::decode(native_view.as_slice()).unwrap()
            )
            .unwrap(),
            view
        );
        assert_eq!(encoded_view, native_view);
        assert_eq!(view_id.as_bytes(), blake2b_hash(&view).as_slice());

        let mut operation = Operation::make_root(view_id);
        operation.parents.push(store.root_operation_id().clone());
        operation.metadata.workspace_name = Some("agent-b".into());
        operation
            .metadata
            .attributes
            .insert("command".into(), "snapshot".into());
        let operation_id = store.write_operation(&operation).block_on().unwrap();
        let native_operation =
            std::fs::read(directory.path().join("operations").join(operation_id.hex())).unwrap();
        let decoded = operation_from_proto(
            crate::protos::simple_op_store::Operation::decode(native_operation.as_slice()).unwrap(),
        )
        .unwrap();
        assert_eq!(decoded, operation);
        assert_eq!(
            operation_to_proto(&operation).encode_to_vec(),
            native_operation
        );
        assert_eq!(operation_id.as_bytes(), blake2b_hash(&decoded).as_slice());
    }

    #[test]
    fn tree_and_commit_encodings_match_native_simple_backend() {
        use jj_lib::backend::Backend as _;
        use jj_lib::repo_path::RepoPath;
        use jj_lib::simple_backend::SimpleBackend;
        use pollster::FutureExt as _;

        let directory = tempfile::tempdir().unwrap();
        let backend = SimpleBackend::init(directory.path());

        let tree = Tree::from_sorted_entries(vec![(
            RepoPathComponentBuf::new("file.txt".to_owned()).unwrap(),
            TreeValue::File {
                id: FileId::new(vec![7; 20]),
                executable: true,
                copy_id: CopyId::new(vec![0; 16]),
            },
        )]);
        let tree_id = backend
            .write_tree(RepoPath::root(), &tree)
            .block_on()
            .unwrap();
        let native_tree =
            std::fs::read(directory.path().join("trees").join(tree_id.hex())).unwrap();
        assert_eq!(tree_to_proto(&tree).encode_to_vec(), native_tree);

        let commit = Commit {
            parents: vec![CommitId::new(vec![1; 20]), CommitId::new(vec![2; 20])],
            predecessors: vec![CommitId::new(vec![3; 20])],
            root_tree: Merge::resolved(tree_id.clone()),
            conflict_labels: Merge::resolved(String::new()),
            change_id: ChangeId::new(vec![4; 32]),
            description: "native encoding".to_owned(),
            author: Signature {
                name: "Author".to_owned(),
                email: "author@example.com".to_owned(),
                timestamp: Timestamp {
                    timestamp: MillisSinceEpoch(1_700_000_000_000),
                    tz_offset: 120,
                },
            },
            committer: Signature {
                name: "Committer".to_owned(),
                email: "committer@example.com".to_owned(),
                timestamp: Timestamp {
                    timestamp: MillisSinceEpoch(1_700_000_001_000),
                    tz_offset: -60,
                },
            },
            secure_sig: None,
        };
        let expected_proto = commit_to_proto(&commit);
        let (commit_id, _) = backend
            .write_commit(commit.clone(), None)
            .block_on()
            .unwrap();
        let native_commit =
            std::fs::read(directory.path().join("commits").join(commit_id.hex())).unwrap();
        assert_eq!(expected_proto.encode_to_vec(), native_commit);
        assert_eq!(
            commit_from_proto(
                crate::protos::simple_store::Commit::decode(native_commit.as_slice()).unwrap()
            ),
            commit
        );
    }

    /// Every accepted commit goes through the conversion that would panic.
    #[test]
    fn a_commit_is_valid_when_jj_can_take_it() {
        use crate::protos::simple_store::Commit as Proto;
        let commit = |terms: usize, labels: &[&str]| Proto {
            root_tree: vec![vec![4; 20]; terms],
            conflict_labels: labels.iter().map(|label| label.to_string()).collect(),
            change_id: vec![5; 16],
            ..Default::default()
        };
        let taken = |proto: Proto| {
            let valid = validate_commit(&proto).is_ok();
            if valid {
                let commit = commit_from_proto(proto);
                let labels =
                    jj_lib::conflict_labels::ConflictLabels::from_merge(commit.conflict_labels);
                let sides = commit.root_tree.num_sides();
                assert!(labels.num_sides().is_none_or(|labeled| labeled == sides));
            }
            valid
        };
        for (terms, labels, valid) in [
            (0, &[][..], false),
            (1, &[], true),
            (2, &[], false),
            (3, &[], true),
            (3, &["a", "b", "c"], true),
            (3, &["a", "", "c"], true),
            (3, &["a", "b"], false),
            (3, &["a", "b", "c", "d", "e"], false),
            (1, &["a", "b", "c"], false),
            // jj drops these labels.
            (1, &["a"], true),
            (3, &["a"], true),
            (1, &["", "", ""], true),
            (1, &["", ""], false),
        ] {
            assert_eq!(taken(commit(terms, labels)), valid, "{terms} {labels:?}");
        }

        // The root commit has no parents, and imported commits can be signed.
        let imported = Proto {
            parents: vec![vec![1; 20], vec![2; 20]],
            predecessors: vec![vec![3; 20]],
            secure_sig: Some(b"signature".to_vec()),
            ..commit(1, &[])
        };
        assert!(taken(imported.clone()));
        // An upload has to be in the one form that Tandem writes.
        let upload = |labels: &[&str]| {
            let parents = vec![vec![1; 20]];
            validate_git_commit(&Proto {
                parents,
                ..commit(3, labels)
            })
        };
        assert!(upload(&[]).is_ok() && upload(&["a", "b", "c"]).is_ok());
        assert!(upload(&["a"]).is_err() && upload(&["a", "b\n", "c"]).is_err());
        assert!(validate_git_commit(&imported).is_err());
        let changes: [fn(&mut Proto); 4] = [
            |commit| commit.parents[1] = vec![2; 19],
            |commit| commit.predecessors[0] = vec![3; 21],
            |commit| commit.root_tree[0] = Vec::new(),
            |commit| commit.change_id = vec![5; 20],
        ];
        for change in changes {
            let mut wrong = imported.clone();
            change(&mut wrong);
            assert!(!taken(wrong));
        }
    }

    #[test]
    #[allow(deprecated)]
    fn malformed_ref_targets_are_errors_instead_of_panics() {
        use crate::protos::simple_op_store::{
            ref_target, RefTarget as ProtoRefTarget, View as ProtoView,
        };
        for target in [
            ProtoRefTarget { value: None },
            ProtoRefTarget {
                value: Some(ref_target::Value::Conflict(Default::default())),
            },
        ] {
            assert!(view_from_proto(ProtoView {
                git_head: Some(target),
                ..Default::default()
            })
            .is_err());
        }
    }

    #[test]
    fn canonical_operation_encoding_is_stable() {
        let proto = crate::protos::simple_op_store::Operation {
            view_id: vec![7; 64],
            parents: vec![vec![3; 64], vec![5; 64]],
            metadata: Some(crate::protos::simple_op_store::OperationMetadata {
                start_time: Some(Default::default()),
                end_time: Some(Default::default()),
                description: String::new(),
                hostname: String::new(),
                username: String::new(),
                is_snapshot: false,
                workspace_name: None,
                attributes: Default::default(),
            }),
            commit_predecessors: Vec::new(),
            stores_commit_predecessors: false,
        };
        let expected = proto.encode_to_vec();
        let operation = operation_from_proto(proto).expect("valid operation");
        let encoded = operation_to_proto(&operation).encode_to_vec();

        assert_eq!(encoded, expected);
    }

    #[test]
    fn malformed_operation_ids_are_rejected_at_the_boundary() {
        let proto = crate::protos::simple_op_store::Operation {
            view_id: vec![0; 64],
            parents: vec![vec![0; 63]],
            ..Default::default()
        };

        assert!(operation_from_proto(proto).is_err());
    }
}
