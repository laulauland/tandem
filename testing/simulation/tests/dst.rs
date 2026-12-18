//! Deterministic simulation: generated schedules against every invariant.
//!
//! `pinned_seeds` runs the schedules that have failed
//! before, so a fixed bug stays fixed. `fresh_seeds` runs schedules nobody has
//! seen, so new bugs have somewhere to come from. Fixed
//! schedules that walk a named window point by point — the durability order,
//! and the two windows in which the server is holding objects no entry has
//! carried — because the generator reaches those by chance and "by chance" is
//! not a coverage claim.
//!
//! Generated schedules end with one publish to drain
//! whatever is staged, then the server's disk is thrown away and everything is
//! read back out of the bucket alone. See `schedule::close`.
//! Abandoned-publish regressions instead cold-restart immediately, without a
//! draining publish that could repair the missing durability being tested.
//!
//! When any of them fails it prints the seed, and that seed is the whole
//! reproducer: add it to the pinned list and the failure is a regression test.
//!
//! Each test fans its cases out over a few threads. A case is a whole cluster —
//! a server, its bucket and its agents — and cases share nothing, so running
//! them one after another only makes the suite slower.

use jj_tandem_test_support as support;
use pollster::FutureExt as _;

use support::schedule;

/// How many cases run at once inside one test. Each case is a server with its
/// own runtime, so this is a memory and scheduler budget, not a target.
const LANES: usize = 6;

/// Seeds worth keeping. Add the seed a failure printed, above the line that
/// says what it caught.
///
/// The set is chosen so that the rarer steps are in it rather than near it:
/// 1 and 2 cold-restart, 5 and 8 land an object between two attempts of a
/// retried publish, 6 and 9 make a bucket refuse a WAL entry. Those three steps
/// each come up on a few percent of rolls, so a pinned set that did not name
/// them would exercise them only sometimes — and the deterministic cases below
/// pin the invariants, not the schedules that reach them.
const PINNED_SEEDS: [u64; 14] = [1, 2, 3, 5, 6, 8, 9, 13, 21, 34, 55, 89, 144, 233];

/// An unindexed WAL is not replay ancestry. Another workspace must not depend
/// on its failed publisher ever retrying before its own bytes become durable.
#[test]
fn an_abandoned_publish_does_not_strand_another_workspaces_uploads() -> anyhow::Result<()> {
    abandoned_publish(false)
}

#[test]
fn an_index_write_failure_does_not_strand_another_workspaces_uploads() -> anyhow::Result<()> {
    abandoned_publish(true)
}

/// An operation file is the replay stop sentinel. Corrupt framing must be
/// rejected before writing it, or a second boot may skip unfinished ancestry.
#[test]
fn a_failed_ancestor_replay_cannot_be_skipped_on_the_next_boot() -> anyhow::Result<()> {
    use jj_tandem_wal::{IndexObject, RecordKind, WalEntry, WalRecord, INDEX_KEY};
    use support::{agent::Agent, cluster::Cluster, oracle};

    let mut cluster = Cluster::start()?;
    let mut agent = Agent::join(&cluster, "recovery")?;
    let ancestor_bytes = b"ancestor file survives repair\n".to_vec();
    let ancestor_commit = agent.commit_files(
        &[("ancestor.txt".to_string(), ancestor_bytes.clone())],
        "ancestor",
    )?;
    let ancestor = oracle::api_heads(&cluster)?
        .heads
        .into_iter()
        .next()
        .unwrap();
    let tip_bytes = b"tip file survives repair\n".to_vec();
    let tip_commit = agent.commit_files(&[("tip.txt".to_string(), tip_bytes.clone())], "tip")?;
    let index = IndexObject::decode(&std::fs::read(cluster.bucket.join(INDEX_KEY))?)?;
    assert!(
        !index.op_heads.contains(&ancestor),
        "corrupt an ancestor, not the tip"
    );
    let key = cluster.bucket.join(jj_tandem_wal::wal_key(&ancestor));
    let original = std::fs::read(&key)?;
    let mut corrupt = WalEntry::decode(&original)?;
    let operation = corrupt.records.pop().unwrap();
    assert_eq!(operation.kind, RecordKind::Operation);
    corrupt.records.insert(0, operation);
    corrupt.records.push(WalRecord {
        kind: RecordKind::File,
        id: vec![0; 20],
        data: b"does not hash to the recorded file id".to_vec(),
    });
    std::fs::write(&key, corrupt.encode()?)?;

    assert!(
        cluster.cold_restart().is_err(),
        "corrupt ancestry must fail cold recovery"
    );
    let metadata_path = cluster.repo.join(".jj/repo/tandem/heads.json");
    let metadata: serde_json::Value = serde_json::from_slice(&std::fs::read(&metadata_path)?)?;
    assert!(metadata["version"].as_u64().unwrap() < index.version);
    assert!(
        cluster.restart().is_err(),
        "a second boot must not skip an incompletely replayed ancestor"
    );
    let metadata: serde_json::Value = serde_json::from_slice(&std::fs::read(&metadata_path)?)?;
    assert!(metadata["version"].as_u64().unwrap() < index.version);

    std::fs::write(&key, original)?;
    cluster.restart()?;
    let snapshot = agent.snapshot()?;
    assert_eq!(
        snapshot.read_file(&ancestor_commit, "ancestor.txt")?,
        ancestor_bytes
    );
    assert_eq!(snapshot.read_file(&tip_commit, "tip.txt")?, tip_bytes);
    Ok(())
}

