//! Records that do not replay: v0.5.0 stored trees in jj's form also when that
//! form gives another id. What a repository with such records acknowledges must
//! come back, and one bad workspace must not stop another.

use super::compactions::records_as_v050;
use super::raw_objects::{
    assert_has_commit, assert_has_tree, import, import_tree, old_repository, raw_tree, tree_of,
    upload_commit_of,
};
use super::shards::write_old_shard;
use super::*;
use crate::closure::ObjectGraph as _;
use crate::record::is_loss;
use crate::InvalidRequest;
use proptest::prelude::*;

#[test]
fn a_publish_above_an_old_import_repairs_its_trees() {
    let host = Host::new();
    let old = old_repository(&host);
    let repo = import(&host, &old.path).unwrap();
    let entries = repo.bucket.list_prefix("wal/").unwrap();
    let changed: usize = entries.iter().map(|key| records_as_v050(&repo, key)).sum();
    assert_eq!(changed, old.trees.len());
    drop(repo);

    let repo = host.start();
    let file = upload_file(&repo, b"promised");
    let (_, commit) = save_note(&repo, &initial_op(&repo), 1, &file);
    drop(repo);

    let cold = host.start_on_new_disk().unwrap();
    assert_eq!(read(&cold, &commit, "note"), Ok(b"promised".to_vec()));
    assert_eq!(
        read(&cold, &old.commit, "note"),
        Ok(b"old\x00\xff".to_vec())
    );
    for (id, raw) in &old.trees {
        assert_eq!(&raw_tree(&cold, id), raw);
    }
}

/// The disk is lost before anything repairs the entry, so the object is lost.
/// The answer names it.
#[test]
fn a_bad_record_that_nothing_replaces_is_named() {
    let host = Host::new();
    let old = old_repository(&host);
    let repo = import(&host, &old.path).unwrap();
    for key in repo.bucket.list_prefix("wal/").unwrap() {
        records_as_v050(&repo, &key);
    }
    drop(repo);

    let error = host.start_on_new_disk().err().unwrap();
    assert!(
        old.trees.iter().any(|(id, _)| error.contains(&to_hex(id))),
        "{error}"
    );
}

/// Two workspaces: `old` is on trees that jj cannot write, and its shards are
/// as v0.5.0 wrote them.
fn publish_two_workspaces(host: &Host) -> (Repository, String, String) {
    let old = old_repository(host);
    let repo = import(host, &old.path).unwrap();
    let saved = snapshot_on(&repo, "old", Some("main"), "new", b"new").unwrap();
    let root = repo.store.root_commit_id().hex();
    let healthy = snapshot_on(&repo, "healthy", Some(&root), "note", b"healthy").unwrap();
    assert!(write_old_shard(&repo, &saved) > 0);
    (repo, saved, healthy)
}

#[test]
fn a_bad_shard_loses_only_its_workspace() {
    let host = Host::new();
    let repo = host.start();
    let saved = snapshot(&repo, "bad", "note", b"bad");
    let healthy = snapshot(&repo, "healthy", "note", b"healthy");
    // The frame is good, and one record holds another object.
    let key = format!("shards/{saved}");
    let mut entry = WalEntry::decode(&repo.bucket.get(&key).unwrap().unwrap()).unwrap();
    let mut records = entry.records.iter_mut();
    records.find(|record| record.data == b"bad").unwrap().data = b"other".to_vec();
    let encoded = entry.encode().unwrap();
    repo.bucket.put_overwrite(&key, &encoded).unwrap();
    drop(repo);

    let cold = host.start_on_new_disk().unwrap();
    assert_eq!(read(&cold, &healthy, "note"), Ok(b"healthy".to_vec()));
    read(&cold, &saved, "note").unwrap_err();
    // It is still in the list, so that somebody can save it again.
    assert!(cold.get_workspace_sync("bad").is_ok());
}

