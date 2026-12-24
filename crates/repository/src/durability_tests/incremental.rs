//! A compaction costs what is new, holds up nobody, and leaves an exact bucket
//! wherever it stops.

use super::compactions::write_old_checkpoint;
use super::*;
use crate::checkpoint::StoredManifest;
use crate::storage_v2::{StorageManifest, MANIFEST_KEY};
use crate::PrefixResolution;
use std::collections::BTreeMap;
use std::time::Duration;

/// Everything in the bucket.
pub(super) fn contents(host: &Host) -> BTreeMap<String, Vec<u8>> {
    fn add(root: &Path, directory: &Path, found: &mut BTreeMap<String, Vec<u8>>) {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                add(root, &path, found);
            } else {
                let key = path.strip_prefix(root).unwrap().to_str().unwrap();
                found.insert(key.to_owned(), std::fs::read(&path).unwrap());
            }
        }
    }
    let mut found = BTreeMap::new();
    let root = Path::new(&host.bucket);
    add(root, root, &mut found);
    found
}

fn count(host: &Host, prefix: &str) -> usize {
    let contents = contents(host);
    contents
        .keys()
        .filter(|key| key.starts_with(prefix))
        .count()
}

/// A line of commits, each with one new file, `note`.
pub(super) struct History {
    pub(super) parent: Vec<u8>,
    tip: Option<Vec<u8>>,
    saved: Vec<(String, Vec<u8>)>,
}

impl History {
    pub(super) fn new(repo: &Repository) -> Self {
        Self {
            parent: initial_op(repo),
            tip: None,
            saved: Vec::new(),
        }
    }

    pub(super) fn save(&mut self, repo: &Repository) {
        let number = self.saved.len() as u32;
        let bytes = format!("note {number}").into_bytes();
        let file = upload_file(repo, &bytes);
        let commit = upload_commit(repo, 1, self.tip.as_deref(), &[("note", &file)]);
        let op = upload_operation(repo, &self.parent, &commit);
        publish(repo, &op);
        self.parent = op.id;
        self.saved.push((to_hex(&commit), bytes));
        self.tip = Some(commit);
    }

    pub(super) fn assert_is_in(&self, repo: &Repository) {
        for (commit, bytes) in &self.saved {
            assert_eq!(read(repo, commit, "note").as_ref(), Ok(bytes));
        }
    }
}

#[test]
fn a_compaction_without_news_writes_nothing() {
    for gc in [false, true] {
        let host = Host::new();
        let mut repo = host.start();
        let mut history = History::new(&repo);
        history.save(&repo);
        snapshot(&repo, "agent", "saved", b"in a workspace");
        repo.compact_sync(gc).unwrap();
        history.save(&repo);
        repo.compact_sync(gc).unwrap();
        // The second one deletes what the first one superseded.
        repo.compact_sync(gc).unwrap();
        let before = contents(&host);
        for restart in [false, true] {
            if restart {
                drop(repo);
                repo = host.start_on_new_disk().unwrap();
            }
            let done = repo.compact_sync(gc).unwrap();
            assert_eq!((done.packed_objects, done.swept_wal_entries), (0, 0));
            assert_eq!(done.live_segments, count(&host, "segments/"));
            assert!(contents(&host) == before, "gc: {gc}, restart: {restart}");
            assert!(!repo.needs_background_compaction().unwrap() || !gc);
        }
    }
}

/// Not even the same manifest again.
#[test]
fn a_compaction_without_news_reaches_no_write() {
    let host = Host::new();
    let faults = Arc::new(FaultPoints::default());
    let repo = host.start_with(faults.clone());
    let mut history = History::new(&repo);
    history.save(&repo);
    repo.compact_sync(true).unwrap();
    faults.fail_at(Some(CrashWindow::AfterSegmentWrite));
    repo.compact_sync(true).unwrap();
    history.save(&repo);
    let error = repo.compact_sync(true).unwrap_err();
    assert!(format!("{error:#}").contains("after-segment-write"));
}