/// A cold materialization creates a disposable jj head before replay. If that
/// process dies after applying one WAL entry, the next process must still know
/// that the local initializer was never part of durable history.
#[test]
fn interrupted_cold_recovery_does_not_publish_its_initializer() -> anyhow::Result<()> {
    use support::{agent::Agent, cluster::Cluster, oracle};

    let mut cluster = Cluster::start()?;
    let mut agent = Agent::join(&cluster, "replacement")?;
    agent.commit_files(
        &[("before.txt".to_string(), b"before replacement\n".to_vec())],
        "before replacement",
    )?;

    cluster.stop();
    std::fs::remove_dir_all(&cluster.repo)?;
    std::fs::create_dir_all(&cluster.repo)?;
    jj_lib::workspace::Workspace::init_colocated_git(
        &support::test_settings()?,
        &cluster.repo,
        jj_lib::ref_name::WorkspaceName::DEFAULT,
        gix_hash::Kind::Sha1,
    )
    .block_on()?;
    std::fs::write(cluster.repo.join(".tandem-initializing"), b"initializing\n")?;
    cluster.restart()?;
    assert!(
        !cluster.repo.join(".tandem-initializing").exists(),
        "a recognized interrupted initialization must be replaced completely"
    );

    cluster.stop();
    std::fs::remove_dir_all(&cluster.repo)?;
    std::fs::create_dir_all(&cluster.repo)?;
    cluster.faults.fail_after_replay_apply(1);
    assert!(
        cluster.restart().is_err(),
        "the first cold recovery must stop after applying one WAL entry"
    );
    assert!(
        cluster
            .repo
            .join(".jj/repo/tandem/bootstrap-heads.json")
            .is_file(),
        "the disposable initializer identity must survive the interrupted process"
    );

    cluster.restart()?;
    agent.commit_files(
        &[("after.bin".to_string(), b"after replacement\0\xff".to_vec())],
        "after replacement",
    )?;
    cluster.cold_restart()?;
    oracle::check(
        &cluster,
        &[agent],
        "interrupted recovery and replacement publish",
    )?;
    Ok(())
}