/// The published history has good records of the same trees.
#[test]
fn a_shard_of_an_old_release_does_not_need_its_bad_trees() {
    for compact in [false, true] {
        let host = Host::new();
        let (repo, saved, healthy) = publish_two_workspaces(&host);
        if compact {
            repo.compact_sync(true).unwrap();
        }
        drop(repo);

        let cold = host.start_on_new_disk().unwrap();
        assert_eq!(read(&cold, &healthy, "note"), Ok(b"healthy".to_vec()));
        assert_eq!(read(&cold, &saved, "new"), Ok(b"new".to_vec()));
        assert_eq!(read(&cold, &saved, "note"), Ok(b"old\x00\xff".to_vec()));
        // The opening has written the shard again.
        let Some(shard) = cold.bucket.get(&format!("shards/{saved}")).unwrap() else {
            assert!(compact);
            continue;
        };
        for record in WalEntry::decode(&shard).unwrap().records {
            assert!(compact || cold.check_record(&record).is_ok());
        }
    }
}

/// A shard that is there is no proof. The commit below is only on this disk and
/// in a bad shard.
#[test]
fn a_save_above_a_bad_shard_writes_it_again() {
    let host = Host::new();
    let repo = host.start();
    let file = upload_file(&repo, b"old");
    let tree = import_tree(&repo, &tree_of(&[("100664", "note", &file)]));
    let base = to_hex(&upload_commit_of(&repo, None, &[&tree]));
    snapshot_on(&repo, "old", Some(&base), "new", b"new").unwrap();
    assert_eq!(records_as_v050(&repo, &format!("shards/{base}")), 1);
    // As after a restart, but without the check at the opening.
    repo.stored_shards.lock().unwrap().clear();

    let saved = snapshot_on(&repo, "next", Some(&base), "new", b"newer").unwrap();
    repo.bucket.delete("workspaces/old.json").unwrap();
    drop(repo);

    let cold = host.start_on_new_disk().unwrap();
    assert_eq!(read(&cold, &saved, "new"), Ok(b"newer".to_vec()));
    assert_eq!(read(&cold, &saved, "note"), Ok(b"old".to_vec()));
}

// ─── The rule ────────────────────────────────────────────────────────────────

/// jj has an assertion on such a tree in debug builds, so the whole way through
/// an import runs only without them.
#[test]
fn a_tree_with_a_name_that_is_there_twice_is_refused() {
    let host = Host::new();
    let repo = host.start();
    let file = upload_file(&repo, b"bytes");
    let raw = tree_of(&[("100644", "a", &file), ("100644", "a", &file)]);
    let id = import_tree(&repo, &raw);
    let record = jj_tandem_wal::WalRecord {
        kind: RecordKind::Tree,
        id: id.clone(),
        data: git_object::raw_record(Kind::Tree, &raw),
    };
    let error = repo.check_record(&record).unwrap_err();
    assert!(error.is::<InvalidRequest>(), "{error:#}");
    if cfg!(debug_assertions) {
        return;
    }
    let commit = upload_commit_of(&repo, None, &[&id]);
    let op = upload_operation(&repo, &initial_op(&repo), &commit);
    let before = index(&repo);
    let error = publish_at(&repo, &op, before.version).err().unwrap();
    assert!(error.is::<InvalidRequest>(), "{error:#}");
    assert!(format!("{error:#}").contains(&to_hex(&id)), "{error:#}");
    assert_eq!(index(&repo), before);
}

/// jj panics on some of these when it writes them.
#[test]
fn a_commit_that_jj_cannot_write_is_refused() {
    use protos::simple_store::commit::{Signature, Timestamp};
    let host = Host::new();
    let repo = host.start();
    let file = upload_file(&repo, b"bytes");
    let id = upload_commit(&repo, 1, None, &[("note", &file)]);
    let record = repo
        .read_record(&(RecordKind::Commit, id))
        .unwrap()
        .unwrap();
    repo.check_record(&record).unwrap();
    let who = |name: &str, email: &str, tz_offset| Signature {
        name: name.into(),
        email: email.into(),
        timestamp: Some(Timestamp {
            millis_since_epoch: 0,
            tz_offset,
        }),
    };
    let check = |who: Signature| {
        let mut commit = protos::simple_store::Commit::decode(&record.data[..]).unwrap();
        commit.committer = Some(who);
        let data = commit.encode_to_vec();
        let error = repo.check_record(&jj_tandem_wal::WalRecord {
            data,
            ..record.clone()
        });
        let error = error.unwrap_err();
        assert!(error.is::<InvalidRequest>(), "{error:#}");
        format!("{error:#}")
    };
    // It is another commit, but one that jj can write.
    for minutes in [0, 99 * 60 + 59, -(99 * 60 + 59)] {
        let message = check(who("a", "a@example.com", minutes));
        assert!(message.contains("come back as"), "{message}");
    }
    for bad in [
        who("a<b", "a@example.com", 0),
        who("a", "a>b", 0),
        who("a\nb", "a@example.com", 0),
        who("a", "a@example.com", 100 * 60),
        who("a", "a@example.com", -100 * 60),
    ] {
        let message = check(bad);
        assert!(message.contains("cannot write"), "{message}");
    }
}