/// A workspace that did not change costs no request, however many there are.
#[test]
fn old_workspaces_cost_a_compaction_nothing() {
    let requests = |workspaces: usize| {
        let host = Host::new();
        let repo = host.start();
        for number in 0..workspaces {
            snapshot(&repo, &format!("agent-{number}"), "saved", b"bytes");
        }
        repo.compact_sync(true).unwrap();
        repo.compact_sync(true).unwrap();
        let before = bucket_requests(&repo);
        repo.compact_sync(true).unwrap();
        assert!(!repo.needs_background_compaction().unwrap());
        bucket_requests(&repo) - before
    };
    let few = requests(1);
    assert!(few > 0);
    assert_eq!(requests(20), few);
}

/// A disk that never had the operations finds them in the checkpoint.
#[test]
fn an_operation_in_the_checkpoint_is_found_by_its_prefix() {
    let host = Host::new();
    let repo = host.start();
    let mut history = History::new(&repo);
    history.save(&repo);
    let id = history.parent.clone();
    let packed = to_hex(&id);
    // The disk gets the operation of a head.
    history.save(&repo);
    repo.compact_sync(true).unwrap();
    let repo = host.start_on_new_disk().unwrap();
    assert!(!repo.op_store_path.join("operations").join(&packed).exists());
    let find = |prefix: &str| repo.resolve_operation_id_prefix_sync(prefix).unwrap();
    for prefix in [&packed[..], &packed[..31]] {
        let found = find(prefix);
        assert!(matches!(found, PrefixResolution::SingleMatch(found) if found == id));
    }
    assert!(matches!(find(""), PrefixResolution::Ambiguous));
    let other = if packed.starts_with('a') { "b" } else { "a" };
    let absent = format!("{other}{}", &packed[1..]);
    assert!(matches!(find(&absent), PrefixResolution::NoMatch));
}

/// Otherwise the open reads all history to build an index again.
#[test]
fn a_new_disk_uses_the_index_of_the_checkpoint() {
    let host = Host::new();
    let repo = host.start();
    History::new(&repo).save(&repo);
    repo.compact_sync(true).unwrap();
    let cold = host.start_on_new_disk().unwrap();
    assert!(cold.catalog.checkpoint().shared_index.is_some());
    for name in ["", "/etc/index", "../index", "segments/../../index"] {
        assert!(repo.index_path(name).is_err(), "{name}");
    }
}

/// A host does not know what another one saves, and must not need to.
#[test]
fn a_workspace_that_another_host_saved_survives_a_compaction() {
    let host = Host::new();
    let repo = host.start();
    let mut history = History::new(&repo);
    history.save(&repo);
    let other = host.start_on_new_disk().unwrap();
    let saved = snapshot(&other, "elsewhere", "saved", b"by the other host");
    history.save(&repo);
    for _ in 0..3 {
        repo.compact_sync(true).unwrap();
    }
    let cold = host.start_on_new_disk().unwrap();
    history.assert_is_in(&cold);
    for rev in [&saved[..], "workspace:elsewhere"] {
        assert_eq!(read(&cold, rev, "saved"), Ok(b"by the other host".to_vec()));
    }
}

/// The bytes that a compaction writes for one more note, after a history of this
/// length, and its requests.
fn cost_of_one_note(length: usize) -> (usize, u64) {
    let host = Host::new();
    let repo = host.start();
    let mut history = History::new(&repo);
    for _ in 0..length {
        history.save(&repo);
    }
    repo.compact_sync(true).unwrap();
    history.save(&repo);
    let before = contents(&host);
    let requests = bucket_requests(&repo);
    repo.compact_sync(true).unwrap();
    let requests = bucket_requests(&repo) - requests;
    let after = contents(&host);
    let new = after
        .iter()
        .filter(|(key, bytes)| before.get(*key) != Some(bytes));
    (new.map(|(_, bytes)| bytes.len()).sum(), requests)
}

#[test]
fn a_compaction_writes_what_is_new() {
    let [short, long] = [8, 400].map(cost_of_one_note);
    assert!(long.0 < short.0 + 1024, "{short:?}, then {long:?}");
    assert_eq!(long.1, short.1, "requests");
}

/// The host has to delete the entries faster than publishes write them, however
/// far the bucket is.
#[test]
fn a_covered_entry_costs_one_read_and_no_delete_of_its_own() {
    let requests = |entries: usize| {
        let host = Host::new();
        let repo = host.start();
        let mut history = History::new(&repo);
        history.save(&repo);
        repo.compact_sync(true).unwrap();
        for _ in 0..entries {
            history.save(&repo);
        }
        let before = bucket_requests(&repo);
        let swept = repo.compact_sync(true).unwrap().swept_wal_entries;
        // The head stays, and that of the last checkpoint goes.
        assert_eq!(swept, entries);
        bucket_requests(&repo) - before
    };
    assert_eq!(requests(40) - requests(20), 20);
}

