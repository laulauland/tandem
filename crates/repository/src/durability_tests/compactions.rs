//! What a compaction changes for the publishes after it.

use std::collections::BTreeMap;

use super::*;
use crate::closure::ObjectKey;
use crate::storage_v2::{
    catalog_kind, checkpoint_key, CheckpointPayload, ObjectSegmentRef, StorageManifest,
    KIND_COMMIT, KIND_OPERATION, KIND_TREE, KIND_VIEW, MANIFEST_KEY,
};
use jj_tandem_storage::runs::{encode_run, run_key, Location, Run};
use jj_tandem_storage::segments::{blake2b_256_hex, segment_key, SegmentBuilder};

/// The entry of the operation is gone, so an index that names it again could not
/// be opened. It is an ancestor of the heads: the answer is those heads.
#[test]
fn a_repeated_publish_of_a_compacted_operation_changes_nothing() {
    let host = Host::new();
    let faults = Arc::new(FaultPoints::default());
    let repo = host.start_with(faults.clone());
    let f = upload_file(&repo, b"promised");
    let (a, first) = save_note(&repo, &initial_op(&repo), 1, &f);
    let (b, second) = save_note(&repo, &a.id, 2, &f);
    repo.compact_sync(true).unwrap();
    assert!(!repo.bucket.exists(&wal_key(&to_hex(&a.id))).unwrap());
    let before = index(&repo);
    faults.fail_reconciles(1);

    let answer = publish_at(&repo, &a, before.version).unwrap();

    assert!(answer.ok);
    assert_eq!((answer.heads, answer.version), (vec![b.id], before.version));
    assert_eq!(index(&repo), before);
    drop(repo);
    for rev in [first, second] {
        assert_eq!(
            host.read_after_disk_loss(&rev, "note"),
            Ok(b"promised".to_vec())
        );
    }
}

/// Put the checkpoint in the form of v0.5.0, which does not say what is
/// complete.
fn forget_completeness(repo: &Repository) {
    write_old_checkpoint(repo, |payload| {
        payload.incomplete = None;
        payload.lossy = None;
    });
}

/// Also put the objects in the form of v0.5.0: trees and commits as jj reads
/// them, under the id of the Git object.
pub(super) fn pack_like_an_old_release(repo: &Repository) {
    pack_again(repo, |kind, id| match kind {
        KIND_TREE => repo.get_object_sync("tree", id).ok(),
        KIND_COMMIT => repo.get_object_sync("commit", id).ok(),
        _ => repo.catalog.fetch_unchecked(kind, id).unwrap(),
    });
    for key in repo.bucket.list_prefix("wal/").unwrap() {
        records_as_v050(repo, &key);
    }
}

/// Rewrite an entry or a shard as v0.5.0 wrote it. Returns how many trees do
/// not replay now.
pub(super) fn records_as_v050(repo: &Repository, key: &str) -> usize {
    let mut entry = WalEntry::decode(&repo.bucket.get(key).unwrap().unwrap()).unwrap();
    let mut trees = 0;
    for record in &mut entry.records {
        if git_object::raw_contents(Kind::Tree, &record.data).is_some() {
            record.data = repo.get_object_sync("tree", &record.id).unwrap();
            trees += 1;
        } else if git_object::raw_contents(Kind::Commit, &record.data).is_some() {
            record.data = repo.get_object_sync("commit", &record.id).unwrap();
        }
    }
    let encoded = entry.encode().unwrap();
    repo.bucket.put_overwrite(key, &encoded).unwrap();
    trees
}

/// Also leave out objects that the index files of the checkpoint may know.
pub(super) fn pack_without(repo: &Repository, left_out: &[&[u8]]) {
    pack_again(repo, |kind, id| {
        let kept = !left_out.contains(&id);
        kept.then(|| repo.catalog.fetch_unchecked(kind, id).unwrap().unwrap())
    });
}

