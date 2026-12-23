//! A publish that fails leaves nothing behind, and nothing that a client
//! uploaded is lost or can block the repository.

use super::{files, land_request, noise, write, Bucket, TestRepo, ADMIN};
use jj_lib::object_id::ObjectId as _;
use jj_tandem_wal as wal;

const LIMIT: usize = 64 * 1024;

fn limited_repo(bucket: &Bucket) -> TestRepo {
    let repo = bucket.open();
    repo.limit_staging(LIMIT);
    repo
}

/// More than one WAL entry may carry. The large files go first and many tiny
/// ones last, so a buffer that keeps what did fit has no room left even for a
/// one-byte change.
fn oversized_commit(repo: &TestRepo) -> String {
    let large = (0..5).map(|index| write(&format!("a-{index}"), &noise(index, 10 * 1024)));
    let tiny = (0..500).map(|index| write(&format!("b-{index:03}"), &noise(10 + index, 20)));
    repo.commit(&[], "too large", large.chain(tiny).collect())
}

/// The bytes of a small change and an unrelated upload both still get in.
fn assert_accepts_work(repo: &TestRepo) {
    let small = repo.commit(&[], "small", vec![write("small.txt", b"x")]);
    repo.land(&small);
    assert_eq!(repo.files("main"), files([("small.txt", b"x")]));
    repo.put_object_sync("file", &noise(1000, LIMIT / 2))
        .unwrap();
}

#[test]
fn a_land_that_is_too_large_does_not_block_later_work() {
    let bucket = Bucket::new();
    let repo = limited_repo(&bucket);
    let big = oversized_commit(&repo);
    let error = repo.try_land(&big).unwrap_err();
    assert!(error.to_string().contains("smaller parts"), "{error:#}");
    assert_eq!(repo.bookmark("main"), None);
    assert_eq!(repo.budget.used(), 0);
    assert_accepts_work(&repo);
}

#[test]
fn a_bookmark_move_that_is_too_large_does_not_block_later_work() {
    let bucket = Bucket::new();
    let repo = limited_repo(&bucket);
    let big = oversized_commit(&repo);
    repo.set_bookmark_sync("big", &big, &ADMIN).unwrap_err();
    assert_eq!(repo.bookmark("big"), None);
    assert_eq!(repo.budget.used(), 0);
    assert_accepts_work(&repo);
}

/// The two limits are the same: an intent may use all of a WAL entry, however
/// much of the upload buffer is in use.
#[test]
fn a_full_upload_buffer_does_not_refuse_a_land() {
    let bucket = Bucket::new();
    let repo = limited_repo(&bucket);
    repo.put_object_sync("file", &noise(1, LIMIT - 100))
        .unwrap();
    let bytes = noise(2, LIMIT - 1024);
    let commit = repo.commit(&[], "large", vec![write("large", &bytes)]);
    repo.land(&commit);
    assert_eq!(repo.files("main"), files([("large", &bytes)]));
}

#[test]
fn every_failed_publish_leaves_uploads_staged_and_nothing_else() {
    let bucket = Bucket::new();
    let repo = limited_repo(&bucket);
    let upload = noise(1, 500);
    let (upload_id, _) = repo.put_object_sync("file", &upload).unwrap();
    let commit = repo.commit(&[], "change", vec![write("file", &noise(2, 700))]);
    let version = repo.get_heads_sync().unwrap().version;

    repo.faults.fail_wal_writes(1);
    repo.try_land(&commit).unwrap_err();
    assert_eq!(repo.budget.used(), upload.len(), "after a WAL failure");
    repo.faults.fail_index_writes(1);
    repo.try_land(&commit).unwrap_err();
    assert_eq!(repo.budget.used(), upload.len(), "after an index failure");
    repo.faults.set_index_cas_conflicts(1);
    let error = repo.try_land(&commit).unwrap_err();
    assert!(error.to_string().contains("retry"), "{error:#}");
    assert_eq!(repo.budget.used(), upload.len(), "after an index conflict");
    repo.faults.fail_wal_writes(1);
    repo.set_bookmark_sync("b", &commit, &ADMIN).unwrap_err();
    assert_eq!(repo.budget.used(), upload.len(), "after a bookmark failure");

    assert_eq!(repo.get_heads_sync().unwrap().version, version);
    assert_eq!(repo.bookmark("main"), None);
    assert_eq!(repo.bookmark("b"), None);

    repo.land(&commit);
    assert_eq!(repo.budget.used(), upload.len(), "a land takes no upload");
    repo.publish_as_client(&repo.load_head_repo().unwrap(), |_| {});
    assert_eq!(repo.budget.used(), 0);
    drop(repo);
    let cold = bucket.open();
    assert_eq!(cold.files("main"), files([("file", &noise(2, 700))]));
    assert_eq!(cold.get_object_sync("file", &upload_id).unwrap(), upload);
}

#[test]
fn a_batch_gives_its_budget_back_when_its_owner_panics() {
    let bucket = Bucket::new();
    let repo = limited_repo(&bucket);
    let commit = repo.commit(&[], "change", vec![write("file", &noise(2, 700))]);
    let commit = repo.resolve_rev_to_commit(&commit).unwrap();
    let head_repo = repo.load_head_repo().unwrap();
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _batch = repo.stage_commits(&commit, &head_repo).unwrap();
        assert!(repo.budget.used() > 700, "the batch must be charged");
        panic!("publish stops here");
    }))
    .unwrap_err();
    assert_eq!(repo.budget.used(), 0);
    assert_accepts_work(&repo);
}

