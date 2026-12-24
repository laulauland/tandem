//! Buckets that v0.5.0 left with an indexed operation whose entry does not have
//! every object. A gap that this disk can fill is filled by the next publish. A
//! lost object only stops work that names it again.

use super::compactions::pack_without;
use super::*;
use crate::lane::MAX_PLANS;
use crate::{HostBusy, InvalidRequest, MissingObject};

/// Publish a commit with `kept` and `lost`, then remove the object of `lost`
/// from the WAL entry, as a restart before the publish did in v0.5.0.
pub(super) fn publish_with_a_gap(repo: &Repository, lost: &[u8]) -> (Operation, Vec<u8>, Vec<u8>) {
    let kept = upload_file(repo, b"kept");
    let file = upload_file(repo, lost);
    let commit = upload_commit(repo, 1, None, &[("kept", &kept), ("lost", &file)]);
    let op = upload_operation(repo, &initial_op(repo), &commit);
    publish(repo, &op);
    remove_from_entry(repo, &op, &file);
    (op, commit, file)
}

fn remove_from_entry(repo: &Repository, op: &Operation, object: &[u8]) {
    let key = wal_key(&to_hex(&op.id));
    let mut entry = WalEntry::decode(&repo.bucket.get(&key).unwrap().unwrap()).unwrap();
    let before = entry.records.len();
    entry.records.retain(|record| record.id != object);
    assert_eq!(entry.records.len(), before - 1);
    repo.bucket
        .put_overwrite(&key, &entry.encode().unwrap())
        .unwrap();
}

#[test]
fn the_next_publish_fills_a_gap_that_the_disk_can_fill() {
    let host = Host::new();
    let repo = host.start();
    let lost = b"lost\x00\xff";
    let (base, commit, _) = publish_with_a_gap(&repo, lost);
    drop(repo);
    let commit = to_hex(&commit);
    assert!(host.read_after_disk_loss(&commit, "lost").is_err());

    let repo = host.start();
    let other = upload_file(&repo, b"unrelated");
    let (op, _) = save_note(&repo, &base.id, 2, &other);
    let (op_after, _) = save_note(&repo, &op.id, 3, &other);
    drop(repo);

    assert_eq!(
        host.read_after_disk_loss(&commit, "lost"),
        Ok(lost.to_vec())
    );
    // The gap is filled once, by the first publish.
    let repo = host.start_on_new_disk().unwrap();
    let count = |op: &Operation| {
        let bytes = repo.bucket.get(&wal_key(&to_hex(&op.id))).unwrap();
        let records = WalEntry::decode(&bytes.unwrap()).unwrap().records;
        records.iter().filter(|record| record.data == lost).count()
    };
    assert_eq!((count(&op), count(&op_after)), (1, 0));
}

#[test]
fn a_lost_object_stops_only_the_work_that_names_it() {
    lose_an_object(false);
}

/// The new checkpoint says what is lost, and no more than that is refused.
#[test]
fn a_compaction_goes_on_without_a_lost_object() {
    lose_an_object(true);
}