/// Also have `data` in the place of the object `id`.
pub(super) fn pack_with(repo: &Repository, id: &[u8], data: &[u8]) {
    pack_again(repo, |kind, of| match of == id {
        true => Some(data.to_vec()),
        false => repo.catalog.fetch_unchecked(kind, of).unwrap(),
    });
}

/// Let the checkpoint of today have `data` in the place of the object.
pub(super) fn pack_wrong(repo: &Repository, (kind, id): &ObjectKey, data: &[u8]) {
    let mut builder = SegmentBuilder::new();
    builder.insert(catalog_kind(*kind), id.clone(), data.to_vec());
    let (segment, bytes, _) = builder.finish().unwrap();
    let bucket = &repo.bucket;
    bucket
        .put_immutable(&segment_key(&segment), &bytes)
        .unwrap();
    let location = Location {
        segment,
        incomplete: false,
        lossy: false,
    };
    let objects = BTreeMap::from([((catalog_kind(*kind), id.clone()), location)]);
    let run = Run::open(encode_run(&objects).unwrap()).unwrap();
    bucket
        .put_immutable(&run_key(run.id()), run.bytes())
        .unwrap();
    let mut manifest = repo.catalog.checkpoint().manifest().unwrap().clone();
    manifest.runs.insert(0, run.id().to_string());
    bucket
        .put_overwrite(MANIFEST_KEY, &manifest.encode().unwrap())
        .unwrap();
}

/// Put what `record` gives for each packed object in one new segment, under a
/// checkpoint in the form of v0.5.0.
fn pack_again(repo: &Repository, record: impl Fn(u8, &[u8]) -> Option<Vec<u8>>) {
    write_old_checkpoint(repo, |payload| {
        payload.incomplete = None;
        payload.lossy = None;
        let mut builder = SegmentBuilder::new();
        payload.object_index.retain(|object| {
            let id = from_hex(&object.id_hex).unwrap();
            let data = record(object.kind, &id);
            let kept = data.is_some();
            if let Some(data) = data {
                builder.insert(object.kind, id, data);
            }
            kept
        });
        let (segment, bytes, _) = builder.finish().unwrap();
        for object in &mut payload.object_index {
            object.segment_id = segment.clone();
        }
        repo.bucket
            .put_immutable(&segment_key(&segment), &bytes)
            .unwrap();
        payload.segments = vec![segment];
    });
}

/// Replace the checkpoint with an equal one in the form that all releases up to
/// 0.5 wrote, after an `edit`.
pub(super) fn write_old_checkpoint(repo: &Repository, edit: impl FnOnce(&mut CheckpointPayload)) {
    let checkpoint = repo.catalog.checkpoint();
    let cut = checkpoint.manifest().unwrap().cut();
    let mut head_ops_and_views = Vec::new();
    for head in &cut.op_heads {
        let id = from_hex(head).unwrap();
        let data = repo.get_operation_sync(&id).unwrap();
        let view_id = jj_tandem_jj::ids::operation_with_id(&data)
            .unwrap()
            .1
            .view_id;
        let view = repo.get_view_sync(view_id.as_bytes()).unwrap();
        head_ops_and_views.push((KIND_OPERATION, head.clone(), data));
        head_ops_and_views.push((KIND_VIEW, view_id.hex(), view));
    }
    let mut object_index = Vec::new();
    let mut incomplete = Vec::new();
    let mut lossy = Vec::new();
    for (kind, id, location) in checkpoint.objects() {
        let id_hex = to_hex(id);
        if location.incomplete {
            incomplete.push((kind, id_hex.clone()));
        }
        if location.lossy {
            lossy.push((kind, id_hex.clone()));
        }
        object_index.push(ObjectSegmentRef {
            kind,
            id_hex,
            segment_id: location.segment.to_string(),
        });
    }
    let mut jj_index_files = Vec::new();
    for directory in ["op_links", "segments", "changed_paths"] {
        let Ok(files) = std::fs::read_dir(repo.repo_dir.join("index").join(directory)) else {
            continue;
        };
        for file in files {
            let file = file.unwrap();
            let name = format!("{directory}/{}", file.file_name().to_str().unwrap());
            jj_index_files.push((name, std::fs::read(file.path()).unwrap()));
        }
    }
    let mut payload = CheckpointPayload {
        version: cut.version,
        op_heads: cut.op_heads,
        workspace_heads: cut.workspace_heads,
        segments: checkpoint
            .segments()
            .iter()
            .map(|id| id.to_string())
            .collect(),
        object_index,
        incomplete: Some(incomplete),
        lossy: Some(lossy),
        jj_index_files,
        head_ops_and_views,
    };
    edit(&mut payload);
    let bytes = zstd::bulk::compress(&serde_json::to_vec(&payload).unwrap(), 3).unwrap();
    let manifest = StorageManifest {
        version: payload.version,
        checkpoint_id: blake2b_256_hex(&bytes),
        checkpoint_op_heads: payload.op_heads,
        live_segments: payload.segments,
        updated_at: 0,
    };
    let bucket = &repo.bucket;
    bucket
        .put_immutable(&checkpoint_key(&manifest.checkpoint_id), &bytes)
        .unwrap();
    bucket
        .put_overwrite(MANIFEST_KEY, &manifest.encode().unwrap())
        .unwrap();
}