#[test]
fn a_land_is_refused_while_the_host_has_no_room_for_it() {
    let bucket = Bucket::new();
    let repo = limited_repo(&bucket);
    let commit = repo.commit(&[], "change", vec![write("small.txt", b"x")]);
    let version = repo.get_heads_sync().unwrap().version;
    let host_limit = crate::bucket::HOST_STAGING_MAX_BYTES;
    repo.budget.reserve(host_limit).unwrap();
    let error = repo.try_land(&commit).unwrap_err();
    assert!(
        format!("{error:#}").contains("host is holding"),
        "{error:#}"
    );
    assert_eq!(repo.get_heads_sync().unwrap().version, version);
    assert_eq!(repo.budget.used(), host_limit);
    repo.budget.release(host_limit);
    assert_accepts_work(&repo);
}

#[test]
fn a_file_and_a_symlink_with_the_same_id_are_both_published() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let mut link = write("link", b"");
    link.action = jj_tandem_protocol::forge::FileChangeAction::Symlink;
    link.content_base64 = None;
    link.symlink_target = Some("same".to_string());
    let commit = repo.commit(&[], "both", vec![write("file", b"same"), link]);
    let commit = repo.resolve_rev_to_commit(&commit).unwrap();
    let batch = repo
        .stage_commits(&commit, &repo.load_head_repo().unwrap())
        .unwrap();
    let kinds: Vec<_> = batch.records().iter().map(|record| record.kind).collect();
    assert_eq!(kinds.len(), 4);
    assert!(kinds.contains(&wal::RecordKind::File));
    assert!(kinds.contains(&wal::RecordKind::Symlink));
}

#[test]
fn a_wal_entry_written_twice_is_accepted_only_if_it_is_the_same() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let tx = repo.load_head_repo().unwrap().start_transaction();
    let op = pollster::block_on(tx.write("retried")).unwrap();
    let op_hex = op.operation().id().hex();
    let blob = |bytes: &[u8]| {
        let (id, data) = repo.write_object_sync("file", bytes).unwrap();
        vec![wal::WalRecord {
            kind: wal::RecordKind::File,
            id,
            data,
        }]
    };
    repo.write_batch_wal_entry(&op_hex, blob(b"one")).unwrap();
    repo.write_batch_wal_entry(&op_hex, blob(b"one")).unwrap();
    let error = repo
        .write_batch_wal_entry(&op_hex, blob(b"two"))
        .unwrap_err();
    assert!(error.to_string().contains("different WAL entry"), "{error}");
}

#[test]
fn a_client_upload_during_a_land_stays_staged() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let commit = repo.commit(&[], "change", vec![write("file", b"landed")]);
    repo.faults.hold_next_wal_write();
    std::thread::scope(|scope| {
        let land = scope.spawn(|| repo.land_sync(land_request(&commit), &ADMIN).unwrap());
        repo.faults.wait_for_held_wal_write();
        repo.put_object_sync("file", b"uploaded").unwrap();
        repo.faults.release_wal_write();
        land.join().unwrap();
    });
    assert_eq!(repo.budget.used(), b"uploaded".len());
    assert_eq!(repo.files("main"), files([("file", b"landed")]));
}

#[test]
fn an_intent_stages_nothing_below_a_published_commit() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let base = repo.commit(&[], "base", vec![write("old", b"old")]);
    repo.land(&base);
    let commit = repo.commit(&[&base], "new", vec![write("new", b"new")]);
    let commit = repo.resolve_rev_to_commit(&commit).unwrap();
    let batch = repo
        .stage_commits(&commit, &repo.load_head_repo().unwrap())
        .unwrap();
    let commits: Vec<_> = batch
        .records()
        .iter()
        .filter(|record| record.kind == wal::RecordKind::Commit)
        .map(|record| record.id.clone())
        .collect();
    assert_eq!(commits, [commit.id().to_bytes()]);
}

#[test]
fn a_batch_may_use_its_limit_to_the_last_byte() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let commit = repo.commit(&[], "change", vec![write("file", &noise(1, 700))]);
    let commit = repo.resolve_rev_to_commit(&commit).unwrap();
    let head_repo = repo.load_head_repo().unwrap();
    let stage = || repo.stage_commits(&commit, &head_repo);
    let records = stage().unwrap().records().to_vec();
    // Kind byte and two lengths frame each record.
    let size = records.iter().map(|r| 9 + r.id.len() + r.data.len()).sum();
    repo.limit_staging(size);
    stage().unwrap();
    repo.limit_staging(size - 1);
    assert!(stage().is_err());
}

#[test]
fn an_upload_during_an_index_conflict_survives_the_failed_land() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let commit = repo.commit(&[], "change", vec![write("file", b"landed")]);
    let upload = b"uploaded during the conflict";
    repo.faults
        .stage_object_on_index_conflict(Some(upload.to_vec()));
    repo.faults.set_index_cas_conflicts(1);
    repo.try_land(&commit).unwrap_err();
    assert_eq!(repo.budget.used(), upload.len());
    repo.land(&commit);
    repo.publish_as_client(&repo.load_head_repo().unwrap(), |_| {});
    let (id, _) = repo.write_object_sync("file", upload).unwrap();
    drop(repo);
    let cold = bucket.open();
    assert_eq!(cold.get_object_sync("file", &id).unwrap(), upload);
    assert_eq!(cold.files("main"), files([("file", b"landed")]));
}