#[test]
fn an_existing_head_marker_cannot_hide_a_missing_indexed_operation() -> anyhow::Result<()> {
    use jj_tandem_wal::{IndexObject, INDEX_KEY};
    use support::{agent::Agent, cluster::Cluster};

    let mut cluster = Cluster::start()?;
    let mut agent = Agent::join(&cluster, "missing-head")?;
    let content = b"recover after restoring the indexed operation\n".to_vec();
    let commit = agent.commit_files(&[("file.txt".to_string(), content.clone())], "published")?;
    cluster.stop();
    let index_path = cluster.bucket.join(INDEX_KEY);
    let mut index = IndexObject::decode(&std::fs::read(&index_path)?)?;
    let operation_path = cluster
        .repo
        .join(".jj/repo/op_store/operations")
        .join(&index.op_heads[0]);
    let operation_bytes = std::fs::read(&operation_path)?;
    std::fs::remove_file(&operation_path)?;
    index.version += 1;
    std::fs::write(&index_path, index.encode()?)?;

    assert!(
        cluster.restart().is_err(),
        "head markers must not bypass materialization checks"
    );
    let metadata: serde_json::Value = serde_json::from_slice(&std::fs::read(
        cluster.repo.join(".jj/repo/tandem/heads.json"),
    )?)?;
    assert!(metadata["version"].as_u64().unwrap() < index.version);
    std::fs::write(&operation_path, operation_bytes)?;
    cluster.restart()?;
    assert_eq!(agent.snapshot()?.read_file(&commit, "file.txt")?, content);
    Ok(())
}

#[test]
fn malformed_indexed_heads_cannot_replace_the_repository() -> anyhow::Result<()> {
    use jj_tandem_wal::{IndexObject, INDEX_KEY};
    use support::{agent::Agent, cluster::Cluster};

    let mut cluster = Cluster::start()?;
    let mut agent = Agent::join(&cluster, "root-validation")?;
    let content = b"malformed root aliases must not replace this history\n".to_vec();
    let commit = agent.commit_files(&[("file.txt".to_string(), content.clone())], "published")?;
    cluster.stop();
    let index_path = cluster.bucket.join(INDEX_KEY);
    let original = std::fs::read(&index_path)?;
    let mut index = IndexObject::decode(&original)?;
    index.version += 1;
    for invalid in [vec!["0".to_string()], vec!["0000".to_string()], Vec::new()] {
        index.op_heads = invalid;
        std::fs::write(&index_path, index.encode()?)?;
        assert!(
            cluster.restart().is_err(),
            "invalid heads were adopted: {:?}",
            index.op_heads
        );
        let metadata: serde_json::Value = serde_json::from_slice(&std::fs::read(
            cluster.repo.join(".jj/repo/tandem/heads.json"),
        )?)?;
        assert!(metadata["version"].as_u64().unwrap() < index.version);
    }
    std::fs::write(&index_path, original)?;
    cluster.restart()?;
    assert_eq!(agent.snapshot()?.read_file(&commit, "file.txt")?, content);
    Ok(())
}

#[test]
fn the_full_root_operation_materializes_without_a_wal_entry() -> anyhow::Result<()> {
    use jj_tandem_wal::{IndexObject, INDEX_KEY};
    use support::{agent::Agent, cluster::Cluster, oracle};

    let mut cluster = Cluster::start()?;
    cluster.stop();
    let index_path = cluster.bucket.join(INDEX_KEY);
    let mut index = IndexObject::decode(&std::fs::read(&index_path)?)?;
    let root = "00".repeat(64);
    index.version += 1;
    index.op_heads = vec![root.clone()];
    index.workspace_heads.clear();
    std::fs::write(&index_path, index.encode()?)?;
    assert!(!cluster.bucket.join(jj_tandem_wal::wal_key(&root)).exists());

    cluster.cold_restart()?;
    let heads = oracle::api_heads(&cluster)?;
    assert_eq!(heads.version, index.version);
    assert_eq!(heads.heads, std::collections::BTreeSet::from([root]));
    let mut agent = Agent::join(&cluster, "from-root")?;
    let content = b"new work after recovering the synthetic root\n".to_vec();
    let commit = agent.commit_files(&[("file.txt".to_string(), content.clone())], "published")?;
    cluster.cold_restart()?;
    assert_eq!(agent.snapshot()?.read_file(&commit, "file.txt")?, content);
    Ok(())
}

