//! Lands of a workspace while the same workspace is written.

use super::land::{diverged_main, parents};
use super::workspaces::save_in;
use super::{files, write, Bucket, TestRepo, ADMIN};
use jj_tandem_protocol::forge::{DescribeRequest, NewCommitRequest, RebaseRequest, SquashRequest};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{mpsc, Arc};
use std::time::Duration;

/// The save would amend the commit while it lands, and then conflict with it.
#[test]
fn a_save_waits_for_a_land_of_its_workspace() {
    for (source, workspace) in [
        ("workspace:agent", "agent"),
        ("@agent", "agent"),
        (" @ ", "default"),
    ] {
        let bucket = Bucket::new();
        let repo = bucket.open();
        diverged_main(&repo);
        let one = save_in(&repo, workspace, None, vec![write("f", b"1")]);
        repo.faults.hold_next_wal_write();
        let two = std::thread::scope(|scope| {
            scope.spawn(|| repo.land(source));
            repo.faults.wait_for_held_wal_write();
            let is_locked = |name| repo.workspace_lock_arc(name).unwrap().try_lock().is_err();
            let locked = [is_locked(workspace), is_locked("other")];
            let save = scope.spawn(|| save_in(&repo, workspace, None, vec![write("f", b"2")]));
            repo.faults.release_wal_write();
            assert_eq!(locked, [true, false], "{source}");
            save.join().unwrap()
        });
        assert_eq!(parents(&repo, &two), [one]);
        repo.land(source);
        let expected = [
            ("ahead.txt", &b"ahead\n"[..]),
            ("base.txt", b"base\n"),
            ("f", b"2"),
        ];
        assert_eq!(repo.files("main"), files(expected));
    }
}

const ROUNDS: u8 = 12;

/// Everything that a workspace can do. Another workspace may land at any time.
fn work(repo: &TestRepo, agent: &str) {
    for round in 1..=ROUNDS {
        save_in(repo, agent, None, vec![write(agent, &[round])]);
        let request = NewCommitRequest {
            expected_version: None,
            parents: None,
            description: None,
        };
        repo.new_workspace_commit_sync(agent, &request, &ADMIN)
            .unwrap();
        save_in(
            repo,
            agent,
            None,
            vec![write(&format!("{agent}-2"), &[round])],
        );
        let request = SquashRequest {
            expected_version: None,
            description: None,
        };
        repo.squash_workspace_sync(agent, &request, &ADMIN).unwrap();
        let request = DescribeRequest {
            expected_version: None,
            description: "described".to_string(),
        };
        repo.describe_workspace_sync(agent, &request, &ADMIN)
            .unwrap();
        let request = RebaseRequest {
            expected_version: None,
            destination: "main".to_string(),
        };
        repo.rebase_workspace_sync(agent, &request, &ADMIN).unwrap();
        repo.land(&format!("workspace:{agent}"));
    }
}

/// Two threads work in one workspace each, two more save and land in a shared
/// one, and one takes only the repository lock.
#[test]
fn lands_and_workspace_changes_do_not_wait_for_each_other_for_ever() {
    let bucket = Bucket::new();
    let repo = Arc::new(bucket.open());
    diverged_main(&repo);
    save_in(&repo, "shared", None, vec![write("shared", &[0])]);
    let (done, wait) = mpsc::channel();
    let spawn = |job: Box<dyn Fn(&TestRepo) + Send>| {
        let (repo, done) = (repo.clone(), done.clone());
        std::thread::spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(|| job(&repo)));
            done.send(result.is_ok()).unwrap();
        })
    };
    let threads = [
        spawn(Box::new(|repo| work(repo, "a"))),
        spawn(Box::new(|repo| work(repo, "b"))),
        spawn(Box::new(|repo| {
            for round in 1..=ROUNDS {
                save_in(repo, "shared", None, vec![write("shared", &[round])]);
            }
        })),
        spawn(Box::new(|repo| {
            for _ in 0..ROUNDS {
                repo.land("@shared");
            }
        })),
        spawn(Box::new(|repo| {
            for _ in 0..ROUNDS {
                let main = repo.bookmark("main").unwrap();
                repo.set_bookmark_sync("release", &main, &ADMIN).unwrap();
                repo.compact_sync(true).unwrap();
                repo.get_heads_sync().unwrap();
            }
        })),
    ];
    for _ in &threads {
        // A thread that waits for ever cannot be joined.
        let is_ok = wait.recv_timeout(Duration::from_secs(60));
        assert!(is_ok.expect("a thread waits for ever"), "a thread failed");
    }
    repo.land("workspace:shared");
    let last = &[ROUNDS][..];
    let expected = files([
        ("a", last),
        ("a-2", last),
        ("ahead.txt", b"ahead\n"),
        ("b", last),
        ("b-2", last),
        ("base.txt", b"base\n"),
        ("shared", last),
    ]);
    assert_eq!(repo.files("main"), expected);
}