#[test]
fn a_description_edit_after_a_compaction_does_not_read_the_tree() {
    fn cost(count: usize, by_an_old_release: bool) -> usize {
        let host = Host::new();
        let mut repo = host.start();
        let names = (0..count)
            .map(|i| format!("file-{i:04}"))
            .collect::<Vec<_>>();
        let files = names
            .iter()
            .map(|name| upload_file(&repo, name.as_bytes()))
            .collect::<Vec<_>>();
        let entries = names
            .iter()
            .zip(&files)
            .map(|(name, file)| (name.as_str(), file.as_slice()))
            .collect::<Vec<_>>();
        let original = upload_commit(&repo, 1, None, &entries);
        let op = upload_operation(&repo, &initial_op(&repo), &original);
        publish(&repo, &op);
        repo.compact_sync(true).unwrap();
        if by_an_old_release {
            forget_completeness(&repo);
            drop(repo);
            repo = host.start();
            assert!(!repo.catalog.checkpoint().knows_completeness());
        }
        let mut data = protos::simple_store::Commit::decode(
            repo.get_object_sync("commit", &original)
                .unwrap()
                .as_slice(),
        )
        .unwrap();
        data.description = "edited message".into();
        let rewrite = repo
            .put_object_sync("commit", &data.encode_to_vec())
            .unwrap()
            .0;
        publish(&repo, &upload_operation(&repo, &op.id, &rewrite));
        repo.evidence_objects()
    }
    for by_an_old_release in [false, true] {
        assert_eq!(
            cost(128, by_an_old_release),
            cost(1, by_an_old_release),
            "objects that the publish looked at"
        );
    }
}

#[test]
fn a_publish_on_a_checkpoint_of_an_old_release_does_not_read_its_history() {
    let cost = |commits: u8| {
        let host = Host::new();
        let repo = host.start();
        let mut head = initial_op(&repo);
        let mut tip = None;
        let mut save_next = |repo: &Repository, change: u8| {
            let file = upload_file(repo, &[change]);
            let commit = upload_commit(repo, change, tip.as_deref(), &[("note", &file)]);
            let op = upload_operation(repo, &head, &commit);
            publish(repo, &op);
            (head, tip) = (op.id, Some(commit));
        };
        for change in 0..commits {
            save_next(&repo, change);
        }
        repo.compact_sync(true).unwrap();
        forget_completeness(&repo);
        drop(repo);

        let repo = host.start();
        save_next(&repo, commits);
        repo.evidence_objects()
    };
    assert_eq!(cost(8), cost(1), "objects that the publish looked at");
}

