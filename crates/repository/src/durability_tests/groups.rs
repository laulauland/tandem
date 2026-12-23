//! Publishes that come at the same time go to the bucket together. Each caller
//! gets the result of its own publish, and only after the bucket has it.

use super::compactions::pack_like_an_old_release;
use super::raw_objects::{raw_commit, upload_raw, with_header};
use super::*;
use crate::bucket::HOST_STAGING_MAX_BYTES;
use crate::{Caller, HostBusy, Lag, MissingObject, Peer};
use jj_tandem_storage::metrics::HostSample;
use proptest::prelude::*;
use std::sync::atomic::{AtomicUsize, Ordering};

/// One publish of a peer with this number, and the file that it must keep.
#[derive(Clone, Copy, Debug)]
enum Kind {
    Upload,
    Bookmark,
    Land,
}

struct Prepared {
    kind: Kind,
    number: u8,
    commit: String,
    operation: Vec<u8>,
}

fn content(number: u8) -> Vec<u8> {
    vec![number, 0, 0xff]
}

/// Upload all that the publish needs. All are based on the heads of now.
fn prepare(repo: &Repository, number: u8, kind: Kind) -> Prepared {
    let file = upload_file(repo, &content(number));
    let name = format!("file-{number}");
    let commit = upload_commit(repo, number + 1, None, &[(&name, &file)]);
    Prepared {
        operation: upload_operation(repo, &initial_op(repo), &commit).id,
        commit: to_hex(&commit),
        kind,
        number,
    }
}

impl Prepared {
    fn publish(&self, repo: &Repository, version: u64) -> anyhow::Result<()> {
        let caller = Caller {
            authority: ADMIN,
            peer: Peer {
                identity: "agent".to_string(),
                workspace: format!("peer-{}", self.number),
            },
        };
        match self.kind {
            Kind::Upload => {
                let workspace = Some(caller.peer.workspace.clone());
                let answer =
                    repo.update_op_heads_sync(self.operation.clone(), version, workspace, caller)?;
                assert!(answer.ok, "an old version is no reason to refuse");
            }
            Kind::Bookmark => {
                repo.set_bookmark_sync(&format!("b{}", self.number), &self.commit, caller)?;
            }
            Kind::Land => {
                let request = LandRequest {
                    source: self.commit.clone(),
                    target_bookmark: None,
                    allow_conflicts: None,
                    message: None,
                };
                repo.land_sync(request, caller)?;
            }
        }
        Ok(())
    }

    /// The exact file, wherever this kind of publish must have put it.
    #[track_caller]
    fn assert_kept(&self, cold: &Repository) {
        let name = format!("file-{}", self.number);
        let bookmark = format!("b{}", self.number);
        let revs = match self.kind {
            Kind::Upload => vec![self.commit.as_str()],
            Kind::Bookmark => vec![self.commit.as_str(), &bookmark],
            Kind::Land => vec!["main"],
        };
        for rev in revs {
            assert_eq!(read(cold, rev, &name), Ok(content(self.number)), "{rev}");
        }
        if matches!(self.kind, Kind::Upload) {
            let state = cold.get_heads_sync().unwrap();
            let peer = format!("peer-{}", self.number);
            assert_eq!(state.workspace_heads[&peer], to_hex(&self.operation));
        }
    }
}

/// Publish `first`, stop it at the bucket, let `rest` wait for it, call
/// `between`, and go on. Returns the results in this order.
fn publish_together(
    repo: &Repository,
    faults: &FaultPoints,
    first: &Prepared,
    rest: &[Prepared],
    between: impl FnOnce(),
) -> Vec<anyhow::Result<()>> {
    let version = repo.get_heads_sync().unwrap().version;
    let answered = AtomicUsize::new(0);
    let publish = |prepared: &Prepared| {
        let result = prepared.publish(repo, version);
        answered.fetch_add(1, Ordering::SeqCst);
        result
    };
    let publish = &publish;
    faults.hold_next_wal_write();
    std::thread::scope(|scope| {
        let first = scope.spawn(move || publish(first));
        faults.wait_for_held_wal_write();
        let rest: Vec<_> = rest
            .iter()
            .enumerate()
            .map(|(before, prepared)| {
                let thread = scope.spawn(move || publish(prepared));
                while repo.lane.waiting() <= before {
                    std::thread::yield_now();
                }
                thread
            })
            .collect();
        assert_eq!(answered.load(Ordering::SeqCst), 0, "answered too early");
        between();
        faults.release_wal_write();
        std::iter::once(first)
            .chain(rest)
            .map(|thread| thread.join().unwrap())
            .collect()
    })
}