/// An error that can be gone at the next attempt says nothing about a record.
/// To write the conflicted commit, jj has to read its first side.
#[test]
fn a_read_error_is_no_verdict_on_a_record() {
    let host = Host::new();
    let repo = host.start();
    let file = upload_file(&repo, b"bytes");
    let sides = ["100644", "100755", "100664"]
        .map(|mode| import_tree(&repo, &tree_of(&[(mode, "note", &file)])));
    let commit = upload_commit_of(&repo, None, &[&sides[0], &sides[1], &sides[2]]);
    let op = upload_operation(&repo, &initial_op(&repo), &commit);
    publish(&repo, &op);
    let id = CommitId::new(commit.clone());
    repo.store_shard(&id).unwrap();
    let key = (RecordKind::Commit, commit.clone());
    let record = repo.read_record(&key).unwrap().unwrap();
    let side = gaps::local_file(&repo, &sides[0]);
    drop(repo);

    let repo = host.start();
    std::fs::remove_dir_all(repo.repo_dir().join("tandem/nvme-cache")).unwrap();
    gaps::set_mode(&side, 0o000);
    let side_id = jj_lib::backend::TreeId::new(sides[0].clone());
    let operation = pollster::block_on(
        repo.repo_loader
            .load_operation(&jj_lib::op_store::OperationId::new(op.id.clone())),
    )
    .unwrap();
    let errors = [
        repo.check_record(&record).unwrap_err(),
        repo.read_record(&key).err().unwrap(),
        repo.replay_commits(std::slice::from_ref(&record))
            .unwrap_err(),
        repo.has_usable_shard(&id).unwrap_err(),
        repo.objects_in_entries(&[operation]).unwrap_err(),
        repo.tree(&side_id).unwrap_err(),
    ];
    for error in errors {
        assert!(!is_loss(&error), "{error:#}");
    }

    gaps::set_mode(&side, 0o644);
    assert_eq!(repo.replay_commits(&[record]).unwrap(), []);
    assert!(repo.has_usable_shard(&id).unwrap());
    gaps::empty_file(&repo, &sides[0]);
    // A new process, because Git keeps open what it has read.
    drop(repo);
    assert!(host.start().tree(&side_id).unwrap().is_none());
}

/// So that a shard is written once, and one with another commit in it again.
#[test]
fn a_shard_is_usable_if_it_brings_its_commit_back() {
    let host = Host::new();
    let repo = host.start();
    let saved = ["one", "two"].map(|name| snapshot(&repo, name, "note", name.as_bytes()));
    let [one, two] = saved.map(|id| CommitId::new(from_hex(&id).unwrap()));
    assert!(repo.has_usable_shard(&one).unwrap());
    let shard = |id: &CommitId| format!("shards/{}", id.hex());
    let other = repo.bucket.get(&shard(&two)).unwrap().unwrap();
    repo.bucket.put_overwrite(&shard(&one), &other).unwrap();
    assert!(!repo.has_usable_shard(&one).unwrap());
}