fn abandoned_publish(index_write_failure: bool) -> anyhow::Result<()> {
    use support::agent::Agent;
    use support::cluster::Cluster;

    let mut cluster = Cluster::start()?;
    let abandoned = Agent::join(&cluster, "abandoned")?;
    let survivor = Agent::join(&cluster, "survivor")?;
    let contents = b"survives an abandoned WAL and an immediate cold restart\n".to_vec();
    let (surviving_op, _, commit) = survivor.prepare_files(
        &[("survives.txt".to_string(), contents.clone())],
        "surviving work",
    )?;
    let (abandoned_op, _, _) = abandoned.prepare_files(&[], "abandoned work")?;

    if index_write_failure {
        cluster.faults.fail_index_writes(1);
        let err = abandoned
            .publish_once(&cluster, &abandoned_op)
            .expect_err("index write must fail");
        assert!(
            err.to_string().contains("injected bucket failure"),
            "{err:#}"
        );
    } else {
        cluster.faults.set_index_cas_conflicts(1);
        assert!(!abandoned.publish_once(&cluster, &abandoned_op)?);
    }
    abandoned_op.leave_unpublished();
    assert!(survivor.publish_once(&cluster, &surviving_op)?);
    surviving_op.leave_unpublished();

    // No final draining publish or reupload: those would hide this failure.
    cluster.cold_restart()?;
    assert_eq!(
        survivor.snapshot()?.read_file(&commit, "survives.txt")?,
        contents
    );
    Ok(())
}

#[test]
fn pinned_seeds() {
    in_parallel(PINNED_SEEDS.to_vec(), run_seed);
}