fn start(host: &Host) -> (Repository, Arc<FaultPoints>) {
    let faults = Arc::new(FaultPoints::default());
    (host.start_with(faults.clone()), faults)
}

#[test]
fn sixteen_publishes_of_one_version_take_one_index_write() {
    let host = Host::new();
    let (repo, faults) = start(&host);
    let first = prepare(&repo, 0, Kind::Upload);
    let rest: Vec<_> = (1..=16)
        .map(|number| {
            let kinds = [Kind::Upload, Kind::Land, Kind::Upload, Kind::Bookmark];
            prepare(&repo, number, kinds[number as usize % 4])
        })
        .collect();
    let before = index(&repo).version;

    let results = publish_together(&repo, &faults, &first, &rest, || {});

    for result in results {
        result.unwrap();
    }
    let after = index(&repo);
    assert_eq!(after.version, before + 2, "one write for all that waited");
    assert_eq!(after.op_heads, repo.get_heads_sync().unwrap().heads);
    assert_eq!(after.op_heads.len(), 1);
    drop(repo);
    let cold = host.start_on_new_disk().unwrap();
    for prepared in rest.iter().chain([&first]) {
        prepared.assert_kept(&cold);
    }
}

/// Every entry of the group counts, not one for the group.
#[test]
fn a_group_counts_each_of_its_entries_for_the_next_compaction() {
    let host = Host::new();
    let (repo, faults) = start(&host);
    repo.compact_sync(true).unwrap();
    assert_eq!(repo.compaction_tail().entries, 0);
    let mut largest = 0;
    for round in 0..5 {
        let first = prepare(&repo, round, Kind::Upload);
        // Each round moves the same bookmarks.
        let rest: Vec<_> = (1..=32)
            .map(|number| Prepared {
                commit: first.commit.clone(),
                ..prepare(&repo, number, Kind::Bookmark)
            })
            .collect();
        assert!(!repo.is_compaction_due(), "{:?}", repo.compaction_tail());
        let before = repo.compaction_tail().entries;
        let results = publish_together(&repo, &faults, &first, &rest, || {});
        results.into_iter().for_each(|result| result.unwrap());
        largest = largest.max(repo.compaction_tail().entries - before);
        if repo.is_compaction_due() {
            break;
        }
    }
    assert!(repo.is_compaction_due());
    assert!(largest >= 32, "{largest}");
    let cold = host.start_on_new_disk().unwrap();
    assert_eq!(repo.compaction_tail(), cold.uncompacted().unwrap());

    repo.compact_sync(true).unwrap();
    assert!(!repo.is_compaction_due());
    assert_eq!(repo.compaction_tail().entries, 0);
}

/// A group is in the cut with all of its entries or with none of them.
#[test]
fn a_compaction_beside_groups_takes_whole_groups() {
    let host = Host::new();
    let (repo, faults) = start(&host);
    let group = |from: u8| -> (Prepared, Vec<Prepared>) {
        let kinds = [Kind::Upload, Kind::Land, Kind::Bookmark];
        let mut numbers = from..from + 6;
        let first = prepare(&repo, numbers.next().unwrap(), Kind::Upload);
        let rest = numbers.map(|n| prepare(&repo, n, kinds[n as usize % 3]));
        (first, rest.collect())
    };
    let publish = |(first, rest): &(Prepared, Vec<Prepared>), between: &dyn Fn()| {
        let results = publish_together(&repo, &faults, first, rest, between);
        results.into_iter().for_each(|result| result.unwrap());
    };
    let groups = [0, 10, 20].map(group);
    let compact = || repo.compact_sync(true).unwrap();
    std::thread::scope(|scope| {
        publish(&groups[0], &|| {});
        let of_first_group = repo.compaction_tail();
        // The second group comes after the cut.
        faults.hold_next_compaction();
        let compaction = scope.spawn(compact);
        faults.wait_for_held_compaction();
        publish(&groups[1], &|| {});
        let of_both_groups = repo.compaction_tail();
        faults.release_compaction();
        compaction.join().unwrap();
        let left = repo.compaction_tail();
        assert_eq!(
            left.entries,
            of_both_groups.entries - of_first_group.entries
        );
        assert_eq!(left.bytes, of_both_groups.bytes - of_first_group.bytes);
        let cold = host.start_on_new_disk().unwrap();
        assert_eq!(left, cold.uncompacted().unwrap());

        // The next one starts while the third group has the lock.
        let started = AtomicUsize::new(0);
        std::thread::scope(|inner| {
            publish(&groups[2], &|| {
                inner.spawn(|| {
                    started.fetch_add(1, Ordering::SeqCst);
                    compact()
                });
                while started.load(Ordering::SeqCst) == 0 {
                    std::thread::yield_now();
                }
            });
        });
    });
    drop(repo);
    let cold = host.start_on_new_disk().unwrap();
    for prepared in groups
        .iter()
        .flat_map(|(first, rest)| rest.iter().chain([first]))
    {
        prepared.assert_kept(&cold);
    }
}