/// Two hosts see the same damaged shard, and the slower one writes last.
#[test]
fn a_late_shard_does_not_replace_a_newer_one() {
    let host = Host::new();
    let repo = host.start();
    let saved = ["one", "two"].map(|name| snapshot(&repo, name, "note", name.as_bytes()));
    let id = CommitId::new(from_hex(&saved[0]).unwrap());
    let [key, other] = saved.map(|id| format!("shards/{id}"));
    let good = repo.bucket.get(&key).unwrap().unwrap();
    let damaged = repo.bucket.put_overwrite(&key, b"damaged").unwrap();

    // Not the bytes that this host writes, so that a second write is visible.
    let mut newer = WalEntry::decode(&good).unwrap();
    let other = WalEntry::decode(&repo.bucket.get(&other).unwrap().unwrap()).unwrap();
    newer.records.extend(other.records);
    let newer = newer.encode().unwrap();
    repo.bucket.put_overwrite(&key, &newer).unwrap();

    for version in [Some(damaged.as_str()), None] {
        repo.write_shard(&id, version).unwrap();
        assert_eq!(repo.bucket.get(&key).unwrap().unwrap(), newer);
    }
    // The other write is an answer only if it can be used.
    repo.bucket.put_overwrite(&key, b"damaged again").unwrap();
    repo.write_shard(&id, Some(&damaged)).unwrap_err();
    repo.store_shard(&id).unwrap();
    assert_eq!(repo.bucket.get(&key).unwrap().unwrap(), good);
}

/// The file of the commit below is lost, so the save must not be acknowledged.
#[test]
fn a_save_above_a_damaged_file_is_refused() {
    let host = Host::new();
    let repo = host.start();
    let file = upload_file(&repo, b"bytes");
    let base = to_hex(&upload_commit(&repo, 1, None, &[("note", &file)]));
    gaps::damage_file(&repo, &file);
    drop(repo);

    let repo = host.start();
    let error = snapshot_on(&repo, "w", Some(&base), "new", b"new").unwrap_err();
    assert!(is_loss(&error), "{error:#}");
}

#[derive(Debug, Clone)]
struct RawCommit {
    /// A mode, a name, and the number of a file or of an earlier tree.
    entries: Vec<(&'static str, String, usize)>,
    /// Lines in the place of the committer and after it.
    headers: Vec<String>,
    message: Vec<u8>,
}

fn raw_commits() -> impl Strategy<Value = Vec<RawCommit>> {
    let modes = [
        "100644", "100664", "40000", "040000", "120000", "0100644", "100600", "160000",
    ];
    let name = prop_oneof![8 => "[a-c]{1,2}", 1 => "[ -~é\n]{1,3}", 1 => Just("..".to_string())];
    let entries = prop::collection::vec(
        (prop::sample::select(modes.to_vec()), name, 0..8_usize),
        0..5,
    )
    .prop_map(|mut entries| {
        if cfg!(debug_assertions) {
            let mut names = HashSet::new();
            entries.retain(|(_, name, _)| names.insert(name.clone()));
        }
        entries
    });
    let who = "A <a@example.com> 1700000000 +0100";
    let committer = prop_oneof![
        12 => Just(format!("committer {who}")),
        1 => Just("committer A <a@example.com> now".to_string()),
        1 => Just("committer A 1700000000 +0100".to_string()),
        1 => Just(format!("author {who}\ncommitter {who}")),
    ];
    let header = prop_oneof![
        Just("parent 0707070707070707070707070707070707070707".to_string()),
        Just("parent of nobody".to_string()),
        Just("tree 0707070707070707070707070707070707070707".to_string()),
        Just("change-id kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk".to_string()),
        Just("change-id k".to_string()),
        Just("jj:trees 07 07".to_string()),
        Just("encoding latin-1".to_string()),
        Just("gpgsig a\n b".to_string()),
        Just("alone".to_string()),
        Just("HG:x ".to_string()),
    ];
    let headers = (committer, prop::collection::vec(header, 0..3)).prop_map(|(first, mut rest)| {
        rest.insert(0, first);
        rest
    });
    let message = prop::collection::vec(any::<u8>(), 0..8);
    let commit = (entries, headers, message).prop_map(|(entries, headers, message)| RawCommit {
        entries,
        headers,
        message,
    });
    prop::collection::vec(commit, 1..5)
}

/// Objects that a client got an answer for.
#[derive(Default)]
struct Acknowledged {
    commits: Vec<(Vec<u8>, Vec<u8>)>,
    trees: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Acknowledged {
    fn assert_restored(&self, repo: &Repository) {
        for (id, raw) in self.commits.iter().rev() {
            assert_has_commit(repo, id, raw);
        }
        for (id, raw) in self.trees.iter().rev() {
            assert_has_tree(repo, id, raw);
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, failure_persistence: None, ..Default::default() })]