/// Two heads have one history, and it is read once.
#[test]
fn a_compaction_reads_what_two_heads_share_once() {
    let requests = |shared: usize| {
        let host = Host::new();
        let faults = Arc::new(FaultPoints::default());
        let repo = host.start_with(faults.clone());
        let mut history = History::new(&repo);
        history.save(&repo);
        repo.compact_sync(true).unwrap();
        for _ in 0..shared {
            history.save(&repo);
        }
        let parent = history.parent.clone();
        history.save(&repo);
        let commit = upload_commit(&repo, 9, None, &[]);
        faults.fail_reconciles(1);
        publish(&repo, &upload_operation(&repo, &parent, &commit));
        assert_eq!(index(&repo).op_heads.len(), 2);
        let before = bucket_requests(&repo);
        repo.compact_sync(false).unwrap();
        bucket_requests(&repo) - before
    };
    assert_eq!(requests(9) - requests(1), 8, "one for each entry");
}

/// Publishes, saves and lands go on while a compaction reads and writes, and
/// the compaction does not delete what they wrote.
#[test]
fn work_goes_on_during_a_compaction() {
    for gc in [false, true] {
        let host = Host::new();
        let faults = Arc::new(FaultPoints::default());
        let repo = host.start_with(faults.clone());
        let mut history = History::new(&repo);
        history.save(&repo);
        faults.hold_next_compaction();
        let (saved, landed) = std::thread::scope(|scope| {
            let compaction = scope.spawn(|| repo.compact_sync(gc));
            faults.wait_for_held_compaction();
            history.save(&repo);
            let saved = snapshot(&repo, "agent", "saved", b"in a workspace");
            let landed = land(&repo, &snapshot(&repo, "other", "landed", b"on the trunk"));
            faults.release_compaction();
            compaction.join().unwrap().unwrap();
            (saved, landed)
        });
        // The note and the land.
        assert_eq!(repo.compaction_tail().entries, 2);
        let assert_all = |repo: &Repository| {
            history.assert_is_in(repo);
            assert_eq!(read(repo, &saved, "saved"), Ok(b"in a workspace".to_vec()));
            assert_eq!(read(repo, &landed, "landed"), Ok(b"on the trunk".to_vec()));
        };
        assert_all(&host.start_on_new_disk().unwrap());
        repo.compact_sync(gc).unwrap();
        assert_all(&host.start_on_new_disk().unwrap());
    }
}

/// The host does not read again what it published during the compaction.
#[test]
fn work_during_a_compaction_costs_it_nothing() {
    let requests = |notes: usize| {
        let host = Host::new();
        let faults = Arc::new(FaultPoints::default());
        let repo = host.start_with(faults.clone());
        let mut history = History::new(&repo);
        history.save(&repo);
        faults.hold_next_compaction();
        std::thread::scope(|scope| {
            let compaction = scope.spawn(|| repo.compact_sync(false));
            faults.wait_for_held_compaction();
            for _ in 0..notes {
                history.save(&repo);
            }
            let before = bucket_requests(&repo);
            faults.release_compaction();
            compaction.join().unwrap().unwrap();
            assert_eq!(repo.compaction_tail().entries, notes);
            bucket_requests(&repo) - before
        })
    };
    assert_eq!(requests(9), requests(1));
}

/// Each place where a compaction can stop, with a dead process and without.
#[test]
fn an_interrupted_compaction_loses_nothing() {
    for window in CrashWindow::COMPACTION {
        for (gc, crash) in [(false, false), (false, true), (true, false), (true, true)] {
            let host = Host::new();
            let faults = Arc::new(FaultPoints::default());
            let mut repo = host.start_with(faults.clone());
            let mut history = History::new(&repo);
            for _ in 0..3 {
                history.save(&repo);
                repo.compact_sync(gc).unwrap();
            }
            history.save(&repo);
            if crash {
                faults.crash_at(Some(window));
            } else {
                faults.fail_at(Some(window));
            }
            let stopped = repo.compact_sync(gc).is_err();
            // Without a crash, a failed sweep leaves only garbage behind.
            let is_fatal = window != CrashWindow::DuringSweep || (gc && crash);
            assert_eq!(stopped, is_fatal, "{window:?}, gc: {gc}");
            faults.crash_at(None);
            history.assert_is_in(&host.start_on_new_disk().unwrap());
            if crash {
                drop(repo);
                repo = host.start();
            }
            history.save(&repo);
            repo.compact_sync(gc).unwrap();
            history.assert_is_in(&repo);
            history.assert_is_in(&host.start_on_new_disk().unwrap());
        }
    }
}

