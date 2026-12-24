//! One host among others: what it does when another one wrote to the bucket, and
//! what it says when it cannot follow.

use super::*;
use crate::lane::MAX_PLANS;
use crate::Lag;

#[test]
fn a_host_follows_a_compaction_of_another_host() {
    let host = Host::new();
    let repo = host.start();
    let parent = initial_op(&repo);
    let other = host.start_on_new_disk().unwrap();
    let file = upload_file(&other, b"two");
    let (a, _) = save_note(&other, &parent, 1, &file);
    let (_, rev) = save_note(&other, &a.id, 2, &file);
    other.compact_sync(true).unwrap();
    drop(other);
    let mine = upload_file(&repo, b"mine");
    let commit = upload_commit(&repo, 3, None, &[("note", &mine)]);
    let op = upload_operation(&repo, &parent, &commit);
    let _ = publish_at(&repo, &op, 0);
    repo.catch_up().unwrap();
    assert_eq!(read(&repo, &rev, "note"), Ok(b"two".to_vec()));
}

/// Another host publishes before each index write of this one. The client gets
/// the refusal that it repeats on its own, and the repeat loses nothing.
#[test]
fn a_publish_that_is_overtaken_each_time_is_a_conflict() {
    let host = Host::new();
    let faults = Arc::new(FaultPoints::default());
    let repo = host.start_with(faults.clone());
    let other = host.start_on_new_disk().unwrap();
    let start = initial_op(&repo);
    let commit = upload_commit(&repo, 1, None, &[("note", &upload_file(&repo, b"mine"))]);
    let op = upload_operation(&repo, &start, &commit);
    let theirs = upload_file(&other, b"theirs");

    // A merge of the heads would be a second WAL write of the same plan, and the
    // gate must hold each plan once.
    faults.fail_reconciles(MAX_PLANS.into());
    let mut revs = vec![(to_hex(&commit), b"mine".to_vec())];
    let refused = std::thread::scope(|scope| {
        faults.hold_next_wal_write();
        let publish = scope.spawn(|| publish_at(&repo, &op, 0).unwrap());
        for turn in 1..=MAX_PLANS as u8 {
            faults.wait_for_held_wal_write();
            other.catch_up().unwrap();
            let (_, rev) = save_note(&other, &start, 1 + turn, &theirs);
            revs.push((rev, b"theirs".to_vec()));
            if turn < MAX_PLANS as u8 {
                faults.release_wal_write_and_hold_next();
            } else {
                faults.release_wal_write();
            }
        }
        publish.join().unwrap()
    });
    assert!(!refused.ok);
    assert_eq!(refused.version, index(&repo).version);

    faults.fail_reconciles(0);
    assert!(publish_at(&repo, &op, refused.version).unwrap().ok);
    let cold = host.start_on_new_disk().unwrap();
    for (rev, bytes) in revs {
        assert_eq!(read(&cold, &rev, "note"), Ok(bytes));
    }
}

/// A host in step does not see by itself that another one moved the index.
#[test]
fn a_compaction_follows_the_index_of_another_host_first() {
    let host = Host::new();
    let repo = host.start();
    let other = host.start_on_new_disk().unwrap();
    let file = upload_file(&other, b"two");
    let (_, rev) = save_note(&other, &initial_op(&other), 1, &file);
    for compacted_there in [false, true] {
        if compacted_there {
            save_note(&other, &initial_op(&other), 2, &file);
            other.compact_sync(true).unwrap();
        }
        repo.compact_sync(true).unwrap();
        assert_eq!(repo.lag(), None);
        assert_eq!(repo.get_heads_sync().unwrap().heads, index(&other).op_heads);
        assert_eq!(read(&repo, &rev, "note"), Ok(b"two".to_vec()));
        assert_eq!(host.read_after_disk_loss(&rev, "note"), Ok(b"two".to_vec()));
    }
}

/// A compaction does not move the index, so only the manifest tells of it. The
/// next compaction must keep the segments that the other host wrote.
#[test]
fn a_compaction_builds_on_the_checkpoint_of_another_host() {
    let host = Host::new();
    let repo = host.start();
    let file = upload_file(&repo, b"two");
    let (_, rev) = save_note(&repo, &initial_op(&repo), 1, &file);
    let other = host.start_on_new_disk().unwrap();
    let theirs = other.compact_sync(true).unwrap();

    let mine = repo.compact_sync(true).unwrap();

    assert_eq!(mine.packed_objects, 0);
    assert_eq!(mine.live_segments, theirs.live_segments);
    assert_eq!(host.read_after_disk_loss(&rev, "note"), Ok(b"two".to_vec()));
}