#[test]
fn fresh_seeds() {
    let count = std::env::var("TANDEM_DST_CASES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(6);
    let base = std::env::var("TANDEM_DST_SEED")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or_else(support::rng::arbitrary_seed);

    eprintln!("dst: {count} fresh schedules from base seed {base}");
    let seeds: Vec<u64> = (0..count as u64)
        .map(|step| base.wrapping_add(step.wrapping_mul(0x9E37_79B9_7F4A_7C15)))
        .collect();
    in_parallel(seeds, run_seed);
}

/// Every crash window, every run.
#[test]
fn crash_windows() {
    use jj_tandem_repository::CrashWindow;

    in_parallel(CrashWindow::ALL.to_vec(), |window| {
        use support::schedule::Step;

        let schedule = schedule::Schedule {
            seed: 0,
            agent_count: 2,
            steps: vec![
                Step::Commit {
                    agent: 0,
                    files: vec![("a.txt".to_string(), b"before the crash\n".to_vec())],
                    description: "before".to_string(),
                },
                Step::ArmCrash(window),
                Step::Commit {
                    agent: 1,
                    files: vec![("b.txt".to_string(), b"during the crash\n".to_vec())],
                    description: "during".to_string(),
                },
                Step::Commit {
                    agent: 0,
                    files: vec![("dir/c.txt".to_string(), b"after the crash\n".to_vec())],
                    description: "after".to_string(),
                },
            ],
        };
        if let Err(err) = schedule::run(&schedule) {
            panic!(
                "the {} crash window did not recover:\n{err:#}",
                window.as_str()
            );
        }
    });
}

struct TestRoot {
    path: std::path::PathBuf,
}

impl TestRoot {
    fn new(label: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "tandem-simulation-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).expect("create simulation temp directory");
        Self { path }
    }
}

impl Drop for TestRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Storage v2 compaction and mark-before-sweep GC must keep every reachable byte
/// — historical commits, bookmarks, and both sharded workspaces — readable
/// through a cold boot with a bounded 64 KiB NVMe cache. A post-GC commit proves
/// writes still append a WAL delta on top of the checkpoint.
#[test]
fn storage_v2_compaction_gc_and_cold_recovery_preserve_all_reachable_bytes() -> anyhow::Result<()> {
    use std::collections::BTreeMap;

    use jj_tandem_protocol::forge::{
        FileChange, FileChangeAction, NewCommitRequest, SnapshotRequest,
    };
    use jj_tandem_repository::{PublishAuthority, Repository};

    fn b64_encode(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity((bytes.len() + 2) / 3 * 4);
        for chunk in bytes.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = *chunk.get(1).unwrap_or(&0) as u32;
            let b2 = *chunk.get(2).unwrap_or(&0) as u32;
            let combined = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((combined >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((combined >> 12) & 0x3f) as usize] as char);
            out.push(if chunk.len() > 1 {
                TABLE[((combined >> 6) & 0x3f) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                TABLE[(combined & 0x3f) as usize] as char
            } else {
                '='
            });
        }
        out
    }

    fn upsert(path: &str, bytes: &[u8]) -> FileChange {
        FileChange {
            path: path.to_string(),
            action: FileChangeAction::Upsert,
            content_base64: Some(b64_encode(bytes)),
            file_id: None,
            executable: Some(false),
            symlink_target: None,
        }
    }

    fn snapshot_request(
        expected_version: Option<u64>,
        description: Option<&str>,
        changes: Vec<FileChange>,
    ) -> SnapshotRequest {
        SnapshotRequest {
            expected_version,
            base_rev: None,
            description: description.map(str::to_string),
            sparse_paths: None,
            changes,
        }
    }

    fn pseudo_random(len: usize, seed: u64) -> Vec<u8> {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            out.push((state >> 24) as u8);
        }
        out
    }

    const CACHE_LIMIT: u64 = 64 * 1024;

    let settings = support::test_settings()?;
    let root = TestRoot::new("storage-v2-gc-cold");
    let bucket = root.path.join("bucket");
    std::fs::create_dir_all(&bucket)?;
    let bucket_spec = bucket.to_string_lossy().into_owned();
    let cache_dir = root.path.join("cache");

    let repo = Repository::new_with_cache_limit(
        &settings,
        cache_dir.clone(),
        Some(&bucket_spec),
        CACHE_LIMIT,
    )?;
    let admin = PublishAuthority::Admin;
    let mut expected_commits: BTreeMap<String, BTreeMap<String, Vec<u8>>> = BTreeMap::new();

    // Agent s1: three commits with nested paths and more than 100 KiB of data
    // across the history, including explicit supersessions of a text file.
    let s1_root = b"agent-s1 root\n".to_vec();
    let s1_note_1 = b"needle one\noriginal line\n".to_vec();
    let s1_note_2 = b"needle two\nupdated line\n".to_vec();
    let s1_note_3 = b"needle three\nfinal line\n".to_vec();
    let s1_a = pseudo_random(32 * 1024, 11);
    let s1_b = pseudo_random(32 * 1024, 12);
    let s1_c = pseudo_random(32 * 1024, 13);
    let s1_tail = pseudo_random(17 * 1024, 14);

    let s1_c1 = repo.snapshot_workspace_sync(
        "agent-s1",
        &snapshot_request(
            Some(0),
            Some("s1 first"),
            vec![
                upsert("root.txt", &s1_root),
                upsert("dir/a.bin", &s1_a),
                upsert("dir/nested/b.bin", &s1_b),
                upsert("src/note.txt", &s1_note_1),
            ],
        ),
        &admin,
    )?;
    let s1_files_1 = BTreeMap::from([
        ("root.txt".to_string(), s1_root),
        ("dir/a.bin".to_string(), s1_a),
        ("dir/nested/b.bin".to_string(), s1_b),
        ("src/note.txt".to_string(), s1_note_1),
    ]);
    expected_commits.insert(s1_c1.commit_id.clone(), s1_files_1.clone());

    repo.new_workspace_commit_sync(
        "agent-s1",
        &NewCommitRequest {
            expected_version: Some(1),
            parents: None,
            description: Some("s1 second base".to_string()),
        },
        &admin,
    )?;
    let s1_c2 = repo.snapshot_workspace_sync(
        "agent-s1",
        &snapshot_request(
            Some(2),
            None,
            vec![
                upsert("dir/nested/c.dat", &s1_c),
                upsert("src/note.txt", &s1_note_2),
            ],
        ),
        &admin,
    )?;
    let mut s1_files_2 = s1_files_1.clone();
    s1_files_2.insert("dir/nested/c.dat".to_string(), s1_c);
    s1_files_2.insert("src/note.txt".to_string(), s1_note_2);
    expected_commits.insert(s1_c2.commit_id.clone(), s1_files_2.clone());

    repo.new_workspace_commit_sync(
        "agent-s1",
        &NewCommitRequest {
            expected_version: Some(3),
            parents: None,
            description: Some("s1 third base".to_string()),
        },
        &admin,
    )?;
    let s1_c3 = repo.snapshot_workspace_sync(
        "agent-s1",
        &snapshot_request(
            Some(4),
            None,
            vec![
                upsert("dir/deeper/tail.bin", &s1_tail),
                upsert("src/note.txt", &s1_note_3),
            ],
        ),
        &admin,
    )?;
    let mut s1_files_3 = s1_files_2.clone();
    s1_files_3.insert("dir/deeper/tail.bin".to_string(), s1_tail);
    s1_files_3.insert("src/note.txt".to_string(), s1_note_3);
    expected_commits.insert(s1_c3.commit_id.clone(), s1_files_3.clone());

    // Agent s2: a second sharded workspace with its own history and nested files.
    let s2_doc_1 = b"agent-s2 document one\n".to_vec();
    let s2_doc_2 = b"agent-s2 document two\n".to_vec();
    let s2_blob = pseudo_random(40 * 1024, 21);
    let s2_extra = pseudo_random(16 * 1024, 22);

    let s2_c1 = repo.snapshot_workspace_sync(
        "agent-s2",
        &snapshot_request(
            Some(0),
            Some("s2 first"),
            vec![
                upsert("docs/s2.txt", &s2_doc_1),
                upsert("data/s2_blob.bin", &s2_blob),
            ],
        ),
        &admin,
    )?;
    let s2_files_1 = BTreeMap::from([
        ("docs/s2.txt".to_string(), s2_doc_1),
        ("data/s2_blob.bin".to_string(), s2_blob),
    ]);
    expected_commits.insert(s2_c1.commit_id.clone(), s2_files_1.clone());

    repo.new_workspace_commit_sync(
        "agent-s2",
        &NewCommitRequest {
            expected_version: Some(1),
            parents: None,
            description: Some("s2 second base".to_string()),
        },
        &admin,
    )?;
    let s2_c2 = repo.snapshot_workspace_sync(
        "agent-s2",
        &snapshot_request(
            Some(2),
            None,
            vec![
                upsert("data/s2_extra.bin", &s2_extra),
                upsert("docs/s2.txt", &s2_doc_2),
            ],
        ),
        &admin,
    )?;
    let mut s2_files_2 = s2_files_1.clone();
    s2_files_2.insert("data/s2_extra.bin".to_string(), s2_extra);
    s2_files_2.insert("docs/s2.txt".to_string(), s2_doc_2);
    expected_commits.insert(s2_c2.commit_id.clone(), s2_files_2.clone());

    repo.set_bookmark_sync("main", "workspace:agent-s1", &admin)?;
    repo.set_bookmark_sync("s2-topic", "workspace:agent-s2", &admin)?;
    assert_eq!(
        repo.get_workspace_sync("agent-s1")?.commit_id,
        s1_c3.commit_id
    );
    assert_eq!(
        repo.get_workspace_sync("agent-s2")?.commit_id,
        s2_c2.commit_id
    );

    let compact_resp = repo.compact_sync(true)?;
    assert!(
        compact_resp.live_segments >= 1,
        "compaction must publish at least one live segment: {compact_resp:?}"
    );
    assert!(
        compact_resp.swept_wal_entries > 0,
        "mark-before-sweep GC must sweep superseded WAL entries: {compact_resp:?}"
    );

    // A post-GC commit and global bookmark operation must still work and append
    // a new WAL delta above the checkpoint.
    let post_gc_bytes = b"post gc durable bytes \x00\xff\n".to_vec();
    repo.new_workspace_commit_sync(
        "agent-s1",
        &NewCommitRequest {
            expected_version: Some(5),
            parents: None,
            description: Some("post-gc base".to_string()),
        },
        &admin,
    )?;
    let post_gc = repo.snapshot_workspace_sync(
        "agent-s1",
        &snapshot_request(Some(6), None, vec![upsert("post_gc.bin", &post_gc_bytes)]),
        &admin,
    )?;
    let mut post_files = s1_files_3.clone();
    post_files.insert("post_gc.bin".to_string(), post_gc_bytes);
    expected_commits.insert(post_gc.commit_id.clone(), post_files.clone());
    repo.set_bookmark_sync("post-gc", "workspace:agent-s1", &admin)?;

    drop(repo);
    std::fs::remove_dir_all(&cache_dir)?;
    assert!(
        !cache_dir.exists(),
        "local repo cache directory must be gone"
    );

    let cold =
        Repository::new_with_cache_limit(&settings, cache_dir, Some(&bucket_spec), CACHE_LIMIT)?;
    let stats = cold.storage_stats_sync()?;
    assert!(
        stats.checkpoint_loaded,
        "cold boot must load the compacted checkpoint: {stats:?}"
    );
    assert_eq!(
        stats.checkpoint_id.as_deref(),
        Some(compact_resp.checkpoint_id.as_str())
    );
    assert_eq!(stats.nvme_cache_max_bytes, CACHE_LIMIT);
    assert_eq!(
        stats.replayed_entries, 1,
        "only the post-GC bookmark WAL entry may replay on top of the checkpoint: {stats:?}"
    );

    for (commit_id, files) in &expected_commits {
        for (path, expected) in files {
            let (actual_commit, _, _, actual_bytes) = cold.read_file_sync(commit_id, path)?;
            assert_eq!(
                &actual_commit, commit_id,
                "commit {commit_id} path {path} resolved to {actual_commit}"
            );
            assert_eq!(
                &actual_bytes, expected,
                "cold read of commit {commit_id} path {path} did not match exact bytes"
            );
        }
    }

    let head_expectations: [(&str, &str, &BTreeMap<String, Vec<u8>>); 3] = [
        ("main", s1_c3.commit_id.as_str(), &s1_files_3),
        ("s2-topic", s2_c2.commit_id.as_str(), &s2_files_2),
        ("post-gc", post_gc.commit_id.as_str(), &post_files),
    ];
    for (rev, expected_commit, files) in head_expectations {
        for (path, expected) in files {
            let (actual_commit, _, _, actual_bytes) = cold.read_file_sync(rev, path)?;
            assert_eq!(
                actual_commit, expected_commit,
                "head {rev} path {path} resolved to {actual_commit}"
            );
            assert_eq!(
                &actual_bytes, expected,
                "head {rev} path {path} did not match exact bytes"
            );
        }
    }

    let ws_s1 = cold.get_workspace_sync("agent-s1")?;
    assert_eq!(ws_s1.commit_id, post_gc.commit_id);
    assert!(ws_s1.sharded, "agent-s1 must remain a sharded workspace");
    let ws_s2 = cold.get_workspace_sync("agent-s2")?;
    assert_eq!(ws_s2.commit_id, s2_c2.commit_id);
    assert!(ws_s2.sharded, "agent-s2 must remain a sharded workspace");

    let workspace_expectations: [(&str, &str, &BTreeMap<String, Vec<u8>>); 2] = [
        ("agent-s1", post_gc.commit_id.as_str(), &post_files),
        ("agent-s2", s2_c2.commit_id.as_str(), &s2_files_2),
    ];
    for (workspace, expected_commit, files) in workspace_expectations {
        let rev = format!("workspace:{workspace}");
        for (path, expected) in files {
            let (actual_commit, _, _, actual_bytes) = cold.read_file_sync(&rev, path)?;
            assert_eq!(
                actual_commit, expected_commit,
                "workspace {workspace} path {path} resolved to {actual_commit}"
            );
            assert_eq!(
                &actual_bytes, expected,
                "workspace {workspace} path {path} did not match exact bytes"
            );
        }
    }

    let final_stats = cold.storage_stats_sync()?;
    assert!(
        final_stats.nvme_cache_used_bytes <= CACHE_LIMIT,
        "NVMe cache used {} bytes exceeds cap {CACHE_LIMIT}: {final_stats:?}",
        final_stats.nvme_cache_used_bytes
    );
    assert!(
        final_stats.nvme_cache_evictions > 0,
        "reading all historical bytes through a 64 KiB cache must evict: {final_stats:?}"
    );
    Ok(())
}