/// A bucket that refuses deletes gets checkpoints all the same.
#[test]
fn a_failed_sweep_does_not_fail_the_compaction() {
    let host = Host::new();
    let faults = Arc::new(FaultPoints::default());
    let repo = host.start_with(faults.clone());
    let mut history = History::new(&repo);
    for _ in 0..3 {
        history.save(&repo);
        repo.compact_sync(true).unwrap();
    }
    for _ in 0..3 {
        history.save(&repo);
        let before = repo.catalog.checkpoint_id();
        faults.fail_at(Some(CrashWindow::DuringSweep));
        let done = repo.compact_sync(true).unwrap();
        assert!(done.sweep_error.is_some());
        assert_ne!(repo.catalog.checkpoint_id(), before);
        assert_eq!(repo.compaction_tail().entries, 0);
        assert!(!repo.is_compaction_due());
    }
    history.save(&repo);
    assert_eq!(repo.compact_sync(true).unwrap().sweep_error, None);
    // What the last checkpoint retired goes one compaction later.
    history.save(&repo);
    repo.compact_sync(true).unwrap();
    let used = {
        let checkpoint = repo.catalog.checkpoint();
        let manifest = checkpoint.manifest().unwrap();
        manifest.runs.len()
            + manifest
                .retired
                .iter()
                .filter(|key| key.starts_with("runs/"))
                .count()
    };
    assert_eq!(count(&host, "runs/"), used);
    assert!(!repo.needs_background_compaction().unwrap());
    history.assert_is_in(&host.start_on_new_disk().unwrap());
}

#[test]
fn a_manifest_write_without_a_reply_is_a_success() {
    let requests = |reply_is_lost: bool| {
        let host = Host::new();
        let faults = Arc::new(FaultPoints::default());
        let repo = host.start_with(faults.clone());
        let mut history = History::new(&repo);
        for _ in 0..2 {
            history.save(&repo);
            if reply_is_lost {
                faults.lose_manifest_reply();
            }
            repo.compact_sync(true).unwrap();
        }
        history.assert_is_in(&host.start_on_new_disk().unwrap());
        bucket_requests(&repo)
    };
    assert_eq!(
        requests(true),
        requests(false) + 2,
        "it reads what it wrote"
    );
}

/// Two hosts compact at the same time. The one that comes second to the
/// manifest fails, and deletes nothing that the other one needs.
#[test]
fn the_loser_of_a_swap_changes_nothing() {
    let host = Host::new();
    let faults = Arc::new(FaultPoints::default());
    let loser = host.start_with(faults.clone());
    let mut history = History::new(&loser);
    history.save(&loser);
    loser.compact_sync(true).unwrap();
    history.save(&loser);
    let winner = host.start_on_new_disk().unwrap();
    std::thread::scope(|scope| {
        faults.hold_next_compaction();
        let losing = scope.spawn(|| loser.compact_sync(true));
        faults.wait_for_held_compaction();
        history.save(&winner);
        winner.compact_sync(true).unwrap();
        let before = contents(&host);
        faults.release_compaction();
        let error = losing.join().unwrap().unwrap_err();
        assert!(format!("{error:#}").contains("changed during compaction"));
        let after = contents(&host);
        let kept = |(key, bytes): (&String, &Vec<u8>)| after.get(key) == Some(bytes);
        assert!(before.iter().all(kept), "the loser changed the bucket");
    });
    history.assert_is_in(&host.start_on_new_disk().unwrap());
    loser.compact_sync(true).unwrap();
    for repo in [&loser, &winner, &host.start_on_new_disk().unwrap()] {
        history.assert_is_in(repo);
    }
}