/// An operation with these commits and one that nobody uploaded.
fn without_a_commit(repo: &Repository, number: u8, parent: &[u8], commits: &[&[u8]]) -> Prepared {
    let mut head_ids: Vec<_> = commits.iter().map(|id| id.to_vec()).collect();
    head_ids.push(vec![7; 20]);
    let view = protos::simple_op_store::View {
        head_ids,
        ..Default::default()
    };
    let operation = protos::simple_op_store::Operation {
        view_id: repo.put_view_sync(&view.encode_to_vec()).unwrap(),
        parents: vec![parent.to_vec()],
        metadata: Some(made_now()),
        ..Default::default()
    };
    Prepared {
        kind: Kind::Upload,
        number,
        commit: String::new(),
        operation: repo.put_operation_sync(&operation.encode_to_vec()).unwrap(),
    }
}

#[test]
fn one_bad_publish_does_not_fail_the_ones_beside_it() {
    let host = Host::new();
    let (repo, faults) = start(&host);
    let [first, a, b] = [0, 1, 2].map(|number| prepare(&repo, number, Kind::Upload));
    let bad = without_a_commit(&repo, 3, &initial_op(&repo), &[]);

    let rest = [a, bad, b];

    let results = publish_together(&repo, &faults, &first, &rest, || {});

    let is_ok: Vec<_> = results.iter().map(Result::is_ok).collect();
    assert_eq!(is_ok, [true, true, false, true]);
    let error = results[2].as_ref().unwrap_err();
    assert!(error.is::<MissingObject>(), "{error:#}");
    drop(repo);
    let cold = host.start_on_new_disk().unwrap();
    for prepared in [&first, &rest[0], &rest[2]] {
        prepared.assert_kept(&cold);
    }
}

/// One entry of the group fails, the others are written. Nobody is told that it
/// worked, and one of them alone can come again.
#[test]
fn a_group_whose_entry_fails_publishes_nothing_and_each_can_repeat() {
    let host = Host::new();
    let (repo, faults) = start(&host);
    let [first, a, b] = [0, 1, 2].map(|number| prepare(&repo, number, Kind::Upload));
    let before = index(&repo).version;
    let rest = [a, b];

    let results = publish_together(&repo, &faults, &first, &rest, || faults.fail_wal_writes(1));

    // The first entry was already on its way, so the group after it fails.
    results[0].as_ref().unwrap();
    for result in &results[1..] {
        let error = result.as_ref().unwrap_err();
        assert!(error.is::<HostBusy>(), "{error:#}");
    }
    assert_eq!(index(&repo).version, before + 1);
    let [_, b] = rest;
    b.publish(&repo, before).unwrap();
    drop(repo);
    let cold = host.start_on_new_disk().unwrap();
    first.assert_kept(&cold);
    b.assert_kept(&cold);
}

/// The bucket confirms no write, and the index does not move. Then the write
/// arrives after all.
#[test]
fn an_index_write_that_arrives_late_loses_nothing() {
    let host = Host::new();
    let (repo, faults) = start(&host);
    let [late, next] = [0, 1].map(|number| prepare(&repo, number, Kind::Upload));
    let before = index(&repo);
    faults.fail_index_writes(3);
    let error = late.publish(&repo, before.version).unwrap_err();
    assert!(error.is::<HostBusy>(), "{error:#}");
    assert_eq!(repo.lag(), None);
    let id = to_hex(&late.operation);
    let arrived = IndexObject {
        version: before.version + 1,
        op_heads: vec![id.clone()],
        workspace_heads: [("peer-0".to_string(), id)].into(),
    };
    repo.bucket
        .put_overwrite(INDEX_KEY, &arrived.encode().unwrap())
        .unwrap();

    next.publish(&repo, before.version).unwrap();

    assert_eq!(index(&repo).version, before.version + 2);
    drop(repo);
    let cold = host.start_on_new_disk().unwrap();
    late.assert_kept(&cold);
    next.assert_kept(&cold);
}