fn lose_an_object(compacted: bool) {
    let compact = |repo: &Repository| {
        if compacted {
            repo.compact_sync(true).unwrap();
        }
    };
    let host = Host::new();
    let repo = host.start();
    let lost = b"lost\x00\xff";
    let (base, commit, file) = publish_with_a_gap(&repo, lost);
    drop(repo);

    // Work on top of the commit that has the gap.
    let repo = host.start_on_new_disk().unwrap();
    assert_eq!(lost_objects(&repo), 0);
    compact(&repo);
    assert_eq!(lost_objects(&repo) > 0, compacted);
    let kept = upload_file(&repo, b"kept");
    let new = upload_file(&repo, b"new");
    let files = [("kept", &kept[..]), ("lost", &file), ("new", &new)];
    let child = upload_commit(&repo, 2, Some(&commit), &files);
    let add_child = upload_operation(&repo, &base.id, &child);
    publish(&repo, &add_child);
    assert_eq!(land(&repo, &to_hex(&child)), to_hex(&child));

    compact(&repo);

    // The lost object in another commit would be a new promise, at a new path
    // as well as in the same tree.
    let files = [("kept", &kept[..]), ("lost", &file), ("lost-2", &file)];
    let same_tree = upload_commit(&repo, 4, None, &files[..2]);
    let copy = upload_commit(&repo, 3, Some(&commit), &files);
    let head = repo.get_heads_sync().unwrap();
    let on_head = |commit| upload_operation(&repo, &from_hex(&head.heads[0]).unwrap(), commit);
    let add_copy = on_head(&copy);
    for op in [&on_head(&same_tree), &add_copy] {
        let error = publish_at(&repo, op, head.version).err().unwrap();
        let missing = MissingObject {
            kind: "file",
            id: to_hex(&file),
        };
        assert_eq!(error.downcast_ref(), Some(&missing), "{error:#}");
        assert_eq!(repo.get_heads_sync().unwrap().version, head.version);
    }

    // A client that has the object repairs the old commit too.
    upload_file(&repo, lost);
    publish(&repo, &add_copy);
    compact(&repo);
    if compacted {
        let checkpoint = repo.catalog.checkpoint();
        assert!(checkpoint.objects().all(|(_, _, at)| !at.incomplete));
        assert_eq!(checkpoint.unfinished_operations().count(), 0);
    }
    drop(repo);
    for (commit, path, bytes) in [
        (&child, "new", &b"new"[..]),
        (&copy, "lost-2", lost),
        (&commit, "lost", lost),
    ] {
        let read = host.read_after_disk_loss(&to_hex(commit), path);
        assert_eq!(read, Ok(bytes.to_vec()));
    }
}

/// The bucket gets the tree at the next publish, but the file below it is lost.
#[test]
fn a_filled_gap_does_not_vouch_for_what_is_below_it() {
    let host = Host::new();
    let repo = host.start();
    let (op, commit, file) = publish_with_a_gap(&repo, b"lost");
    let read_back = repo.store.get_commit(&CommitId::new(commit)).unwrap();
    let tree = read_back.tree_ids().first().to_bytes();
    remove_from_entry(&repo, &op, &tree);
    let lost = local_file(&repo, &file);
    drop(repo);
    std::fs::remove_file(lost).unwrap();

    let disk = host.root.path().join("disk");
    let repo = Repository::new_with_cache_limit(&settings(), disk, Some(&host.bucket), 0).unwrap();
    let (op, note) = save_note(&repo, &op.id, 2, &upload_file(&repo, b"healthy"));
    let copy = raw_objects::upload_commit_of(&repo, Some(&from_hex(&note).unwrap()), &[&tree]);
    let op = upload_operation(&repo, &op.id, &copy);
    let error = publish_at(&repo, &op, index(&repo).version).err().unwrap();
    let missing = MissingObject {
        kind: "file",
        id: to_hex(&file),
    };
    assert_eq!(error.downcast_ref(), Some(&missing), "{error:#}");
}

/// An entry that is gone completely is written again as well.
#[test]
fn opening_writes_the_entry_that_an_indexed_operation_lost() {
    let host = Host::new();
    let repo = host.start();
    let file = upload_file(&repo, b"bytes");
    let (base, commit) = save_note(&repo, &initial_op(&repo), 1, &file);
    repo.bucket.delete(&wal_key(&to_hex(&base.id))).unwrap();
    drop(repo);

    let repo = host.start();
    let other = upload_file(&repo, b"unrelated");
    save_note(&repo, &base.id, 2, &other);
    drop(repo);

    assert_eq!(
        host.read_after_disk_loss(&commit, "note"),
        Ok(b"bytes".to_vec())
    );
}