/// Two swaps delete the files that a checkpoint had alone. A host that has it
/// open, and hosts that open the bucket in between, read on.
#[test]
fn readers_go_on_while_checkpoints_change() {
    let host = Host::new();
    let repo = host.start();
    let mut history = History::new(&repo);
    history.save(&repo);
    repo.compact_sync(true).unwrap();
    let reader = host.start_on_new_disk().unwrap();
    let is_done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        let openers: Vec<_> = (0..3)
            .map(|number| {
                let (is_done, bucket) = (&is_done, &host.bucket);
                let (commit, bytes) = history.saved[0].clone();
                let root = host.root.path().join(format!("opener-{number}"));
                scope.spawn(move || {
                    let mut opened = 0;
                    while !is_done.load(std::sync::atomic::Ordering::Relaxed) {
                        let disk = root.join(opened.to_string());
                        let repo = Repository::new(&settings(), disk, Some(bucket)).unwrap();
                        assert_eq!(read(&repo, &commit, "note").as_ref(), Ok(&bytes));
                        opened += 1;
                    }
                    opened
                })
            })
            .collect();
        for _ in 0..40 {
            history.save(&repo);
            repo.compact_sync(true).unwrap();
        }
        is_done.store(true, std::sync::atomic::Ordering::Relaxed);
        for opener in openers {
            assert!(opener.join().unwrap() > 0);
        }
    });
    let (commit, bytes) = &history.saved[0];
    assert_eq!(read(&reader, commit, "note").as_ref(), Ok(bytes));
    reader.compact_sync(true).unwrap();
    history.assert_is_in(&reader);
}

/// An operation can start from any older one, also below the checkpoint.
#[test]
fn an_operation_can_fork_from_below_the_checkpoint() {
    for gc in [false, true] {
        let host = Host::new();
        let repo = host.start();
        let mut history = History::new(&repo);
        history.save(&repo);
        let old = history.parent.clone();
        for _ in 0..3 {
            history.save(&repo);
        }
        repo.compact_sync(gc).unwrap();
        let file = upload_file(&repo, b"from below");
        let (_, fork) = save_note(&repo, &old, 7, &file);
        for _ in 0..2 {
            repo.compact_sync(gc).unwrap();
            let cold = host.start_on_new_disk().unwrap();
            history.assert_is_in(&cold);
            assert_eq!(read(&cold, &fork, "note"), Ok(b"from below".to_vec()));
        }
    }
}

/// An entry is in the bucket before the index names its operation, for a time
/// that nobody knows. Until then no compaction deletes it.
#[test]
fn an_entry_that_the_index_does_not_name_yet_stays() {
    let host = Host::new();
    let faults = Arc::new(FaultPoints::default());
    let repo = host.start_with(faults.clone());
    let mut history = History::new(&repo);
    history.save(&repo);
    let file = upload_file(&repo, b"on its way");
    let commit = upload_commit(&repo, 9, None, &[("note", &file)]);
    let late = upload_operation(&repo, &history.parent, &commit);
    faults.fail_at(Some(CrashWindow::AfterWalWrite));
    let version = repo.get_heads_sync().unwrap().version;
    assert!(publish_at(&repo, &late, version).is_err());
    let entry = wal_key(&to_hex(&late.id));
    for _ in 0..3 {
        history.save(&repo);
        repo.compact_sync(true).unwrap();
        assert!(repo.bucket.exists(&entry).unwrap());
    }
    publish(&repo, &late);
    repo.compact_sync(true).unwrap();
    let cold = host.start_on_new_disk().unwrap();
    assert_eq!(
        read(&cold, &to_hex(&commit), "note"),
        Ok(b"on its way".to_vec())
    );
    history.assert_is_in(&cold);
}

/// The object goes up, a publish of other work takes it into its entry, and a
/// compaction covers that entry. Only then an operation needs the object.
#[test]
fn an_object_from_a_covered_entry_can_be_used_later() {
    for gc in [false, true] {
        let host = Host::new();
        let repo = host.start();
        let early = upload_file(&repo, b"early");
        let other = upload_file(&repo, b"other");
        let (op, _) = save_note(&repo, &initial_op(&repo), 1, &other);
        repo.compact_sync(gc).unwrap();
        let (_, rev) = save_note(&repo, &op.id, 2, &early);
        repo.compact_sync(gc).unwrap();
        assert_eq!(
            host.read_after_disk_loss(&rev, "note"),
            Ok(b"early".to_vec())
        );
    }
}