/// A client repeats a publish whose answer it did not get, and by then it has
/// published more on top. The repeat must not bring the old state back.
#[test]
fn a_repeat_in_the_same_group_does_not_become_a_head_again() {
    let host = Host::new();
    let (repo, faults) = start(&host);
    let [first, below, mut above] = [0, 1, 2].map(|number| prepare(&repo, number, Kind::Upload));
    let commit = from_hex(&above.commit).unwrap();
    above.operation = upload_operation(&repo, &below.operation, &commit).id;
    let repeat = Prepared {
        commit: below.commit.clone(),
        operation: below.operation.clone(),
        ..below
    };
    let mut heads = [&first, &above].map(|prepared| to_hex(&prepared.operation));
    heads.sort();
    // The heads stay as they are, for the test to see.
    faults.fail_derived_head_wal(true);

    let results = publish_together(&repo, &faults, &first, &[below, above, repeat], || {});

    assert!(results.iter().all(Result::is_ok), "{results:?}");
    assert_eq!(index(&repo).op_heads, heads);
}

/// Only the merge of the server fails. It can be made again from its parents,
/// so everybody gets their publish.
#[test]
fn a_merge_that_cannot_be_stored_leaves_the_heads_side_by_side() {
    let host = Host::new();
    let (repo, faults) = start(&host);
    let [one, other] = [0, 1].map(|number| prepare(&repo, number, Kind::Upload));
    let mut heads = [&one, &other].map(|prepared| to_hex(&prepared.operation));
    faults.fail_derived_head_wal(true);

    one.publish(&repo, 0).unwrap();
    assert_eq!(index(&repo).op_heads, heads[..1], "nothing to merge yet");
    other.publish(&repo, 0).unwrap();

    heads.sort();
    assert_eq!(index(&repo).op_heads, heads);
    drop(repo);
    let cold = host.start_on_new_disk().unwrap();
    one.assert_kept(&cold);
    other.assert_kept(&cold);
}

/// Only one entry has the original of the shared parent, and a replay may take
/// the entries of siblings in any order. The publishes that would have brought
/// it first fail: one for a missing commit, one for want of memory.
#[test]
fn siblings_on_a_repaired_git_commit_survive_disk_loss() {
    let host = Host::new();
    let repo = host.start();
    let file = upload_file(&repo, b"note");
    let with_note = |repo: &Repository, change, parent, file: &[u8]| {
        let commit = upload_commit(repo, change, parent, &[("note", file)]);
        with_header(raw_commit(repo, &commit), b"encoding x")
    };
    let above = |repo: &Repository, change, parent| with_note(repo, change, parent, &file);
    let raw_parent = above(&repo, 1, None);
    let parent = upload_raw(&repo, &raw_parent);
    let raw_child = above(&repo, 2, Some(&parent));
    let child = upload_raw(&repo, &raw_child);
    let op = upload_operation(&repo, &initial_op(&repo), &child);
    publish(&repo, &op);
    repo.compact_sync(true).unwrap();
    pack_like_an_old_release(&repo);
    drop(repo);

    let faults = Arc::new(FaultPoints::default());
    let repo = Repository::new_with_faults(
        &settings(),
        host.root.path().join("other"),
        Some(&host.bucket),
        faults.clone(),
    )
    .unwrap();
    // The server learns what the bucket lacks before a client brings it.
    save_note(&repo, &op.id, 90, &file);
    let siblings: Vec<Prepared> = (0..5)
        .map(|number| {
            let commit = upload_raw(&repo, &above(&repo, 10 + number, Some(&child)));
            Prepared {
                kind: Kind::Upload,
                number,
                operation: upload_operation(&repo, &op.id, &commit).id,
                commit: to_hex(&commit),
            }
        })
        .collect();
    upload_raw(&repo, &raw_child);
    upload_raw(&repo, &raw_parent);
    let first = prepare(&repo, 20, Kind::Upload);
    let bad = without_a_commit(
        &repo,
        21,
        &op.id,
        &[&from_hex(&siblings[0].commit).unwrap()],
    );
    let large = upload_file(&repo, &vec![7; 1024 * 1024]);
    let large = upload_raw(&repo, &with_note(&repo, 22, Some(&child), &large));
    let large = Prepared {
        kind: Kind::Upload,
        number: 22,
        operation: upload_operation(&repo, &op.id, &large).id,
        commit: to_hex(&large),
    };
    let rest: Vec<_> = [bad, large].into_iter().chain(siblings).collect();
    let others = HOST_STAGING_MAX_BYTES - 512 * 1024;

    let mut results = publish_together(&repo, &faults, &first, &rest, || {
        repo.staging_budget().reserve(others).unwrap();
    });

    repo.staging_budget().release(others);
    let good = results.split_off(3);
    results.remove(0).unwrap();
    let errors: Vec<_> = results.into_iter().map(Result::unwrap_err).collect();
    assert!(errors[0].is::<MissingObject>(), "{:#}", errors[0]);
    let is_full = matches!(errors[1].downcast_ref(), Some(HostBusy::BudgetFull(_)));
    assert!(is_full, "{:#}", errors[1]);
    for result in good {
        result.unwrap();
    }
    let siblings = &rest[2..];
    let cold = host.start_on_new_disk().unwrap();
    for sibling in siblings {
        assert_eq!(read(&cold, &sibling.commit, "note"), Ok(b"note".to_vec()));
    }
    for (id, raw) in [(&parent, &raw_parent), (&child, &raw_child)] {
        assert_eq!(&raw_commit(&cold, id), raw);
    }
}