#[test]
fn a_lost_index_race_wakes_the_watchers() {
    let host = Host::new();
    let repo = host.start();
    let mut watch = repo.subscribe_heads();
    let parent = initial_op(&repo);
    let other = host.start_on_new_disk().unwrap();
    let file = upload_file(&other, b"two");
    save_note(&other, &parent, 1, &file);
    drop(other);
    let mine = upload_file(&repo, b"mine");
    let commit = upload_commit(&repo, 3, None, &[("note", &mine)]);
    let op = upload_operation(&repo, &parent, &commit);
    let answer = publish_at(&repo, &op, 0).unwrap();
    assert!(answer.ok, "the lane plans it again on the new heads");
    assert_eq!((answer.version, answer.heads.len()), (2, 1));
    assert_eq!([watch.try_recv(), watch.try_recv()], [Ok(1), Ok(2)]);
}

/// A restore of an old bucket copy, for example. The host knows the version from
/// its own index write, also when the local apply failed.
#[test]
fn an_index_that_went_back_is_never_followed() {
    let host = Host::new();
    let faults = Arc::new(FaultPoints::default());
    let repo = host.start_with(faults.clone());
    let previous = repo.bucket.get(INDEX_KEY).unwrap().unwrap();
    let parent = initial_op(&repo);
    let file = upload_file(&repo, b"promised");
    let commit = upload_commit(&repo, 1, None, &[("note", &file)]);
    let op = upload_operation(&repo, &parent, &commit);
    faults.fail_at(Some(CrashWindow::AfterIndexWrite));
    assert!(publish_at(&repo, &op, 0).is_err());
    assert_eq!(index(&repo).version, 1);
    repo.bucket.put_overwrite(INDEX_KEY, &previous).unwrap();

    let error = format!("{:#}", repo.catch_up().unwrap_err());

    assert!(error.contains("went back from version 1 to 0"), "{error}");
    assert_eq!(repo.lag(), Some(Lag::Blocked));
    let commit = upload_commit(&repo, 2, None, &[("note", &file)]);
    let op = upload_operation(&repo, &parent, &commit);
    assert!(publish_at(&repo, &op, 0).is_err());
    assert_eq!(repo.bucket.get(INDEX_KEY).unwrap().unwrap(), previous);
}

#[test]
fn a_panic_in_a_publish_stays_visible() {
    let host = Host::new();
    let repo = host.start();
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = repo.begin_publish("panics").unwrap();
        panic!("expected by the test");
    }));
    assert!(repo.begin_publish("next").is_err());
    assert_eq!(repo.lag(), Some(Lag::Poisoned));
    assert!(repo.catch_up().is_err());
}

#[test]
fn a_reader_does_not_hide_a_blocked_repository() {
    let host = Host::new();
    let faults = Arc::new(FaultPoints::default());
    let repo = host.start_with(faults.clone());
    let file = upload_file(&repo, b"promised");
    let commit = upload_commit(&repo, 1, None, &[("note", &file)]);
    let op = upload_operation(&repo, &initial_op(&repo), &commit);
    faults.fail_at(Some(CrashWindow::AfterIndexWrite));
    assert!(publish_at(&repo, &op, 0).is_err());
    repo.bucket.delete(&wal_key(&to_hex(&op.id))).unwrap();
    assert!(repo.catch_up().is_err());
    let _reader = repo.acquire_lock("get_heads").unwrap();
    assert!(repo.catch_up().is_err());
    assert_eq!(repo.lag(), Some(Lag::Blocked));
}

/// A host that was away reads the entries that it does not have, and no others.
#[test]
fn a_host_reads_only_the_entries_that_it_does_not_have() {
    let host = Host::new();
    let away = host.start();
    let file = upload_file(&away, b"bytes");
    let (first, _) = save_note(&away, &initial_op(&away), 1, &file);
    let (second, _) = save_note(&away, &first.id, 2, &file);
    let operations = away.op_store_path.join("operations");
    drop(away);
    let other = host.start_on_new_disk().unwrap();
    let (third, commit) = save_note(&other, &second.id, 3, &upload_file(&other, b"new"));
    let key = wal_key(&to_hex(&first.id));
    let entry = other.bucket.get(&key).unwrap().unwrap();

    // Without the old entry the host can follow only if it does not read it.
    other.bucket.delete(&key).unwrap();
    let back = host.start();
    assert_eq!(initial_op(&back), third.id);
    assert_eq!(read(&back, &commit, "note"), Ok(b"new".to_vec()));
    drop(back);

    // A head that the disk lost says nothing about what is below it.
    other.bucket.put_overwrite(&key, &entry).unwrap();
    let (fourth, _) = save_note(&other, &third.id, 4, &upload_file(&other, b"newer"));
    std::fs::remove_file(operations.join(to_hex(&third.id))).unwrap();
    let back = host.start();
    assert_eq!(initial_op(&back), fourth.id);
    assert!(operations.join(to_hex(&third.id)).exists());
}