/// A client that got no answer sends its publish again after two compactions.
#[test]
fn a_late_retry_does_not_bring_back_a_covered_operation() {
    for gc in [false, true] {
        let host = Host::new();
        let repo = host.start();
        let mut history = History::new(&repo);
        history.save(&repo);
        let old = Operation {
            id: history.parent.clone(),
        };
        for _ in 0..2 {
            repo.compact_sync(gc).unwrap();
            history.save(&repo);
        }
        let before = index(&repo);
        for repo in [repo, host.start_on_new_disk().unwrap()] {
            assert!(publish_at(&repo, &old, before.version).unwrap().ok);
            repo.compact_sync(gc).unwrap();
            assert_eq!(index(&repo), before);
        }
        history.assert_is_in(&host.start_on_new_disk().unwrap());
    }
}

/// Each compaction adds a run. They merge, so a lookup asks few, and the bucket
/// keeps only those of the last two checkpoints.
#[test]
fn runs_stay_few_and_the_bucket_forgets_the_old_ones() {
    let host = Host::new();
    let repo = host.start();
    let mut history = History::new(&repo);
    let mut retired: Vec<String> = Vec::new();
    for _ in 0..64 {
        history.save(&repo);
        repo.compact_sync(true).unwrap();
        let checkpoint = repo.catalog.checkpoint();
        // The list has only what this compaction replaced.
        let deleted =
            std::mem::replace(&mut retired, checkpoint.manifest().unwrap().retired.clone());
        for key in deleted {
            assert!(repo.bucket.get(&key).unwrap().is_none(), "{key} is there");
            assert!(!retired.contains(&key), "{key} is still in the list");
        }
        let runs = checkpoint.runs().len();
        let objects = checkpoint.manifest().unwrap().objects;
        assert_eq!(objects, checkpoint.objects().count());
        assert!(runs <= objects.ilog2() as usize + 1, "{runs} runs");
    }
    repo.compact_sync(true).unwrap();
    // This one has no news, so it only deletes.
    let live = repo.catalog.checkpoint().runs().len();
    assert_eq!(count(&host, "runs/"), live);
    history.assert_is_in(&host.start_on_new_disk().unwrap());
}

/// v0.5.0 decodes the manifest before anything else, so it stops there.
#[test]
fn a_release_that_does_not_know_the_format_refuses_the_bucket() {
    let host = Host::new();
    let repo = host.start();
    History::new(&repo).save(&repo);
    repo.compact_sync(true).unwrap();
    drop(repo);
    let manifest = std::fs::read(Path::new(&host.bucket).join(MANIFEST_KEY)).unwrap();
    assert!(StorageManifest::decode(&manifest).is_err());
    StoredManifest::decode(&manifest).unwrap();

    let mut newer: serde_json::Value = serde_json::from_slice(&manifest).unwrap();
    newer["format"] = 4.into();
    let path = Path::new(&host.bucket).join(MANIFEST_KEY);
    std::fs::write(path, serde_json::to_vec(&newer).unwrap()).unwrap();
    let before = contents(&host);
    let error = host.start_on_new_disk().map(drop).unwrap_err();
    assert!(
        error.contains("format 4; a newer release wrote it"),
        "{error}"
    );
    assert!(contents(&host) == before);
}

/// The first compaction converts the checkpoint of an old release. The one
/// after the next has deleted it.
#[test]
fn a_compaction_converts_the_checkpoint_of_an_old_release() {
    let host = Host::new();
    let repo = host.start();
    let mut history = History::new(&repo);
    for _ in 0..3 {
        history.save(&repo);
    }
    let saved = snapshot(&repo, "agent", "saved", b"in a workspace");
    repo.compact_sync(true).unwrap();
    write_old_checkpoint(&repo, |payload| {
        payload.incomplete = None;
        payload.lossy = None;
    });
    drop(repo);
    let mut repo = host.start_on_new_disk().unwrap();
    for left in [1, 0] {
        assert!(count(&host, "checkpoints/") == 1);
        history.save(&repo);
        let done = repo.compact_sync(true).unwrap();
        assert_eq!(done.swept_checkpoints, 1 - left);
        assert_eq!(count(&host, "checkpoints/"), left);
        let checkpoint = repo.catalog.checkpoint();
        assert!(checkpoint.knows_completeness());
        let objects = checkpoint.manifest().unwrap().objects;
        assert_eq!(objects, checkpoint.objects().count());
        repo = host.start_on_new_disk().unwrap();
        history.assert_is_in(&repo);
        assert_eq!(read(&repo, &saved, "saved"), Ok(b"in a workspace".to_vec()));
    }
}