/// The leader does the work of all. Its panic must not leave them waiting.
#[test]
fn a_panic_of_the_leader_answers_everyone() {
    let host = Host::new();
    let (repo, _) = start(&host);
    let repo = repo.with_name("app");
    let shows = |line: &str| {
        let page = repo.metrics().render(HostSample::default());
        assert!(page.contains(line), "{line} is not in {page}");
    };
    prepare(&repo, 1, Kind::Upload).publish(&repo, 0).unwrap();
    for phase in ["plan", "store", "write", "apply"] {
        let line = format!("tandem_publish_phase_seconds_count{{phase=\"{phase}\"}} 1");
        shows(&line);
    }
    shows("tandem_publish_lane_closed{repository=\"app\"} 0");
    let prepared = prepare(&repo, 0, Kind::Upload);
    let result = repo.publish(
        Peer::default(),
        crate::group::Turn::Upload,
        |_, _| -> anyhow::Result<()> { panic!("expected by the test") },
    );
    let error = result.map(drop).unwrap_err();
    assert_eq!(error.downcast_ref(), Some(&HostBusy::Closed));
    assert_eq!(repo.lag(), Some(Lag::Poisoned));
    let error = prepared.publish(&repo, 0).unwrap_err();
    assert_eq!(error.downcast_ref(), Some(&HostBusy::Closed));
    shows("tandem_publish_lane_closed{repository=\"app\"} 1");
    shows("tandem_publish_rejected_total{repository=\"app\",reason=\"closed\"} 1");
}

/// The group in progress has 32 members and more publishes wait when the
/// server panics after `step`. Everybody gets an answer that is true for the
/// bucket, and after a restart everybody can come again.
#[track_caller]
fn assert_true_answers_after_a_panic(step: &'static str, expected: &str, is_published: bool) {
    let host = Host::new();
    let (repo, faults) = start(&host);
    let first = prepare(&repo, 0, Kind::Upload);
    let numbers = 1..=35;
    let rest: Vec<_> = numbers
        .map(|number| prepare(&repo, number, Kind::Upload))
        .collect();
    let before = index(&repo).version;

    let results = publish_together(&repo, &faults, &first, &rest, || {
        faults.panic_after(step, 1);
    });

    results[0].as_ref().unwrap();
    let errors = results[1..]
        .iter()
        .map(|result| result.as_ref().unwrap_err());
    let closed = format!("nothing was published: {}", HostBusy::Closed);
    for (at, error) in errors.enumerate() {
        let expected = if at < 32 { expected } else { &closed };
        let text = format!("{error:#}");
        assert!(text.starts_with(expected), "{at}: {text}");
        let denies = text.contains("nothing was published");
        assert_eq!(denies, at >= 32 || !is_published, "{at}: {text}");
    }
    assert_eq!(repo.lag(), Some(Lag::Poisoned));
    let written = if is_published { 2 } else { 1 };
    assert_eq!(index(&repo).version, before + written);
    drop(repo);
    let repo = host.start();
    if is_published {
        rest[..32]
            .iter()
            .for_each(|prepared| prepared.assert_kept(&repo));
    }
    for prepared in &rest {
        prepared.publish(&repo, 0).unwrap();
    }
    drop(repo);
    let cold = host.start_on_new_disk().unwrap();
    for prepared in rest.iter().chain([&first]) {
        prepared.assert_kept(&cold);
    }
}

