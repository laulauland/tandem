//! After the bucket commits a publish, the local heads can fail to follow.
//! Whatever step fails, no later publish starts from the old local heads.

use super::heads::set_bookmark;
use super::*;
use crate::settle::HeadChange;
use crate::{CrashWindow, HostBusy, Lag, UpdateResult};
use jj_lib::object_id::ObjectId as _;
use jj_tandem_wal::{IndexObject, INDEX_KEY};

#[test]
fn a_descendant_that_a_merge_rebased_can_be_landed() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let a = repo.commit(&[], "a", vec![write("a", b"a")]);
    repo.land(&a);
    let base = repo.load_head_repo().unwrap();
    let parent = repo.commit_by_hex(&a).unwrap();
    let child_id = repo.commit(&[&a], "child", vec![write("c", b"c")]);
    let child = repo.commit_by_hex(&child_id).unwrap();
    repo.faults.fail_reconciles(1);
    repo.publish_as_client(&base, |tx| {
        let rewrite = pollster::block_on(async {
            let rewrite = tx
                .rewrite_commit(&parent)
                .await
                .set_description("a amended")
                .write()
                .await
                .unwrap();
            tx.rebase_descendants().await.unwrap();
            rewrite
        });
        let data = repo
            .get_object_sync("commit", rewrite.id().as_bytes())
            .unwrap();
        repo.put_object_sync("commit", &data).unwrap();
    });
    repo.publish_as_client(&base, |tx| set_bookmark(tx, "child", &child));
    assert_eq!(repo.get_heads_sync().unwrap().heads.len(), 2);
    let rebased = repo.bookmark("child").unwrap();
    assert_ne!(rebased, child_id);
    assert_eq!(repo.files("child"), files([("a", b"a"), ("c", b"c")]));
    assert_eq!(repo.land("child").landed_commit_id, rebased);
    assert_eq!(repo.bookmark("main").unwrap(), rebased);
    drop(repo);
    let cold = bucket.open();
    cold.commit_by_hex(&rebased).unwrap();
    assert_eq!(cold.files("main"), files([("a", b"a"), ("c", b"c")]));
}

#[test]
fn a_land_survives_a_disk_that_fails_after_the_commit() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let first = repo.commit(&[], "first", vec![write("a", b"first")]);
    let second = repo.commit(&[], "second", vec![write("b", b"second")]);
    let heads = repo.repo_dir.join("op_heads/heads");
    let hidden = heads.with_file_name("offline");
    assert!(heads.is_dir());
    repo.faults.hold_next_wal_write();
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| repo.try_land(&first));
        repo.faults.wait_for_held_wal_write();
        std::fs::rename(&heads, &hidden).unwrap();
        repo.faults.release_wal_write();
        let err = writer.join().unwrap().unwrap_err();
        std::fs::rename(&hidden, &heads).unwrap();
        assert!(
            err.to_string()
                .contains("the bucket has committed operation"),
            "{err:#}"
        );
    });
    let cold = bucket.open();
    assert_eq!(cold.files("main"), files([("a", b"first")]));
    drop(cold);
    repo.land(&second);
    drop(repo);
    assert_eq!(
        bucket.open().files("main"),
        files([("a", b"first"), ("b", b"second")])
    );
}

/// Ways for a publish to fail while the server goes on.
#[derive(Clone, Copy, Debug)]
enum Failure {
    At(CrashWindow),
    WalWrite,
    IndexWrite,
    IndexReply,
}

impl Failure {
    fn all() -> Vec<Self> {
        let windows = CrashWindow::ALL.map(Self::At);
        [
            &windows[..],
            &[Self::WalWrite, Self::IndexWrite, Self::IndexReply],
        ]
        .concat()
    }

    fn arm(self, faults: &FaultPoints) {
        match self {
            Self::At(window) => faults.fail_at(Some(window)),
            Self::WalWrite => faults.fail_wal_writes(1),
            // All attempts of the lane.
            Self::IndexWrite => faults.fail_index_writes(3),
            Self::IndexReply => faults.lose_index_reply(1),
        }
    }

    /// Whether the lane finds out by itself that the publish is committed.
    fn is_absorbed(self) -> bool {
        matches!(self, Self::IndexReply)
    }

    /// Whether the bucket has the publish that failed this way.
    fn is_committed(self) -> bool {
        match self {
            Self::At(window) => window >= CrashWindow::AfterIndexWrite,
            Self::WalWrite | Self::IndexWrite => false,
            Self::IndexReply => true,
        }
    }
}