/// The host asks this before each compaction that it starts by its timer.
#[test]
fn a_checkpoint_of_an_old_release_is_converted_without_news() {
    let host = Host::new();
    let repo = host.start();
    let mut history = History::new(&repo);
    history.save(&repo);
    repo.compact_sync(true).unwrap();
    write_old_checkpoint(&repo, |_| ());
    let repo = host.start_on_new_disk().unwrap();
    assert!(repo.catalog.checkpoint().legacy_key().is_some());
    repo.compact_sync(true).unwrap();
    assert!(repo.catalog.checkpoint().legacy_key().is_none());
    history.assert_is_in(&host.start_on_new_disk().unwrap());
}

/// The old checkpoint does not say which entries are left. The conversion asks
/// for these only.
#[test]
fn a_conversion_does_not_ask_for_swept_entries() {
    let requests = |length: usize| {
        let host = Host::new();
        let repo = host.start();
        let mut history = History::new(&repo);
        for _ in 0..length {
            history.save(&repo);
        }
        repo.compact_sync(true).unwrap();
        write_old_checkpoint(&repo, |_| ());
        drop(repo);
        let repo = host.start();
        let before = bucket_requests(&repo);
        repo.compact_sync(true).unwrap();
        bucket_requests(&repo) - before
    };
    assert_eq!(requests(12), requests(2));
}

/// Every request reads the operation and the view of a head, so an open puts
/// them on the disk. A bucket of an old release may have no entry for them.
#[test]
fn an_open_has_the_heads_on_the_disk() {
    for entry_is_gone in [false, true] {
        let host = Host::new();
        let repo = host.start();
        let mut history = History::new(&repo);
        history.save(&repo);
        repo.compact_sync(true).unwrap();
        let head = to_hex(&history.parent);
        let operation = repo.get_operation_sync(&history.parent).unwrap();
        let (_, contents) = jj_tandem_jj::ids::operation_with_id(&operation).unwrap();
        let view = repo.get_view_sync(contents.view_id.as_bytes()).unwrap();
        if entry_is_gone {
            repo.bucket.delete(&wal_key(&head)).unwrap();
        }
        let cold = host.start_on_new_disk().unwrap();
        let on_disk = |directory: &str, id: &str| {
            std::fs::read(cold.op_store_path.join(directory).join(id)).ok()
        };
        assert_eq!(on_disk("operations", &head), Some(operation));
        assert_eq!(on_disk("views", &contents.view_id.hex()), Some(view));
        history.assert_is_in(&cold);
    }
}

/// Whether the repository has asked its host for a compaction since the last call.
fn is_told(repo: &Repository) -> bool {
    let told = repo.compaction_due();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    runtime.block_on(async {
        let told = tokio::time::timeout(Duration::from_millis(1), told.notified());
        told.await.is_ok()
    })
}

/// The host is told once, and the count starts again after the compaction.
#[test]
fn many_publishes_ask_for_a_compaction() {
    let host = Host::new();
    let repo = host.start();
    let is_told = || is_told(&repo);
    let mut history = History::new(&repo);
    while repo.compaction_tail().entries < 127 {
        history.save(&repo);
        assert!(history.saved.len() < 128);
    }
    assert!(!repo.is_compaction_due() && !is_told());
    history.save(&repo);
    assert!(repo.is_compaction_due() && is_told());
    assert!(repo.compaction_tail().bytes > 0);
    history.save(&repo);
    assert!(!is_told());
    repo.compact_sync(true).unwrap();
    assert!(!repo.is_compaction_due());
    assert_eq!(repo.compaction_tail().entries, 0);
    history.save(&repo);
    assert_eq!(repo.compaction_tail().entries, 1);
}