#[test]
fn a_panic_after_the_entries_is_no_publish() {
    assert_true_answers_after_a_panic("store", "nothing was published", false);
}

#[test]
fn a_panic_after_the_index_write_leaves_the_result_open() {
    assert_true_answers_after_a_panic("write", "it is not known", true);
}

#[test]
fn a_panic_after_the_local_heads_says_that_it_was_published() {
    assert_true_answers_after_a_panic("apply", "this was published", true);
}

/// One publish needs more memory than other repositories leave. The small ones
/// beside it have room.
#[test]
fn a_publish_too_large_for_the_free_memory_fails_alone() {
    let host = Host::new();
    let (repo, faults) = start(&host);
    let [first, small, mut large, other] =
        [0, 1, 2, 3].map(|number| prepare(&repo, number, Kind::Upload));
    let file = upload_file(&repo, &vec![7; 1024 * 1024]);
    let commit = upload_commit(&repo, 9, None, &[("large", &file)]);
    large.operation = upload_operation(&repo, &initial_op(&repo), &commit).id;
    let others = HOST_STAGING_MAX_BYTES - 512 * 1024;
    let rest = [small, large, other];

    let results = publish_together(&repo, &faults, &first, &rest, || {
        repo.staging_budget().reserve(others).unwrap();
    });

    let is_ok: Vec<_> = results.iter().map(Result::is_ok).collect();
    assert_eq!(is_ok, [true, true, false, true]);
    let error = results[2].as_ref().unwrap_err();
    let is_full = matches!(error.downcast_ref(), Some(HostBusy::BudgetFull(_)));
    assert!(is_full, "{error:#}");
    rest[1].publish(&repo, 0).unwrap_err();
    repo.staging_budget().release(others);
    rest[1].publish(&repo, 0).unwrap();
}

/// The bucket holds the group, but its reply is lost and this host cannot follow
/// the index. Nobody may hear that nothing was published.
#[test]
fn a_publish_that_may_have_arrived_is_never_denied() {
    let host = Host::new();
    let (repo, faults) = start(&host);
    let [first, a, b] = [0, 1, 2].map(|number| prepare(&repo, number, Kind::Upload));
    let before = index(&repo).version;
    let manifest = Path::new(&host.bucket).join("manifest/v2.json");
    let rest = [a, b];

    let results = publish_together(&repo, &faults, &first, &rest, || {
        // The first publish has written its entry, so its reply is number 1.
        faults.lose_index_reply(2);
        std::fs::create_dir_all(manifest.parent().unwrap()).unwrap();
        std::fs::write(&manifest, b"damaged").unwrap();
    });

    std::fs::remove_file(&manifest).unwrap();
    results[0].as_ref().unwrap();
    assert_eq!(index(&repo).version, before + 2);
    for result in &results[1..] {
        let error = result.as_ref().unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("it is not known"), "{text}");
        assert!(!text.contains("nothing was published"), "{text}");
        assert!(error.is::<HostBusy>(), "it can come again: {text}");
    }
    drop(repo);
    let cold = host.start_on_new_disk().unwrap();
    for prepared in rest.iter().chain([&first]) {
        prepared.assert_kept(&cold);
    }
}