/// Each kind of publish that moves a bookmark to a commit.
#[derive(Clone, Copy, Debug)]
enum Publisher {
    Land,
    Bookmark,
    Client,
}

const PUBLISHERS: [Publisher; 3] = [Publisher::Land, Publisher::Bookmark, Publisher::Client];

impl Publisher {
    fn publish(self, repo: &TestRepo, bookmark: &str, commit: &str) -> anyhow::Result<()> {
        match self {
            Self::Land => {
                let request = LandRequest {
                    target_bookmark: Some(bookmark.to_string()),
                    ..land_request(commit)
                };
                repo.land_sync(request, &ADMIN).map(drop)
            }
            Self::Bookmark => repo.set_bookmark_sync(bookmark, commit, &ADMIN),
            Self::Client => {
                let version = repo.get_heads_sync()?.version;
                let base = repo.load_head_repo()?;
                publish_on(repo, &base, version, bookmark, commit).map(|result| {
                    assert!(result.ok);
                })
            }
        }
    }
}

fn publish_on(
    repo: &TestRepo,
    base: &Arc<ReadonlyRepo>,
    version: u64,
    bookmark: &str,
    commit: &str,
) -> anyhow::Result<UpdateResult> {
    let commit = repo.resolve_rev_to_commit(commit)?;
    let mut tx = base.start_transaction();
    set_bookmark(tx.repo_mut(), bookmark, &commit);
    let operation = pollster::block_on(tx.write("client"))
        .unwrap()
        .leave_unpublished();
    let id = operation.operation().id().to_bytes();
    repo.update_op_heads_sync(id, version, None, &ADMIN)
}

fn index_bytes(repo: &TestRepo) -> Vec<u8> {
    repo.bucket.get(INDEX_KEY).unwrap().unwrap()
}

/// The local heads and version are the ones in the bucket.
#[track_caller]
fn assert_in_step(repo: &TestRepo) {
    let index = IndexObject::decode(&index_bytes(repo)).unwrap();
    let heads = repo.get_heads_sync().unwrap();
    assert_eq!(
        (heads.version, heads.heads),
        (index.version, index.op_heads)
    );
    assert!(repo.lag().is_none());
}

#[test]
fn no_failure_makes_a_later_publish_drop_the_failed_one() {
    for failure in Failure::all() {
        for publisher in PUBLISHERS {
            for restart in [false, true] {
                let case = format!("{failure:?}, {publisher:?}, restart: {restart}");
                let bucket = Bucket::new();
                let mut repo = bucket.open();
                let [first, second] = ["first", "second"]
                    .map(|name| repo.commit(&[], name, vec![write(name, name.as_bytes())]));

                failure.arm(&repo.faults);
                let result = publisher.publish(&repo, "first", &first);
                assert_eq!(result.is_ok(), failure.is_absorbed(), "{case}: {result:?}");
                if restart {
                    drop(repo);
                    repo = bucket.reopen();
                    assert_in_step(&repo);
                }
                // Another kind of publish comes next, and works at once.
                let next = PUBLISHERS[(publisher as usize + 1) % PUBLISHERS.len()];
                if matches!(next, Publisher::Client) {
                    repo.catch_up().unwrap();
                }
                next.publish(&repo, "second", &second).expect(&case);
                assert_in_step(&repo);
                drop(repo);

                let cold = bucket.open();
                let expected = failure.is_committed().then_some(first);
                assert_eq!(cold.bookmark("first"), expected, "{case}");
                if expected.is_some() {
                    assert_eq!(cold.files("first"), files([("first", b"first")]), "{case}");
                }
                let content = files([("second", &b"second"[..])]);
                assert_eq!(cold.files("second"), content, "{case}");
            }
        }
    }
}

#[test]
fn a_client_that_read_the_old_heads_publishes_beside_the_committed_ones() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let [a, b] = ["a", "b"].map(|name| repo.commit(&[], name, vec![write(name, b"x")]));
    repo.faults.fail_at(Some(CrashWindow::AfterIndexWrite));
    repo.set_bookmark_sync("a", &a, &ADMIN).unwrap_err();

    let version = repo.get_heads_sync().unwrap().version;
    let base = repo.load_head_repo().unwrap();
    let answer = publish_on(&repo, &base, version, "b", &b).unwrap();
    assert!(answer.ok);
    assert_eq!((answer.version, answer.heads.len()), (version + 2, 1));
    assert_in_step(&repo);
    drop(repo);
    let cold = bucket.open();
    assert_eq!((cold.bookmark("a"), cold.bookmark("b")), (Some(a), Some(b)));
}