/// Each of these compactions is smaller than the run before it.
#[test]
fn runs_stay_few_when_each_compaction_is_smaller() {
    let host = Host::new();
    let repo = host.start();
    let mut history = History::new(&repo);
    for size in (1..=14).rev() {
        for _ in 0..size {
            history.save(&repo);
        }
        repo.compact_sync(true).unwrap();
    }
    let checkpoint = repo.catalog.checkpoint();
    let sizes: Vec<_> = checkpoint.runs().iter().map(|run| run.len()).collect();
    let limit = checkpoint.manifest().unwrap().objects.ilog2() as usize + 1;
    assert!(
        sizes.len() <= limit,
        "{} runs, limit {limit}: {sizes:?}",
        sizes.len()
    );
}

/// A workspace pointer whose commit can be read, but never packed.
#[test]
fn the_timer_finds_no_work_after_a_compaction() {
    let host = Host::new();
    let repo = host.start();
    let mut history = History::new(&repo);
    history.save(&repo);
    snapshot(&repo, "agent", "new", b"work");
    repo.compact_sync(true).unwrap();
    assert!(!repo.needs_background_compaction().unwrap());
    let before = contents(&host);
    repo.compact_sync(true).unwrap();
    assert!(contents(&host) == before);
}

/// Two hosts take turns to publish and compact with GC. Each cold open must
/// find all notes.
#[test]
fn two_hosts_take_turns_with_gc() {
    let host = Host::new();
    let a = host.start();
    let b = host.start_on_new_disk().unwrap();
    let mut history = History::new(&a);
    for round in 0..12 {
        let (first, second) = if round % 2 == 0 { (&a, &b) } else { (&b, &a) };
        history.save(first);
        first.compact_sync(true).unwrap();
        {
            let _guard = second.begin_publish("publish").unwrap();
            second.follow_new_index().unwrap();
        }
        history.save(second);
        if round % 3 == 0 {
            second.compact_sync(true).unwrap();
        }
        history.assert_is_in(&host.start_on_new_disk().unwrap());
    }
    for host in [&a, &b] {
        {
            let _guard = host.begin_publish("publish").unwrap();
            host.follow_new_index().unwrap();
        }
        history.assert_is_in(host);
    }
}

/// The bucket fails when the host looks whether there is work. The repository
/// asks again, and does not wait for the timer.
#[test]
fn a_turn_that_never_started_is_asked_for_again() {
    let host = Host::new();
    let repo = host.start();
    let mut history = History::new(&repo);
    while !repo.is_compaction_due() {
        history.save(&repo);
    }
    assert!(is_told(&repo));
    let manifest = Path::new(&host.bucket).join(MANIFEST_KEY);
    std::fs::create_dir_all(&manifest).unwrap();
    assert!(repo.needs_background_compaction().is_err());
    std::fs::remove_dir(&manifest).unwrap();
    for _ in 0..300 {
        history.save(&repo);
    }
    assert!(
        is_told(&repo),
        "{} entries wait",
        repo.compaction_tail().entries
    );
}

/// An entry below the checkpoint of an old release has an upload that the
/// checkpoint lacks. The first compaction packs it before it deletes the entry.
#[test]
fn a_conversion_packs_what_only_an_entry_below_the_old_checkpoint_has() {
    let host = Host::new();
    let repo = host.start();
    let note = upload_file(&repo, b"note");
    let (op, _) = save_note(&repo, &initial_op(&repo), 1, &note);
    save_note(&repo, &op.id, 2, &note);
    repo.compact_sync(false).unwrap();
    write_old_checkpoint(&repo, |payload| {
        payload.incomplete = None;
        payload.lossy = None;
    });
    let upload = upload_file(&repo, b"upload of another client");
    let key = wal_key(&to_hex(&op.id));
    let mut entry = WalEntry::decode(&repo.bucket.get(&key).unwrap().unwrap()).unwrap();
    entry.records.insert(
        0,
        jj_tandem_wal::WalRecord {
            kind: RecordKind::File,
            id: upload.clone(),
            data: b"upload of another client".to_vec(),
        },
    );
    repo.bucket
        .put_overwrite(&key, &entry.encode().unwrap())
        .unwrap();
    drop(repo);

    let repo = host.start_on_new_disk().unwrap();
    repo.compact_sync(true).unwrap();
    assert!(!repo.bucket.exists(&key).unwrap());
    let repo = host.start_on_new_disk().unwrap();
    assert_eq!(
        repo.get_object_sync("file", &upload).unwrap(),
        b"upload of another client"
    );
}