/// Each land that comes after an upload would have to merge its head first.
#[test]
fn a_mixed_group_needs_one_merge() {
    let host = Host::new();
    let (repo, faults) = start(&host);
    let first = prepare(&repo, 0, Kind::Upload);
    let rest: Vec<_> = (1..=8)
        .map(|number| {
            prepare(
                &repo,
                number,
                [Kind::Land, Kind::Upload][number as usize % 2],
            )
        })
        .collect();

    let results = publish_together(&repo, &faults, &first, &rest, || {});

    results.into_iter().for_each(|result| result.unwrap());
    let mut below = repo.op_head_ids().unwrap();
    let mut merges = std::collections::HashSet::new();
    while let Some(id) = below.pop() {
        let operation = repo.operation(&id).unwrap();
        if operation.metadata().description == "reconcile divergent operations" {
            merges.insert(id);
        }
        below.extend(operation.parent_ids().iter().cloned());
    }
    assert_eq!(merges.len(), 1);
}

#[derive(Clone, Copy, Debug)]
enum Fault {
    Entries(u64),
    IndexWrites(u64),
    IndexRaces(u64),
    IndexReply,
    Merge,
    Reconcile,
    Local(CrashWindow),
    Crash(CrashWindow),
}

impl Fault {
    fn arm(self, faults: &FaultPoints) {
        match self {
            Self::Entries(count) => faults.fail_wal_writes(count),
            Self::IndexWrites(count) => faults.fail_index_writes(count),
            Self::IndexRaces(count) => faults.set_index_cas_conflicts(count),
            Self::IndexReply => faults.lose_index_reply(1),
            Self::Merge => faults.fail_derived_head_wal(true),
            Self::Reconcile => faults.fail_reconciles(1),
            Self::Local(window) => faults.fail_at(Some(window)),
            Self::Crash(window) => faults.crash_at(Some(window)),
        }
    }
}

fn fault() -> impl Strategy<Value = Option<Fault>> {
    let window = || prop::sample::select(CrashWindow::ALL.to_vec());
    prop::option::weighted(
        0.8,
        prop_oneof![
            (1..3u64).prop_map(Fault::Entries),
            (1..5u64).prop_map(Fault::IndexWrites),
            (1..5u64).prop_map(Fault::IndexRaces),
            Just(Fault::IndexReply),
            Just(Fault::Merge),
            Just(Fault::Reconcile),
            window().prop_map(Fault::Local),
            window().prop_map(Fault::Crash),
        ],
    )
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, max_shrink_iters: 200, ..Default::default() })]

    /// Whatever fails in a group, also with a compaction beside it, an empty disk
    /// has every file that was acknowledged, and everyone who was refused can come
    /// again.
    #[test]
    fn a_group_keeps_what_it_acknowledged(
        kinds in prop::collection::vec(
            prop::sample::select(vec![Kind::Upload, Kind::Bookmark, Kind::Land]), 2..7),
        fault in fault(),
        has_compaction in any::<bool>(),
    ) {
        let host = Host::new();
        let (repo, faults) = start(&host);
        let prepared: Vec<_> = (0..).zip(&kinds).map(|(n, kind)| prepare(&repo, n, *kind)).collect();
        let publish = || publish_together(&repo, &faults, &prepared[0], &prepared[1..], || {
            if let Some(fault) = fault {
                fault.arm(&faults);
            }
        });
        let results = std::thread::scope(|scope| {
            if !has_compaction {
                return publish();
            }
            faults.hold_next_compaction();
            let compaction = scope.spawn(|| repo.compact_sync(true));
            faults.wait_for_held_compaction();
            let results = publish();
            faults.release_compaction();
            let compacted = compaction.join().unwrap();
            assert!(fault.is_some() || compacted.is_ok(), "{compacted:?}");
            results
        });
        let is_all_ok = results.iter().all(Result::is_ok);
        prop_assert!(fault.is_some() || is_all_ok);
        let counted = (is_all_ok && !faults.halted()).then(|| repo.compaction_tail());
        drop(repo);
        let cold = host.start_on_new_disk().unwrap();
        if let Some(counted) = counted {
            prop_assert_eq!(counted, cold.uncompacted().unwrap());
        }
        for (prepared, _) in prepared.iter().zip(&results).filter(|(_, result)| result.is_ok()) {
            prepared.assert_kept(&cold);
        }
        drop(cold);

        let repo = host.start();
        for prepared in &prepared {
            if matches!(prepared.kind, Kind::Upload) {
                prepared.publish(&repo, 0).unwrap();
            }
        }
        drop(repo);
        let cold = host.start_on_new_disk().unwrap();
        for prepared in &prepared {
            if matches!(prepared.kind, Kind::Upload) {
                prepared.assert_kept(&cold);
            }
        }
    }
}