/// v0.5.0 accepted objects that no entry can hold. Such a gap must not block
/// other work, and a compaction, which has no such limit, fills it.
#[test]
fn a_gap_too_large_for_an_entry_waits_for_a_compaction() {
    let host = Host::new();
    let repo = host.start();
    let lost = [7; 8 * 1024];
    let (base, commit, _) = publish_with_a_gap(&repo, &lost);
    drop(repo);

    let repo = host.start();
    repo.entry_limit
        .store(4 * 1024, std::sync::atomic::Ordering::Relaxed);
    let other = upload_file(&repo, b"unrelated");
    save_note(&repo, &base.id, 2, &other);
    let commit = to_hex(&commit);
    assert!(host.read_after_disk_loss(&commit, "lost").is_err());

    repo.compact_sync(false).unwrap();
    assert_eq!(
        host.read_after_disk_loss(&commit, "lost"),
        Ok(lost.to_vec())
    );
}

/// Publish an operation that names a commit with the file `lost` only as a
/// predecessor, and remove that file from its entry.
pub(super) fn publish_a_predecessor_with_a_gap(repo: &Repository) -> (Operation, Vec<u8>, Vec<u8>) {
    let lost = upload_file(repo, b"lost");
    let predecessor = upload_commit(repo, 1, None, &[("note", &lost)]);
    let other = upload_file(repo, b"other");
    let current = upload_commit(repo, 2, None, &[("note", &other)]);
    let op = upload_rewrite(repo, &initial_op(repo), &predecessor, &current);
    publish(repo, &op);
    remove_from_entry(repo, &op, &lost);
    (op, predecessor, lost)
}

/// Upload an operation that shows `new` and names `old` as what it replaces.
pub(super) fn upload_rewrite(
    repo: &Repository,
    parent: &[u8],
    old: &[u8],
    new: &[u8],
) -> Operation {
    let view = protos::simple_op_store::View {
        head_ids: vec![new.to_vec()],
        ..Default::default()
    };
    let operation = protos::simple_op_store::Operation {
        view_id: repo.put_view_sync(&view.encode_to_vec()).unwrap(),
        parents: vec![parent.to_vec()],
        metadata: Some(made_now()),
        stores_commit_predecessors: true,
        commit_predecessors: vec![protos::simple_op_store::CommitPredecessors {
            commit_id: new.to_vec(),
            predecessor_ids: vec![old.to_vec()],
        }],
        ..Default::default()
    };
    Operation {
        id: repo.put_operation_sync(&operation.encode_to_vec()).unwrap(),
    }
}

#[test]
fn a_compaction_fills_a_gap_below_a_predecessor() {
    let host = Host::new();
    let repo = host.start();
    let (_, predecessor, _) = publish_a_predecessor_with_a_gap(&repo);
    drop(repo);
    host.start().compact_sync(true).unwrap();
    assert_eq!(
        host.read_after_disk_loss(&to_hex(&predecessor), "note"),
        Ok(b"lost".to_vec())
    );
}