    /// Whatever Git objects come in, and whichever entries and shards are in the
    /// form of v0.5.0: what was acknowledged comes back with its exact bytes,
    /// and a bad workspace stops no other one.
    #[test]
    fn what_is_acknowledged_comes_back(
        commits in raw_commits(),
        compact_after in 0..6_usize,
        old_entries in any::<u16>(),
        old_shards in any::<bool>(),
    ) {
        let host = Host::new();
        let repo = host.start();
        let files = [b"one", b"two"].map(|bytes| upload_file(&repo, bytes));
        let mut acknowledged = Acknowledged::default();
        for (number, commit) in commits.iter().enumerate() {
            let parts: Vec<_> = commit.entries.iter().map(|(mode, name, at)| {
                let id = match (*mode, acknowledged.trees.len()) {
                    ("40000" | "040000", count) if count > 0 => &acknowledged.trees[at % count].0,
                    _ => &files[at % files.len()],
                };
                (*mode, name.as_str(), id.as_slice())
            }).collect();
            let tree = tree_of(&parts);
            let tree_id = import_tree(&repo, &tree);
            let mut lines = vec![format!("tree {}", to_hex(&tree_id))];
            lines.extend(acknowledged.commits.last().map(|(id, _)| format!("parent {}", to_hex(id))));
            lines.push("author A <a@example.com> 1700000000 +0100".to_string());
            lines.extend(commit.headers.iter().cloned());
            let raw = [lines.join("\n").as_bytes(), &commit.message].join(b"\n\n".as_slice());
            // An import leaves objects where no upload has checked them.
            let git_repo = repo.git_backend().unwrap().git_repo();
            let id = git_object::write_raw(&git_repo, Kind::Commit, &raw).unwrap();
            let op = upload_operation(&repo, &initial_op(&repo), id.as_bytes());
            let before = index(&repo);
            match publish_at(&repo, &op, before.version) {
                Ok(answer) => {
                    prop_assert!(answer.ok);
                    acknowledged.commits.push((id.as_bytes().to_vec(), raw));
                    acknowledged.trees.push((tree_id, tree));
                }
                Err(_) => prop_assert_eq!(index(&repo), before),
            }
            if number == compact_after {
                repo.compact_sync(true).unwrap();
            }
        }
        let root = repo.store.root_commit_id().hex();
        let healthy = snapshot_on(&repo, "healthy", Some(&root), "note", b"healthy").unwrap();
        let tip = acknowledged.commits.last().map_or(root, |(id, _)| to_hex(id));
        let saved = snapshot_on(&repo, "old", Some(&tip), "new", b"new");
        if let (Ok(saved), true) = (&saved, old_shards) {
            records_as_v050(&repo, &format!("shards/{saved}"));
        }
        drop(repo);

        let cold = host.start_on_new_disk().unwrap();
        prop_assert_eq!(read(&cold, &healthy, "note"), Ok(b"healthy".to_vec()));
        acknowledged.assert_restored(&cold);
        if let Ok(saved) = &saved {
            prop_assert_eq!(read(&cold, saved, "new"), Ok(b"new".to_vec()));
        }
        // The first disk is still there when the server starts again.
        for (at, key) in cold.bucket.list_prefix("wal/").unwrap().iter().enumerate() {
            if old_entries >> (at % 16) & 1 == 1 {
                records_as_v050(&cold, key);
            }
        }
        drop(cold);
        let repo = host.start();
        let file = upload_file(&repo, b"promised");
        let commit = upload_commit(&repo, 9, None, &[("note", &file)]);
        publish(&repo, &upload_operation(&repo, &initial_op(&repo), &commit));
        drop(repo);

        let cold = host.start_on_new_disk().unwrap();
        prop_assert_eq!(read(&cold, &to_hex(&commit), "note"), Ok(b"promised".to_vec()));
        prop_assert_eq!(read(&cold, &healthy, "note"), Ok(b"healthy".to_vec()));
        acknowledged.assert_restored(&cold);
    }
}