/// v0.5.0 merged two committed heads here, and stopped before the index named
/// the merge. The next start finds both heads in the index beside their merge.
#[test]
fn heads_that_are_merged_here_do_not_come_back_from_the_bucket() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let ids = ["a", "b"].map(|name| repo.commit(&[], name, vec![write(name, name.as_bytes())]));
    repo.set_bookmark_sync("base", &ids[0], &ADMIN).unwrap();
    let base = repo.load_head_repo().unwrap();
    repo.faults.fail_reconciles(1);
    for (name, id) in ["a", "b"].into_iter().zip(&ids) {
        let commit = repo.commit_by_hex(id).unwrap();
        repo.publish_as_client(&base, |tx| set_bookmark(tx, name, &commit));
    }
    let divergent = repo.get_heads_sync().unwrap();
    assert_eq!(divergent.heads.len(), 2);
    let heads = repo.op_head_ids().unwrap();
    let merged = repo.settle_heads(&HeadChange {
        before: &heads,
        after: &heads,
        arriving: &[],
    });
    let merged: Vec<_> = merged.iter().map(|head| head.hex()).collect();
    assert_eq!(merged.len(), 1);
    repo.set_op_heads_exact(&merged).unwrap();
    drop(repo);

    let repo = bucket.reopen();
    assert_eq!(repo.read_jj_op_heads().unwrap(), merged);
    repo.set_bookmark_sync("c", &ids[0], &ADMIN).unwrap();
    assert_in_step(&repo);
    drop(repo);
    let cold = bucket.open();
    assert_eq!(["a", "b"].map(|name| cold.bookmark(name)), ids.map(Some));
    assert_eq!(cold.files("b"), files([("b", b"b")]));
}

#[test]
fn the_same_land_again_finds_that_it_was_committed() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let commit = repo.commit(&[], "a", vec![write("a", b"a")]);
    repo.faults.fail_at(Some(CrashWindow::AfterIndexWrite));
    let error = repo.try_land(&commit).unwrap_err();
    assert!(error.to_string().contains("the bucket has committed"));
    let index = index_bytes(&repo);
    assert_eq!(repo.land(&commit).landed_commit_id, commit);
    assert_eq!(index_bytes(&repo), index, "nothing was left to publish");
    assert_in_step(&repo);
}

#[test]
fn a_host_that_cannot_follow_takes_no_writes_and_says_so() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let base = repo.commit(&[], "base", vec![write("base", b"base")]);
    repo.land(&base);
    let first = repo.commit(&[&base], "first", vec![write("a", b"first")]);
    let second = repo.commit(&[&base], "second", vec![write("b", b"second")]);
    repo.faults.fail_at(Some(CrashWindow::AfterIndexWrite));
    repo.try_land(&first).unwrap_err();

    let index = index_bytes(&repo);
    let head = &IndexObject::decode(&index).unwrap().op_heads[0];
    let key = jj_tandem_wal::wal_key(head);
    let entry = repo.bucket.get(&key).unwrap().unwrap();
    repo.bucket.delete(&key).unwrap();

    for attempt in 0..2 {
        let mut refusals: Vec<anyhow::Error> = PUBLISHERS
            .iter()
            .filter_map(|publisher| publisher.publish(&repo, "second", &second).err())
            .collect();
        refusals.extend(repo.delete_bookmark_sync("main", &ADMIN).err());
        refusals.extend(repo.compact_sync(true).err());
        assert_eq!(refusals.len(), 5, "attempt {attempt}");
        for refusal in refusals {
            assert!(refusal.is::<HostBusy>(), "{refusal:#}");
        }
        repo.catch_up().unwrap_err();
        assert_eq!(repo.lag(), Some(Lag::Blocked));
    }
    assert_eq!(index_bytes(&repo), index);
    assert_eq!(
        repo.files("main"),
        files([("base", b"base")]),
        "reads go on"
    );

    let mut events = repo.subscribe_heads();
    repo.bucket.put_immutable(&key, &entry).unwrap();
    repo.catch_up().unwrap();
    assert_in_step(&repo);
    assert_eq!(
        events.try_recv().unwrap(),
        repo.get_heads_sync().unwrap().version
    );
    repo.catch_up().unwrap();
    assert!(events.try_recv().is_err(), "nothing was left to follow");
    repo.land(&second);
    drop(repo);
    let expected: [(&str, &[u8]); 3] = [("a", b"first"), ("b", b"second"), ("base", b"base")];
    assert_eq!(bucket.open().files("main"), files(expected));
}