/// A lost and a damaged file do not stop the compaction, and it keeps the rest.
/// A file that cannot be read now is not lost: the compaction must fail.
#[test]
fn a_compaction_keeps_what_is_left_of_a_predecessor() {
    use std::os::unix::fs::PermissionsExt as _;
    let host = Host::new();
    let repo = host.start();
    let names = ["a-lost", "b", "c", "d-broken", "e", "f"];
    let files = names.map(|name| upload_file(&repo, name.as_bytes()));
    let entries: Vec<_> = names
        .iter()
        .zip(&files)
        .map(|(name, id)| (*name, id.as_slice()))
        .collect();
    let old = upload_commit(&repo, 1, None, &entries);
    let kept = upload_file(&repo, b"kept");
    let new = upload_commit(&repo, 1, None, &[("note", &kept)]);
    let op = upload_rewrite(&repo, &initial_op(&repo), &old, &new);
    publish(&repo, &op);
    for file in &files {
        remove_from_entry(&repo, &op, file);
    }
    std::fs::remove_file(local_file(&repo, &files[0])).unwrap();
    damage_file(&repo, &files[3]);
    let unreadable = local_file(&repo, &files[2]);
    drop(repo);
    let set_mode = |mode| {
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    set_mode(0o000);
    let repo = host.start();

    let error = format!("{:#}", repo.compact_sync(true).err().unwrap());

    assert!(error.contains(unreadable.to_str().unwrap()), "{error}");
    set_mode(0o444);
    repo.compact_sync(true).unwrap();
    drop(repo);
    let repo = host.start_on_new_disk().unwrap();
    for (name, file) in names.iter().zip(&files) {
        let data = repo.get_object_sync("file", file).ok();
        let expected = (!["a-lost", "d-broken"].contains(name)).then(|| name.as_bytes().to_vec());
        assert_eq!(data, expected, "{name}");
    }
}

/// An entry of v0.5.0 can have the uploads of another client, and that client
/// refers to them later. A compaction removes the entry, but not the uploads.
#[test]
fn a_compaction_keeps_an_upload_that_no_operation_names() {
    let host = Host::new();
    let repo = host.start();
    let note = upload_file(&repo, b"note");
    let (op, _) = save_note(&repo, &initial_op(&repo), 1, &note);
    let upload = upload_file(&repo, b"upload of another client");
    let key = wal_key(&to_hex(&op.id));
    let mut entry = WalEntry::decode(&repo.bucket.get(&key).unwrap().unwrap()).unwrap();
    let record = jj_tandem_wal::WalRecord {
        kind: RecordKind::File,
        id: upload.clone(),
        data: b"upload of another client".to_vec(),
    };
    entry.records.insert(0, record);
    repo.bucket
        .put_overwrite(&key, &entry.encode().unwrap())
        .unwrap();
    save_note(&repo, &op.id, 2, &note);
    drop(repo);

    host.start_on_new_disk()
        .unwrap()
        .compact_sync(true)
        .unwrap();

    let repo = host.start_on_new_disk().unwrap();
    assert!(!repo.bucket.exists(&key).unwrap());
    assert_eq!(
        repo.get_object_sync("file", &upload).unwrap(),
        b"upload of another client"
    );
}

/// The entries of old operations can be lost while a disk still has them.
#[test]
fn a_compaction_packs_operations_and_views_that_only_the_disk_has() {
    let host = Host::new();
    let repo = host.start();
    let file = upload_file(&repo, b"note");
    let mut head = initial_op(&repo);
    let mut operations = Vec::new();
    for change in 0..8 {
        let (op, _) = save_note(&repo, &head, change, &file);
        head.clone_from(&op.id);
        operations.push(op.id);
    }
    for id in &operations[..7] {
        repo.bucket.delete(&wal_key(&to_hex(id))).unwrap();
    }
    repo.compact_sync(true).unwrap();
    drop(repo);

    let repo = host.start_on_new_disk().unwrap();
    for id in &operations {
        let data = repo.get_operation_sync(id).unwrap();
        let operation = protos::simple_op_store::Operation::decode(&data[..]).unwrap();
        repo.get_view_sync(&operation.view_id).unwrap();
    }
}

/// The checkpoint must not hide that a predecessor is incomplete, or a view
/// could show it later.
#[test]
fn a_gap_below_a_predecessor_is_not_covered_by_a_checkpoint() {
    let host = Host::new();
    let repo = host.start();
    let (op, predecessor, lost) = publish_a_predecessor_with_a_gap(&repo);
    drop(repo);

    let repo = host.start_on_new_disk().unwrap();
    for _ in 0..2 {
        repo.compact_sync(true).unwrap();
        let version = repo.get_heads_sync().unwrap().version;
        let restore = upload_operation(&repo, &op.id, &predecessor);
        let error = publish_at(&repo, &restore, version).err().unwrap();
        let missing = MissingObject {
            kind: "file",
            id: to_hex(&lost),
        };
        assert_eq!(error.downcast_ref(), Some(&missing), "{error:#}");
        // New history, so that the next compaction makes another checkpoint.
        let file = upload_file(&repo, b"more");
        let head = initial_op(&repo);
        save_note(&repo, &head, 3, &file);
    }
}

/// v0.5.0 packed predecessors from their entries, also when an object was not
/// there. The index in its checkpoint knows such a commit all the same.
#[test]
fn a_checkpoint_of_an_old_release_does_not_vouch_for_a_predecessor() {
    for commit_is_lost in [false, true] {
        let host = Host::new();
        let repo = host.start();
        let (op, predecessor, file) = publish_a_predecessor_with_a_gap(&repo);
        let lost = if commit_is_lost { &predecessor } else { &file };
        repo.compact_sync(true).unwrap();
        pack_without(&repo, &[lost]);
        drop(repo);

        let repo = host.start_on_new_disk().unwrap();
        assert!(!repo.catalog.checkpoint().knows_completeness());
        let version = index(&repo).version;
        let restore = upload_operation(&repo, &op.id, &predecessor);
        let error = publish_at(&repo, &restore, version).err();
        let missing = MissingObject {
            kind: if commit_is_lost { "commit" } else { "file" },
            id: to_hex(lost),
        };
        let error = error.expect("the bucket does not have all of this commit");
        assert_eq!(error.downcast_ref(), Some(&missing), "{error:#}");
        assert_eq!(index(&repo).version, version);
    }
}

/// The operation that names the commit is indexed, so jj finds the commit. That
/// says nothing about the bucket.
#[test]
fn a_snapshot_on_a_commit_that_only_this_disk_has_survives_disk_loss() {
    for below_a_view in [false, true] {
        for compacted in [false, true] {
            let host = Host::new();
            let repo = host.start();
            let (op, base, _) = match below_a_view {
                true => publish_with_a_gap(&repo, b"lost"),
                false => publish_a_predecessor_with_a_gap(&repo),
            };
            if compacted {
                repo.compact_sync(true).unwrap();
                pack_without(&repo, &[&base]);
            } else {
                remove_from_entry(&repo, &op, &base);
            }
            drop(repo);

            let repo = host.start();
            let saved =
                snapshot_on(&repo, "agent", Some(&to_hex(&base)), "new", b"promised").unwrap();
            drop(repo);
            assert_eq!(
                host.read_after_disk_loss(&saved, "new"),
                Ok(b"promised".to_vec()),
                "below a view: {below_a_view}, compacted: {compacted}"
            );
        }
    }
}

/// The WAL entry brings the commit back without its file. Only the shard of
/// that commit, which the snapshot wrote, has the rest.
#[test]
fn a_shard_fills_the_gap_of_the_commit_below_a_workspace() {
    let host = Host::new();
    let repo = host.start();
    let (_, base, _) = publish_a_predecessor_with_a_gap(&repo);
    let base = to_hex(&base);
    drop(repo);
    let repo = host.start();
    let saved = snapshot_on(&repo, "agent", Some(&base), "note", b"new").unwrap();
    drop(repo);

    let repo = host.start_on_new_disk().unwrap();
    assert_eq!(read(&repo, &base, "note"), Ok(b"lost".to_vec()));
    let file = upload_file(&repo, b"on top");
    let next = upload_commit(
        &repo,
        5,
        Some(&from_hex(&saved).unwrap()),
        &[("note", &file)],
    );
    let op = upload_operation(&repo, &initial_op(&repo), &next);
    publish(&repo, &op);
    repo.compact_sync(true).unwrap();
}

/// v0.5.0 left a workspace on a commit that no disk has any more. The jj index
/// knows that commit, and a compaction must not take it for a stored one.
#[test]
fn a_lost_base_that_the_index_knows_stops_no_compaction() {
    let host = Host::new();
    let repo = host.start();
    let (_, base, _) = publish_a_predecessor_with_a_gap(&repo);
    let base_hex = to_hex(&base);
    snapshot_on(&repo, "agent", Some(&base_hex), "new", b"lost").unwrap();
    assert!(!host.shard(&base_hex).exists());
    // The entries still have the commit, and a checkpoint of v0.5.0 does not.
    repo.compact_sync(true).unwrap();
    pack_without(&repo, &[&base]);
    drop(repo);

    let repo = host.start_on_new_disk().unwrap();
    let file = upload_file(&repo, b"more");
    let (_, commit) = save_note(&repo, &initial_op(&repo), 3, &file);
    repo.compact_sync(true).unwrap();
    assert!(!repo.needs_background_compaction().unwrap());
    drop(repo);
    assert_eq!(
        host.read_after_disk_loss(&commit, "note"),
        Ok(b"more".to_vec())
    );
}

/// A disk that cannot be read at this moment has lost nothing. The publish that
/// finds it so fails, and a later one fills the gap.
#[test]
fn a_read_error_does_not_make_a_gap_permanent() {
    let host = Host::new();
    let repo = host.start();
    let (op, commit, lost) = publish_with_a_gap(&repo, b"lost");
    let file = local_file(&repo, &lost);
    std::fs::remove_dir_all(repo.repo_dir().join("tandem/nvme-cache")).unwrap();
    drop(repo);
    let set_mode = |mode| set_mode(&file, mode);
    set_mode(0o000);
    let repo = host.start();
    let other = upload_file(&repo, b"unrelated");
    let new = upload_commit(&repo, 2, None, &[("note", &other)]);
    let next = upload_operation(&repo, &op.id, &new);
    let version = index(&repo).version;

    let error = format!("{:#}", publish_at(&repo, &next, version).err().unwrap());

    for part in [&to_hex(&lost), file.to_str().unwrap(), "delete that file"] {
        assert!(error.contains(part), "{error}");
    }
    set_mode(0o444);
    publish(&repo, &next);
    drop(repo);
    assert_eq!(
        host.read_after_disk_loss(&to_hex(&commit), "lost"),
        Ok(b"lost".to_vec())
    );
}

/// Make the local copy of an object an empty file, as a power failure leaves
/// one that was not synced.
pub(super) fn empty_file(repo: &Repository, id: &[u8]) -> std::path::PathBuf {
    let file = local_file(repo, id);
    std::fs::remove_file(&file).unwrap();
    std::fs::write(&file, b"").unwrap();
    std::fs::remove_dir_all(repo.repo_dir().join("tandem/nvme-cache")).unwrap();
    file
}

/// The message says how to go on, and that works.
#[test]
fn the_repair_that_a_damaged_copy_asks_for_works() {
    let host = Host::new();
    let repo = host.start();
    let id = upload_file(&repo, b"bytes");
    let commit = upload_commit(&repo, 1, None, &[("note", &id)]);
    let op = upload_operation(&repo, &initial_op(&repo), &commit);
    let file = empty_file(&repo, &id);
    drop(repo);
    let repo = host.start();
    let version = index(&repo).version;

    let error = publish_at(&repo, &op, version).err().unwrap();

    assert!(error.is::<InvalidRequest>(), "{error:#}");
    let error = format!("{error:#}");
    for part in [&to_hex(&id), file.to_str().unwrap(), "delete that file"] {
        assert!(error.contains(part), "{error}");
    }
    std::fs::remove_file(&file).unwrap();
    upload_file(&repo, b"bytes");
    publish(&repo, &op);
    drop(repo);
    assert_eq!(
        host.read_after_disk_loss(&to_hex(&commit), "note"),
        Ok(b"bytes".to_vec())
    );
}

/// v0.5.0 left one gap below a long history. Every commit above it names it.
#[test]
fn a_snapshot_fills_a_gap_once() {
    let host = Host::new();
    let repo = host.start();
    let (op, mut tip, _) = publish_with_a_gap(&repo, b"lost");
    let mut head = op.id;
    for change in 2..20 {
        let file = upload_file(&repo, &[change]);
        tip = upload_commit(&repo, change, Some(&tip), &[("note", &file)]);
        let op = upload_operation(&repo, &head, &tip);
        publish(&repo, &op);
        head = op.id;
    }
    // The publishes above have already filled it.
    for key in repo.bucket.list_prefix("wal/").unwrap() {
        let mut entry = WalEntry::decode(&repo.bucket.get(&key).unwrap().unwrap()).unwrap();
        entry.records.retain(|record| record.data != b"lost");
        repo.bucket
            .put_overwrite(&key, &entry.encode().unwrap())
            .unwrap();
    }
    drop(repo);

    let repo = host.start();
    let saved = snapshot_on(&repo, "w", Some(&to_hex(&tip)), "w", b"w").unwrap();
    assert_eq!(repo.bucket.list_prefix("shards/").unwrap().len(), 1);
    drop(repo);
    assert_eq!(host.read_after_disk_loss(&saved, "w"), Ok(b"w".to_vec()));
}

/// Only the published parent names the lost file: the save removes it, so the
/// shard of the save does not bring it.
fn save_on_a_gap(repo: &Repository, base: &[u8]) -> anyhow::Result<String> {
    snapshot_on(repo, "w", Some(&to_hex(base)), "lost", b"replaced")
}

/// Another writer moves the index while a save fills the gap below it. The save
/// must not be acknowledged while only this disk has the file of its parent.
#[test]
fn a_save_fills_the_gap_below_it_after_a_lost_race() {
    for races in 0..MAX_PLANS.into() {
        let host = Host::new();
        let repo = host.start();
        let (_, base, _) = publish_with_a_gap(&repo, b"lost");
        drop(repo);
        let faults = Arc::new(FaultPoints::default());
        let repo = host.start_with(faults.clone());

        faults.set_index_cas_conflicts(races);
        let saved = save_on_a_gap(&repo, &base).unwrap();
        drop(repo);

        for (commit, bytes) in [(saved, &b"replaced"[..]), (to_hex(&base), b"lost")] {
            let read = host.read_after_disk_loss(&commit, "lost");
            assert_eq!(read, Ok(bytes.to_vec()), "{races} lost races");
        }
    }
}

#[test]
fn a_save_that_cannot_fill_the_gap_below_it_fails() {
    let host = Host::new();
    let repo = host.start();
    let (_, base, _) = publish_with_a_gap(&repo, b"lost");
    drop(repo);
    let faults = Arc::new(FaultPoints::default());
    let repo = host.start_with(faults.clone());

    faults.set_index_cas_conflicts(MAX_PLANS.into());
    let error = save_on_a_gap(&repo, &base).unwrap_err();

    assert_eq!(error.downcast_ref(), Some(&HostBusy::Overtaken));
    assert!(repo.bucket.list_prefix("workspaces/").unwrap().is_empty());
    save_on_a_gap(&repo, &base).unwrap();
    drop(repo);
    let read = host.read_after_disk_loss(&to_hex(&base), "lost");
    assert_eq!(read, Ok(b"lost".to_vec()));
}

/// The same race with a real second host.
#[test]
fn a_save_fills_the_gap_below_it_while_another_host_publishes() {
    let host = Host::new();
    let repo = host.start();
    let start = initial_op(&repo);
    let (_, base, _) = publish_with_a_gap(&repo, b"lost");
    drop(repo);
    let other = host.start_on_new_disk().unwrap();
    let theirs = upload_file(&other, b"theirs");
    let faults = Arc::new(FaultPoints::default());
    let repo = host.start_with(faults.clone());

    faults.hold_next_wal_write();
    let their_commit = std::thread::scope(|scope| {
        let save = scope.spawn(|| save_on_a_gap(&repo, &base).unwrap());
        faults.wait_for_held_wal_write();
        let (_, commit) = save_note(&other, &start, 7, &theirs);
        faults.release_wal_write();
        save.join().unwrap();
        commit
    });
    drop((repo, other));

    for (commit, path, bytes) in [
        (to_hex(&base), "lost", &b"lost"[..]),
        (their_commit, "note", b"theirs"),
    ] {
        let read = host.read_after_disk_loss(&commit, path);
        assert_eq!(read, Ok(bytes.to_vec()));
    }
}

/// Give the local copy of a file other contents, as a bad disk does. The cache
/// has a second copy, and that one goes away.
pub(super) fn damage_file(repo: &Repository, id: &[u8]) {
    let other = upload_file(repo, b"damaged");
    replace_object(repo, id, &other);
}

pub(super) fn local_file(repo: &Repository, id: &[u8]) -> std::path::PathBuf {
    let hex = to_hex(id);
    let objects = repo.git_backend().unwrap().git_repo_path().join("objects");
    objects.join(&hex[..2]).join(&hex[2..])
}

pub(super) fn set_mode(file: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(file, std::fs::Permissions::from_mode(mode)).unwrap();
}

pub(super) fn replace_object(repo: &Repository, id: &[u8], other: &[u8]) {
    std::fs::remove_file(local_file(repo, id)).unwrap();
    std::fs::copy(local_file(repo, other), local_file(repo, id)).unwrap();
    std::fs::remove_dir_all(repo.repo_dir().join("tandem/nvme-cache")).unwrap();
}

#[test]
fn a_damaged_file_is_not_published() {
    let host = Host::new();
    let repo = host.start();
    let file = upload_file(&repo, b"bytes");
    let commit = upload_commit(&repo, 1, None, &[("note", &file)]);
    let op = upload_operation(&repo, &initial_op(&repo), &commit);
    damage_file(&repo, &file);
    drop(repo);

    let repo = host.start();
    let before = index(&repo);
    let error = publish_at(&repo, &op, before.version).err().unwrap();
    assert!(error.is::<InvalidRequest>(), "{error:#}");
    let message = format!("{error:#}");
    for part in [
        local_file(&repo, &file).to_str().unwrap(),
        "delete that file",
    ] {
        assert!(message.contains(part), "{message}");
    }
    assert_eq!(index(&repo), before);
}

/// A damaged copy cannot fill a gap. It is a loss like any other, and does not
/// stop the opening, other work or a compaction.
#[test]
fn a_gap_with_a_damaged_local_copy_does_not_stop_other_work() {
    let damages: [fn(&Repository, &[u8]); 2] = [
        |repo, id| {
            damage_file(repo, id);
        },
        |repo, id| {
            empty_file(repo, id);
        },
    ];
    for damage in damages {
        let host = Host::new();
        let repo = host.start();
        let (op, _, lost) = publish_a_predecessor_with_a_gap(&repo);
        damage(&repo, &lost);
        drop(repo);

        let repo = host.start();
        let file = upload_file(&repo, b"more");
        let (_, commit) = save_note(&repo, &op.id, 3, &file);
        repo.compact_sync(true).unwrap();
        assert_eq!(
            host.read_after_disk_loss(&commit, "note"),
            Ok(b"more".to_vec())
        );
    }
}

/// Like `a_checkpoint_with_two_heads_indexes_a_lost_commit_for_both` in
/// `interleavings`, but the client starts from two operations that are no longer heads.
#[test]
fn a_client_may_merge_two_operations_below_the_checkpoint() {
    let host = Host::new();
    let repo = host.start();
    let initial = initial_op(&repo);
    let file = upload_file(&repo, b"old");
    let lost = upload_commit(&repo, 1, None, &[("note", &file)]);
    let shown = upload_commit(&repo, 2, None, &[("note", &file)]);
    let first = upload_rewrite(&repo, &initial, &lost, &shown);
    publish(&repo, &first);
    let file = upload_file(&repo, b"second");
    let (second, _) = save_note(&repo, &initial, 3, &file);
    repo.compact_sync(true).unwrap();
    pack_without(&repo, &[&lost]);
    assert!(!index(&repo).op_heads.contains(&to_hex(&second.id)));
    drop(repo);

    let repo = host.start_on_new_disk().unwrap();
    assert!(repo.get_object_sync("commit", &lost).is_err());
    let file = upload_file(&repo, b"merge");
    let commit = upload_commit(&repo, 4, None, &[("note", &file)]);
    let merge = upload_merge(&repo, &[&second.id, &first.id], &commit);
    publish(&repo, &merge);
    let after = host.start_on_new_disk().unwrap();
    assert_eq!(
        read(&after, &to_hex(&commit), "note"),
        Ok(b"merge".to_vec())
    );
}

/// Without its index, the bucket does not say which heads it had.
#[test]
fn an_open_reports_that_the_index_is_lost() {
    for compact in [false, true] {
        let host = Host::new();
        let repo = host.start();
        assert_eq!(lost_objects(&repo), 0, "a new repository has no index yet");
        save_note(&repo, &initial_op(&repo), 1, &upload_file(&repo, b"note"));
        if compact {
            repo.compact_sync(false).unwrap();
        }
        repo.bucket.delete(INDEX_KEY).unwrap();
        drop(repo);

        assert_eq!(lost_objects(&host.start()), 1, "compact: {compact}");
    }
}