/// An object that lands between two attempts of a retried publish, every run.
///
/// The generator reaches this by chance, and "by chance" is not a coverage
/// claim for the one window in which a drained staging buffer can lose an
/// object that nothing else will ever write again. The publish that conflicts
/// cannot carry it — its WAL entry is already in the bucket and immutable — so
/// the next one has to, and `schedule::run`'s closing phase is what asks.
#[test]
fn objects_staged_between_retries_reach_the_wal() {
    use support::rng::Rng;
    use support::schedule::{staged_object, Schedule, Step};

    let mut rng = Rng::new(0xB10B);
    let schedule = Schedule {
        seed: 0,
        agent_count: 2,
        steps: vec![
            Step::Commit {
                agent: 0,
                files: vec![("a.txt".to_string(), b"before the contention\n".to_vec())],
                description: "before".to_string(),
            },
            Step::StageObjectOnConflict {
                bytes: staged_object(&mut rng, 1),
            },
            Step::ArmCasConflicts { count: 1 },
            Step::Commit {
                agent: 1,
                files: vec![("b.txt".to_string(), b"through the contention\n".to_vec())],
                description: "through contention".to_string(),
            },
        ],
    };
    if let Err(err) = schedule::run(&schedule) {
        panic!("an object staged between two attempts of a retried publish was lost:\n{err:#}");
    }
}