/// A commit id does not cover the predecessors, and the record of a land is
/// only in them. jj compares a new commit with those on the disk; this one is
/// still only in the checkpoint.
#[test]
fn a_commit_with_the_contents_of_a_landed_one_does_not_replace_its_record() {
    let host = Host::new();
    let repo = host.start();
    // The second land makes a new commit, on top of the first.
    let saved = ["first", "second"].map(|name| snapshot(&repo, name, name, b"landed"));
    let [_, landed] = saved.map(|id| from_hex(&land(&repo, &id)).unwrap());
    let record = repo.read_record(&(RecordKind::Commit, landed.clone()));
    let data = record.unwrap().unwrap().data;
    let mut same = protos::simple_store::Commit::decode(&data[..]).unwrap();
    let predecessors = std::mem::take(&mut same.predecessors);
    assert_eq!(predecessors.len(), 2);
    repo.compact_sync(true).unwrap();
    drop(repo);

    let cold = host.start_on_new_disk().unwrap();
    let (id, _) = cold
        .put_object_sync("commit", &same.encode_to_vec())
        .unwrap();
    publish(&cold, &upload_operation(&cold, &initial_op(&cold), &id));
    cold.compact_sync(true).unwrap();
    let after_disk_loss = || host.start_on_new_disk().unwrap();
    for repo in [cold, after_disk_loss()] {
        let read = |id: &[u8]| {
            let commit = repo.store.get_commit(&CommitId::new(id.to_vec())).unwrap();
            let predecessors = &commit.store_commit().predecessors;
            predecessors
                .iter()
                .map(|id| id.to_bytes())
                .collect::<Vec<_>>()
        };
        assert_eq!(read(&landed), predecessors);
        assert_eq!(read(&id), Vec::<Vec<u8>>::new());
    }
}

/// Many heads at a compaction, each with its own commit and history.
#[test]
fn many_heads_share_one_index() {
    let host = Host::new();
    let faults = Arc::new(FaultPoints::default());
    let repo = host.start_with(faults.clone());
    let root = initial_op(&repo);
    let count = 24u8;
    faults.fail_reconciles(count.into());
    let mut heads = Vec::new();
    for change in 1..=count {
        let file = upload_file(&repo, &[change]);
        let below = upload_commit(&repo, change, None, &[("note", &file)]);
        let commit = upload_commit(&repo, change + 100, Some(&below), &[("note", &file)]);
        let op = upload_operation(&repo, &root, &commit);
        publish(&repo, &op);
        heads.push((op, below, commit));
    }
    assert_eq!(index(&repo).op_heads.len(), count as usize);
    repo.compact_sync(true).unwrap();
    drop(repo);
    let cold = host.start_on_new_disk().unwrap();
    use jj_lib::repo::Repo as _;
    for (op, below, commit) in &heads {
        let id = jj_lib::op_store::OperationId::new(op.id.clone());
        let at = cold.load_repo_at(&id).unwrap();
        // The view shows its own commits and no others.
        let revset = jj_lib::revset::RevsetExpression::all()
            .evaluate(&*at)
            .unwrap();
        let shown: Vec<_> = pollster::block_on(futures::TryStreamExt::try_collect::<Vec<_>>(
            revset.stream(),
        ))
        .unwrap()
        .iter()
        .map(|id| id.to_bytes())
        .collect();
        let zero = at.store().root_commit_id().to_bytes();
        assert_eq!(shown, vec![commit.clone(), below.clone(), zero]);
    }
    let merged = cold.load_head_repo().unwrap();
    assert_eq!(merged.view().heads().len(), count as usize);
    // Work goes on, and comes back.
    let (_, saved) = save_note(&cold, &heads[3].0.id, 99, &upload_file(&cold, b"more"));
    cold.compact_sync(true).unwrap();
    drop(cold);
    assert_eq!(
        host.read_after_disk_loss(&saved, "note"),
        Ok(b"more".to_vec())
    );
}