#[test]
fn an_unwritten_version_file_does_not_undo_the_publish() {
    let bucket = Bucket::new();
    let repo = bucket.open();
    let [first, second] =
        ["first", "second"].map(|name| repo.commit(&[], name, vec![write(name, b"x")]));
    let version_file = repo.tandem_dir.join("heads.json");
    let hidden = version_file.with_extension("hidden");
    repo.faults.hold_next_wal_write();
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| repo.land(&first));
        repo.faults.wait_for_held_wal_write();
        std::fs::rename(&version_file, &hidden).unwrap();
        std::fs::create_dir(&version_file).unwrap();
        repo.faults.release_wal_write();
        writer.join().unwrap();
    });
    assert!(repo.lag().is_some());
    std::fs::remove_dir(&version_file).unwrap();
    std::fs::rename(&hidden, &version_file).unwrap();
    repo.land(&second);
    assert_in_step(&repo);
    drop(repo);
    let expected = files([("first", b"x"), ("second", b"x")]);
    assert_eq!(bucket.open().files("main"), expected);
}

/// Two clients publish on one base, and the server merges their operations. The
/// bucket gets the merge, but this host does not apply it. Returns the bookmarks.
fn commit_a_merge_that_is_not_applied(repo: &TestRepo) -> [String; 2] {
    let commits = ["left", "right"].map(|name| repo.commit(&[], name, vec![write(name, b"x")]));
    let base = repo.load_head_repo().unwrap();
    let version = repo.get_heads_sync().unwrap().version;
    let answer = publish_on(repo, &base, version, "left", &commits[0]).unwrap();
    assert!(answer.ok);
    repo.faults.fail_at(Some(CrashWindow::AfterIndexWrite));
    publish_on(repo, &base, version, "right", &commits[1])
        .err()
        .unwrap();
    assert_eq!(repo.get_heads_sync().unwrap().version, answer.version);
    let index = IndexObject::decode(&index_bytes(repo)).unwrap();
    assert_eq!(
        (index.version, index.op_heads.len()),
        (answer.version + 1, 1)
    );
    assert!(repo.lag().is_some());
    commits
}

#[test]
fn a_merge_that_only_the_bucket_has_is_followed() {
    for (restart, compact) in [(false, false), (true, false), (true, true)] {
        let bucket = Bucket::new();
        let mut repo = bucket.open();
        let [left, right] = commit_a_merge_that_is_not_applied(&repo);
        if compact {
            // Another host takes over for a time. Then no WAL entry is left.
            let other = tempfile::tempdir().unwrap();
            bucket.open_at(other.path()).compact_sync(true).unwrap();
        }
        if restart {
            drop(repo);
            repo = bucket.reopen();
        } else {
            repo.catch_up().unwrap();
        }
        assert_in_step(&repo);
        let third = repo.commit(&[], "third", vec![write("third", b"x")]);
        repo.land(&third);
        drop(repo);
        let cold = bucket.open();
        assert_eq!(cold.bookmark("left"), Some(left));
        assert_eq!(cold.bookmark("right"), Some(right));
        assert_eq!(cold.files("main"), files([("third", b"x")]));
    }
}

#[test]
fn an_index_that_went_back_or_away_is_never_overwritten_by_a_running_server() {
    for remove in [false, true] {
        let bucket = Bucket::new();
        let repo = bucket.open();
        let [first, second] =
            ["first", "second"].map(|name| repo.commit(&[], name, vec![write(name, b"x")]));
        let old = index_bytes(&repo);
        repo.land(&first);
        if remove {
            repo.bucket.delete(INDEX_KEY).unwrap();
        } else {
            repo.bucket.put_overwrite(INDEX_KEY, &old).unwrap();
        }
        repo.try_land(&second).unwrap_err();
        let error = repo.try_land(&second).unwrap_err();
        assert!(error.is::<HostBusy>(), "{error:#}");
        let now = repo.bucket.get(INDEX_KEY).unwrap();
        assert_eq!(now, (!remove).then_some(old));

        // A new process has no evidence from before, and publishes its heads.
        drop(repo);
        let repo = bucket.reopen();
        assert_in_step(&repo);
        repo.land(&second);
        drop(repo);
        let expected = files([("first", b"x"), ("second", b"x")]);
        assert_eq!(bucket.open().files("main"), expected);
    }
}
