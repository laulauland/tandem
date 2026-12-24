//! Workspace snapshots, which no operation names. A snapshot is worth something
//! only if all commits below it are in the bucket too, and a workspace that is
//! damaged must not take the rest of the repository with it.

use super::*;
use crate::MissingObject;

/// Upload two commits, one on the other, that nobody publishes.
fn upload_stack(repo: &Repository) -> [String; 2] {
    let low = upload_file(repo, b"low\x00");
    let high = upload_file(repo, b"high\xff");
    let parent = upload_commit(repo, 1, None, &[("low", &low)]);
    let child = upload_commit(repo, 2, Some(&parent), &[("high", &high), ("low", &low)]);
    [to_hex(&parent), to_hex(&child)]
}

fn assert_stack_is_durable(host: &Host, [parent, child]: &[String; 2], tip: &str) {
    let cold = host.start_on_new_disk().unwrap();
    for (rev, path, bytes) in [
        (tip, "note", b"note\x00\xff".as_slice()),
        (tip, "low", b"low\x00"),
        (tip, "high", b"high\xff"),
        (child, "high", b"high\xff"),
        (parent, "low", b"low\x00"),
    ] {
        assert_eq!(read(&cold, rev, path).as_deref(), Ok(bytes), "{path}");
    }
}

impl Host {
    pub(super) fn shard(&self, commit: &str) -> std::path::PathBuf {
        Path::new(&self.bucket).join("shards").join(commit)
    }
}

#[test]
fn a_snapshot_stores_the_unpublished_commits_below_it() {
    let host = Host::new();
    let repo = host.start();
    let stack = upload_stack(&repo);

    let tip = snapshot_on(&repo, "w", Some(&stack[1]), "note", b"note\x00\xff").unwrap();

    assert_stack_is_durable(&host, &stack, &tip);
    repo.compact_sync(true).unwrap();
    assert_stack_is_durable(&host, &stack, &tip);
}

/// The published history can be long, and an operation brings it back.
#[test]
fn a_snapshot_does_not_store_published_commits_again() {
    let host = Host::new();
    let repo = host.start();
    let file = upload_file(&repo, b"published");
    let (_, published) = save_note(&repo, &initial_op(&repo), 1, &file);

    let first = snapshot_on(&repo, "w", Some(&published), "a", b"a").unwrap();
    let second = snapshot(&repo, "w", "a", b"b");

    assert!(host.shard(&first).exists() && host.shard(&second).exists());
    assert!(!host.shard(&published).exists());
    assert!(!host.shard(&repo.store.root_commit_id().hex()).exists());
    assert_eq!(
        host.read_after_disk_loss(&second, "note"),
        Ok(b"published".to_vec())
    );
}

#[test]
fn a_snapshot_on_a_lost_commit_is_refused_and_can_be_repeated() {
    let host = Host::new();
    let author = Host::new();
    let author = author.start();
    let stack = upload_stack(&author);
    let object = |kind: &str, id: &[u8]| author.get_object_sync(kind, id).unwrap();
    let commits = stack.each_ref().map(|id| from_hex(id).unwrap());
    let repo = host.start();
    let trees = stack.each_ref().map(|id| {
        let commit = author.commit_by_hex(id).unwrap();
        commit.tree_ids().first().to_bytes()
    });
    for tree in &trees {
        repo.put_object_sync("tree", &object("tree", tree)).unwrap();
    }
    let high = upload_file(&repo, b"high\xff");
    repo.put_object_sync("commit", &object("commit", &commits[1]))
        .unwrap();
    let try_snapshot = || {
        snapshot_on(&repo, "w", Some(&stack[1]), "note", b"note\x00\xff").map_err(|error| {
            let missing = error.downcast_ref::<MissingObject>().cloned();
            missing.unwrap_or_else(|| panic!("{error:#}"))
        })
    };
    let missing = |kind, id: &[u8]| MissingObject {
        kind,
        id: to_hex(id),
    };

    assert_eq!(try_snapshot(), Err(missing("commit", &commits[0])));
    repo.put_object_sync("commit", &object("commit", &commits[0]))
        .unwrap();
    let low = upload_file(&author, b"low\x00");
    assert_eq!(try_snapshot(), Err(missing("file", &low)));
    assert_ne!(low, high);
    assert!(repo.get_workspace_sync("w").is_err());

    upload_file(&repo, b"low\x00");
    let tip = try_snapshot().unwrap();
    assert_stack_is_durable(&host, &stack, &tip);
}