/// A publish drains the staging buffer before it writes, so a write that then
/// fails is holding every object the client wrote for it. Restaging is the only
/// thing that keeps them, and nothing else in the suite makes that write fail.
#[test]
fn objects_drained_by_a_failed_wal_write_reach_the_wal() {
    use support::schedule::{Schedule, Step};

    // Distinctive content, so finding it in an entry means finding it.
    let contended = b"tandem-object-drained-by-a-failed-wal-write\n".to_vec();
    let schedule = Schedule {
        seed: 0,
        agent_count: 2,
        steps: vec![
            Step::Commit {
                agent: 0,
                files: vec![("a.txt".to_string(), b"before the outage\n".to_vec())],
                description: "before".to_string(),
            },
            Step::FailWalWrites { count: 1 },
            Step::Commit {
                agent: 1,
                files: vec![("b.txt".to_string(), contended)],
                description: "during the outage".to_string(),
            },
            Step::FailWalWrites { count: 0 },
        ],
    };
    if let Err(err) = schedule::run(&schedule) {
        panic!("an object drained by a publish whose WAL write failed was lost:\n{err:#}");
    }
}

/// Run every case, a few at a time, and fail the test if any of them failed.
///
/// A panic inside a worker thread would otherwise only print; `join` returning
/// an error is what turns it back into a failing test.
fn in_parallel<T, F>(cases: Vec<T>, run: F)
where
    T: Send + 'static,
    F: Fn(T) + Copy + Send + 'static,
{
    let lanes: Vec<Vec<T>> = {
        let mut lanes: Vec<Vec<T>> = (0..LANES.min(cases.len().max(1)))
            .map(|_| Vec::new())
            .collect();
        for (index, case) in cases.into_iter().enumerate() {
            let lane = index % lanes.len();
            lanes[lane].push(case);
        }
        lanes
    };

    let handles: Vec<_> = lanes
        .into_iter()
        .map(|lane| {
            std::thread::spawn(move || {
                for case in lane {
                    run(case);
                }
            })
        })
        .collect();

    let mut failed = false;
    for handle in handles {
        if handle.join().is_err() {
            failed = true;
        }
    }
    assert!(!failed, "a simulation case failed; its panic is above");
}

fn run_seed(seed: u64) {
    let schedule = schedule::generate(seed);
    if let Err(err) = schedule::run(&schedule) {
        let steps: Vec<String> = schedule
            .steps
            .iter()
            .enumerate()
            .map(|(index, step)| format!("    {index}: {}", step.label()))
            .collect();
        panic!(
            "simulation failed.\n\
             Reproduce with: TANDEM_DST_SEED={seed} TANDEM_DST_CASES=1 cargo test --test dst fresh_seeds\n\
             Or pin it: add {seed} to PINNED_SEEDS in tests/dst.rs\n\
             Schedule ({} agents):\n{}\n\n{err:#}",
            schedule.agent_count,
            steps.join("\n")
        );
    }
}