/// v0.5.0 stored only the commit of the snapshot itself.
#[test]
fn a_workspace_that_cannot_be_restored_stops_nothing_else() {
    for damage in [
        "no parent",
        "damaged parent",
        "other parent",
        "damaged pointer",
        "damaged pointer id",
    ] {
        let host = Host::new();
        let repo = host.start();
        let file = upload_file(&repo, b"published");
        let (_, published) = save_note(&repo, &initial_op(&repo), 9, &file);
        let good = snapshot(&repo, "good", "note", b"good");
        let stack = upload_stack(&repo);
        let bad = snapshot_on(&repo, "bad", Some(&stack[1]), "note", b"note\x00\xff").unwrap();
        drop(repo);
        let parent = host.shard(&stack[0]);
        match damage {
            "no parent" => std::fs::remove_file(parent).unwrap(),
            "damaged parent" => std::fs::write(parent, b"no entry").unwrap(),
            "other parent" => drop(std::fs::copy(host.shard(&good), parent).unwrap()),
            _ => {
                let pointer = Path::new(&host.bucket).join("workspaces/bad.json");
                let text = std::fs::read_to_string(&pointer).unwrap();
                let text = match damage {
                    "damaged pointer" => "{".to_string(),
                    _ => text.replace(&bad, "not hex"),
                };
                std::fs::write(pointer, text).unwrap();
            }
        }

        let check = || {
            let cold = host.start_on_new_disk().unwrap();
            assert_eq!(read(&cold, &published, "note").unwrap(), b"published");
            assert_eq!(read(&cold, "@good", "note").unwrap(), b"good");
            assert_eq!(read(&cold, &good, "note").unwrap(), b"good");
            read(&cold, "@bad", "note").expect_err(damage);
            read(&cold, &bad, "note").expect_err(damage);
            cold
        };
        let cold = check();
        if !damage.starts_with("damaged pointer") {
            snapshot_on(&cold, "bad", None, "note", b"x").expect_err(damage);
        }
        cold.compact_sync(true).unwrap();
        assert!(!cold.needs_background_compaction().unwrap(), "{damage}");
        check();
    }
}

/// The disk of the host that v0.5.0 ran on still has the commits.
#[test]
fn a_snapshot_and_a_compaction_store_what_an_old_snapshot_left_out() {
    for compact in [false, true] {
        let host = Host::new();
        let repo = host.start();
        let stack = upload_stack(&repo);
        let tip = snapshot_on(&repo, "w", Some(&stack[1]), "note", b"note\x00\xff").unwrap();
        drop(repo);
        for commit in &stack {
            std::fs::remove_file(host.shard(commit)).unwrap();
        }

        let repo = host.start();
        let tip = if compact {
            repo.compact_sync(true).unwrap();
            tip
        } else {
            snapshot(&repo, "w", "other", b"other")
        };

        assert_stack_is_durable(&host, &stack, &tip);
    }
}

/// The key of a shard is the hash of its content, so a damaged one is replaced.
#[test]
fn a_damaged_shard_is_written_again() {
    let host = Host::new();
    let repo = host.start();
    let stack = upload_stack(&repo);
    snapshot_on(&repo, "old", Some(&stack[1]), "note", b"old").unwrap();
    drop(repo);
    std::fs::write(host.shard(&stack[0]), b"damaged").unwrap();
    let repo = host.start();
    assert!(lost_objects(&repo) > 0, "an open reads each shard");
    let tip = snapshot_on(&repo, "fresh", Some(&stack[1]), "note", b"fresh").unwrap();
    drop(repo);
    let repo = host.start();
    assert_eq!(lost_objects(&repo), 0, "it is written again");
    drop(repo);
    assert_eq!(
        host.read_after_disk_loss(&tip, "note"),
        Ok(b"fresh".to_vec())
    );
}

/// Each workspace starts on what the one before it landed, so each shard is
/// below all later workspaces. An open still reads it once.
#[test]
fn an_open_reads_each_shard_once() {
    let requests = |lands: usize| {
        let host = Host::new();
        let repo = host.start();
        let mut landed = None;
        for number in 0..lands {
            let (name, bytes) = (format!("agent-{number}"), [number as u8]);
            let saved = snapshot_on(&repo, &name, landed.as_deref(), "note", &bytes).unwrap();
            landed = Some(land(&repo, &saved));
        }
        bucket_requests(&host.start_on_new_disk().unwrap())
    };
    let [first, second, third] = [5, 10, 15].map(requests);
    assert_eq!(second - first, third - second);
}
