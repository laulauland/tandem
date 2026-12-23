//! Storage v2 through the CLI: compaction with GC, bounded NVMe cache,
//! O(1) cold recovery from the bucket, exact file bytes after checkout,
//! server-side search, sharded workspace reads, and admin-only compaction.

use crate::common;

use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::{Duration, Instant};

use jj_tandem_client::{FileChange, FileChangeAction, SnapshotRequest, TandemClient};
use jj_tandem_protocol::forge::{CompactResponse, SearchResponse, StorageStatsResponse};
use jj_tandem_protocol::hex::to_hex;
use jj_tandem_protocol::wire;
use tempfile::TempDir;

const BATCHES: usize = 3;
const FILES_PER_BATCH: usize = 4;
const FILE_SIZE: usize = 12 * 1024;
const SHARDED_WORKSPACE: &str = "agent-s1";
const SHARDED_PATH: &str = "agent/s1.txt";

struct ForgeProcess {
    child: Child,
    addr: String,
}

impl ForgeProcess {
    fn start(repo: &Path, addr: &str, bucket: &Path, home: &Path, env: &[(&str, &str)]) -> Self {
        std::fs::create_dir_all(repo).unwrap();
        let bucket_text = bucket.to_string_lossy().into_owned();
        let args = ["--auth", "none", "--bucket", bucket_text.as_str()];
        let mut child = common::spawn_forge_server(repo, addr, &args, env, home);
        common::wait_for_forge_server(addr, &mut child);
        Self {
            child,
            addr: addr.to_string(),
        }
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn addr(&self) -> &str {
        &self.addr
    }
}

impl Drop for ForgeProcess {
    fn drop(&mut self) {
        self.stop();
    }
}

fn parse_json(output: &std::process::Output, context: &str) -> serde_json::Value {
    common::assert_ok(output, context);
    let text = common::stdout_str(output);
    serde_json::from_str(&text).unwrap_or_else(|error| {
        panic!(
            "{context}: invalid JSON: {error}\nstdout:\n{text}\nstderr:\n{}",
            common::stderr_str(output)
        )
    })
}

fn upsert_change(client: &TandemClient, path: &str, bytes: &[u8]) -> FileChange {
    let (id, _) = client
        .put_object(wire::KIND_FILE, bytes)
        .unwrap_or_else(|error| panic!("put file object for {path}: {error:#}"));
    FileChange {
        path: path.to_string(),
        action: FileChangeAction::Upsert,
        content_base64: None,
        file_id: Some(to_hex(&id)),
        executable: Some(false),
        symlink_target: None,
    }
}

fn landed_path(batch: usize, file: usize) -> String {
    format!("data/batch-{batch}/file-{file}.txt")
}

fn landed_header(batch: usize, file: usize) -> String {
    format!("batch={batch} file={file} needle=tandem-storage-needle-{batch}-{file}")
}

fn landed_file_bytes(batch: usize, file: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(FILE_SIZE + 128);
    bytes.extend_from_slice(landed_header(batch, file).as_bytes());
    bytes.push(b'\n');
    let line = format!(
        "batch {batch} file {file} repeated payload for compaction and cache bounds \
         0123456789abcdef\n"
    );
    while bytes.len() < FILE_SIZE {
        bytes.extend_from_slice(line.as_bytes());
    }
    bytes.truncate(FILE_SIZE);
    bytes
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).expect("read checkout directory") {
        let entry = entry.expect("checkout entry");
        let path = entry.path();
        if entry.file_type().expect("entry type").is_dir() {
            found.extend(files_under(&path));
        } else {
            found.push(path);
        }
    }
    found
}

#[test]
fn storage_v2_compaction_gc_bounded_nvme_cache_and_o1_cold_recovery() {
    let tmp = TempDir::new().unwrap();
    let home = common::isolated_home(tmp.path());
    let bucket = tmp.path().join("bucket");
    std::fs::create_dir_all(&bucket).unwrap();
    let repo1 = tmp.path().join("repo-1");
    let repo2 = tmp.path().join("repo-2");

    let first_addr = common::free_addr();
    let mut forge = ForgeProcess::start(&repo1, &first_addr, &bucket, &home, &[]);
    let addr = forge.addr().to_string();

    let created = common::run_tandem_in(
        tmp.path(),
        &["repo", "create", "--server", &addr, "monorepo"],
        &home,
    );
    common::assert_ok(&created, "td repo create monorepo");

    let repo_url = format!("http://{addr}/monorepo");
    let repo_base_url = format!("http://{addr}/repos/monorepo");
    let admin = TandemClient::connect_with_cache(&repo_base_url, &[], None, None)
        .expect("connect to monorepo");

    // Land >10 distinct files across 3 commits, >120 KiB total.
    let mut expected_files: Vec<(String, Vec<u8>)> = Vec::new();
    for batch in 0..BATCHES {
        let workspace = format!("builder-{batch}");
        let mut changes = Vec::new();
        for file in 0..FILES_PER_BATCH {
            let path = landed_path(batch, file);
            let bytes = landed_file_bytes(batch, file);
            changes.push(upsert_change(&admin, &path, &bytes));
            expected_files.push((path, bytes));
        }
        let snapshot = admin
            .forge_snapshot(
                &workspace,
                &SnapshotRequest {
                    expected_version: Some(0),
                    base_rev: if batch == 0 {
                        None
                    } else {
                        Some("main".to_string())
                    },
                    description: Some(format!("storage v2 batch {batch}")),
                    sparse_paths: None,
                    changes,
                },
            )
            .unwrap_or_else(|error| panic!("snapshot {workspace}: {error:#}"));
        assert_eq!(snapshot.workspace, workspace);

        let landed = common::run_tandem_in(
            tmp.path(),
            &[
                "land",
                &format!("workspace:{workspace}"),
                "--into",
                "main",
                "--server",
                &repo_url,
            ],
            &home,
        );
        common::assert_ok(&landed, "land batch onto main");
    }
    let total_landed_bytes: usize = expected_files.iter().map(|(_, bytes)| bytes.len()).sum();
    assert!(
        expected_files.len() > 10,
        "expected more than 10 landed files, got {}",
        expected_files.len()
    );
    assert!(
        total_landed_bytes > 120 * 1024,
        "expected >120 KiB of landed data, got {total_landed_bytes} bytes"
    );

    // One sharded workspace snapshot that is not landed, with exact known bytes.
    let sharded_bytes = b"agent-s1 sharded workspace exact bytes \x00\xff\n".to_vec();
    let sharded_snapshot = admin
        .forge_snapshot(
            SHARDED_WORKSPACE,
            &SnapshotRequest {
                expected_version: Some(0),
                base_rev: Some("main".to_string()),
                description: Some("agent-s1 sharded snapshot".to_string()),
                sparse_paths: None,
                changes: vec![upsert_change(&admin, SHARDED_PATH, &sharded_bytes)],
            },
        )
        .expect("snapshot agent-s1");
    assert_eq!(sharded_snapshot.workspace, SHARDED_WORKSPACE);
    assert_eq!(sharded_snapshot.shard_version, 1);
    drop(admin);

    // Compact with GC through the CLI.
    let compact_value = parse_json(
        &common::run_tandem_in(
            tmp.path(),
            &[
                "repo",
                "compact",
                "--server",
                &format!("http://{addr}"),
                "monorepo",
                "--gc",
                "--json",
            ],
            &home,
        ),
        "td repo compact --gc --json",
    );
    let compact: CompactResponse =
        serde_json::from_value(compact_value).expect("decode CompactResponse");
    assert!(!compact.checkpoint_id.is_empty());
    assert!(compact.live_segments >= 1);
    assert!(compact.packed_objects > 0);
    assert!(
        compact.packed_compressed_bytes < compact.packed_raw_bytes,
        "expected compressed segment smaller than raw: {} >= {}",
        compact.packed_compressed_bytes,
        compact.packed_raw_bytes
    );
    assert!(
        compact.swept_wal_entries >= 1,
        "expected swept WAL entries, response: {compact:?}"
    );

    // Stop the server and delete every piece of its local disk state.
    forge.stop();
    drop(forge);
    std::fs::remove_dir_all(&repo1).expect("delete repo1 completely");
    assert!(!repo1.exists(), "repo1 must be gone before cold restart");

    // Brand-new empty repository cache, same bucket, 64 KiB NVMe cache cap.
    let addr = common::free_addr();
    let forge = ForgeProcess::start(
        &repo2,
        &addr,
        &bucket,
        &home,
        &[("TANDEM_NVME_CACHE_MAX_BYTES", "65536")],
    );
    let addr = forge.addr().to_string();

    let stats_value = parse_json(
        &common::run_tandem_in(
            tmp.path(),
            &[
                "repo",
                "status",
                "--server",
                &format!("http://{addr}"),
                "monorepo",
                "--json",
            ],
            &home,
        ),
        "td repo status after cold restart",
    );
    let stats: StorageStatsResponse =
        serde_json::from_value(stats_value).expect("decode StorageStatsResponse");
    assert!(
        stats.checkpoint_loaded,
        "checkpoint was not loaded: {stats:?}"
    );
    assert_eq!(
        stats.checkpoint_id.as_deref(),
        Some(compact.checkpoint_id.as_str())
    );
    assert_eq!(
        stats.replayed_entries, 0,
        "cold recovery from checkpoint must replay no WAL entries: {stats:?}"
    );
    assert_eq!(stats.nvme_cache_max_bytes, 65536);

    // Ephemeral checkout of main must reproduce every landed file byte for byte
    // and leave no .jj directory behind.
    let ci_out = tmp.path().join("ci-out");
    let checkout = common::run_tandem_in(
        tmp.path(),
        &[
            "checkout",
            &format!("http://{addr}/monorepo"),
            ci_out.to_str().unwrap(),
            "--rev",
            "main",
        ],
        &home,
    );
    common::assert_ok(&checkout, "td checkout main after cold restart");
    assert!(
        !ci_out.join(".jj").exists(),
        "ephemeral checkout must not create .jj"
    );
    for (path, expected) in &expected_files {
        let actual = std::fs::read(ci_out.join(path))
            .unwrap_or_else(|error| panic!("read landed file {path}: {error}"));
        assert_eq!(&actual, expected, "landed file {path} bytes differ");
    }
    assert_eq!(
        files_under(&ci_out).len(),
        expected_files.len(),
        "checkout must hold exactly the landed files"
    );

    // Read the sharded workspace file through TandemClient::connect.
    let repo_base_url = format!("http://{addr}/repos/monorepo");
    let client = TandemClient::connect(&repo_base_url).expect("connect to cold server");
    let (commit_id, _file_id, executable, bytes) = client
        .forge_read_file(&format!("workspace:{SHARDED_WORKSPACE}"), SHARDED_PATH)
        .expect("read agent-s1 sharded workspace file");
    assert!(!commit_id.is_empty());
    assert!(!executable);
    assert_eq!(bytes, sharded_bytes);

    // Server-side search over main finds the exact landed line.
    let query = "tandem-storage-needle-2-3";
    let search_value = parse_json(
        &common::run_tandem_in(
            tmp.path(),
            &[
                "search",
                query,
                "--rev",
                "main",
                "--server",
                &format!("http://{addr}/monorepo"),
                "--json",
            ],
            &home,
        ),
        "td search over main",
    );
    let search: SearchResponse =
        serde_json::from_value(search_value).expect("decode SearchResponse");
    assert_eq!(search.query, query);
    let expected_path = landed_path(2, 3);
    let expected_line = landed_header(2, 3);
    assert!(
        search.matches.iter().any(|found| {
            found.path == expected_path && found.line_number == 1 && found.line == expected_line
        }),
        "expected exact match in {expected_path} line 1, got matches: {:?}",
        search.matches
    );

    // The bounded 64 KiB NVMe cache must stay within its cap and evict. What the
    // host gets as an upload is in its cache of single objects.
    let uploader =
        TandemClient::connect_with_cache(&format!("http://{addr}/repos/monorepo"), &[], None, None)
            .expect("connect to the cold server");
    for file in 0..8 {
        let bytes = [&landed_file_bytes(9, file)[..], b"more"].concat();
        upsert_change(&uploader, "unused", &bytes);
    }
    let after_reads_value = parse_json(
        &common::run_tandem_in(
            tmp.path(),
            &[
                "repo",
                "status",
                "--server",
                &format!("http://{addr}"),
                "monorepo",
                "--json",
            ],
            &home,
        ),
        "td repo status after reads",
    );
    let after_reads: StorageStatsResponse =
        serde_json::from_value(after_reads_value).expect("decode StorageStatsResponse");
    assert!(
        after_reads.nvme_cache_used_bytes <= 65536,
        "NVMe cache used {} bytes exceeds 65536: {after_reads:?}",
        after_reads.nvme_cache_used_bytes
    );
    assert!(
        after_reads.nvme_cache_evictions > 0,
        "expected bounded NVMe cache evictions after writing >64 KiB: {after_reads:?}"
    );

    // Compaction is admin-only.
    let denied = common::run_tandem_in_with_env(
        tmp.path(),
        &[
            "repo",
            "compact",
            "--server",
            &format!("http://{addr}"),
            "monorepo",
            "--gc",
        ],
        &[("TANDEM_AS", "readonly")],
        &home,
    );
    assert!(
        !denied.status.success(),
        "readonly compact unexpectedly succeeded"
    );
    let stderr = common::stderr_str(&denied);
    assert!(
        stderr.contains("403"),
        "readonly compact refusal should name HTTP 403:\n{stderr}"
    );
    assert!(
        stderr.contains("read-only") || stderr.contains("admin"),
        "readonly compact refusal should explain the admin/read-only refusal:\n{stderr}"
    );
}

/// A landed commit names the commit that it came from, which may be gone from
/// the server. No jj command of a new client may need it.
#[test]
fn a_new_client_does_not_need_the_source_of_a_landed_commit() {
    let tmp = TempDir::new().unwrap();
    let home = common::isolated_home(tmp.path());
    let bucket = tmp.path().join("bucket");
    std::fs::create_dir_all(&bucket).unwrap();
    let run = |dir: &Path, args: &[&str]| {
        let output = common::run_tandem_in(dir, args, &home);
        common::assert_ok(&output, &args.join(" "));
        common::stdout_str(&output)
    };

    let addr = common::free_addr();
    let forge = ForgeProcess::start(&tmp.path().join("first"), &addr, &bucket, &home, &[]);
    run(
        tmp.path(),
        &["repo", "create", "--server", &addr, "project"],
    );
    let connect = |addr: &str| {
        TandemClient::connect(&format!("http://{addr}/repos/project")).expect("connect")
    };
    let client = connect(&addr);
    // Both start from the root, so the second one is rebased.
    let [_, source] = [("one", b"1"), ("two", b"2")].map(|(name, bytes)| {
        let request = SnapshotRequest {
            expected_version: Some(0),
            base_rev: None,
            description: Some(name.to_string()),
            sparse_paths: None,
            changes: vec![upsert_change(&client, name, bytes)],
        };
        let saved = client.forge_snapshot(name, &request).expect("snapshot");
        let server = format!("http://{addr}/project");
        let source = format!("workspace:{name}");
        run(tmp.path(), &["land", &source, "--server", &server]);
        saved.commit_id
    });
    drop(client);
    drop(forge);
    std::fs::remove_dir_all(common::repository_dir(&bucket, "project").join("workspaces"))
        .expect("lose the workspaces");

    let addr = common::free_addr();
    let _forge = ForgeProcess::start(&tmp.path().join("second"), &addr, &bucket, &home, &[]);
    let compact = ["repo", "compact", "--server", &addr, "project", "--gc"];
    run(tmp.path(), &compact);
    let gone = connect(&addr).forge_read_file(&source, "two");
    assert!(gone.is_err(), "the server still has the source");

    let dir = tmp.path().join("clone");
    std::fs::create_dir_all(&dir).unwrap();
    let server = format!("http://{addr}/project");
    run(&dir, &["clone", &server, ".", "--workspace", "new"]);
    let landed = run(
        &dir,
        &["log", "--no-graph", "-r", "main", "-T", "commit_id"],
    );
    let ids = ["--no-graph", "-T", "commit.commit_id() ++ \"\\n\""];
    let evolog = |rev: &str| run(&dir, &[&["evolog", "-r", rev], &ids[..]].concat());
    assert_eq!(evolog("main"), format!("{landed}\n"));
    run(&dir, &["evolog", "-r", "main", "-p"]);
    let amend = ["describe", "main", "-m", "amended", "--ignore-immutable"];
    run(&dir, &amend);
    let versions = evolog("main");
    let versions: Vec<_> = versions.lines().collect();
    assert_eq!(versions.len(), 2, "{versions:?}");
    assert_eq!(versions[1], landed);
    run(&dir, &["evolog", "-r", "main", "-p"]);
    let show = |path: &str| run(&dir, &["file", "show", "-r", "main", path]);
    assert_eq!([show("one"), show("two")], ["1", "2"]);
}

/// The timer of these servers does not fire during the test.
#[test]
fn a_running_server_compacts_a_long_tail_by_itself() {
    let tmp = TempDir::new().unwrap();
    let home = common::isolated_home(tmp.path());
    for is_forge in [true, false] {
        let dir = tmp.path().join(if is_forge { "forge" } else { "single" });
        let bucket = dir.join("bucket");
        let disk = dir.join("disk");
        std::fs::create_dir_all(&bucket).unwrap();
        std::fs::create_dir_all(&disk).unwrap();
        let addr = common::free_addr();
        let bucket_arg = bucket.to_string_lossy();
        let args = ["--bucket", &bucket_arg, "--compact-interval-secs", "86400"];
        let spawn = if is_forge {
            common::spawn_forge_server
        } else {
            common::spawn_server_with_args_and_env
        };
        let mut server = ForgeProcess {
            child: spawn(&disk, &addr, &args, &[], &home),
            addr,
        };
        let addr = server.addr.clone();
        let (url, runs) = if is_forge {
            common::wait_for_forge_server(&addr, &mut server.child);
            let create = ["repo", "create", "--server", &addr, "project"];
            common::assert_ok(&common::run_tandem_in(tmp.path(), &create, &home), "create");
            // The name of the directory has the id of the repository.
            let mut repos = std::fs::read_dir(bucket.join("repos")).unwrap();
            let project = repos.next().unwrap().unwrap().path();
            assert!(repos.next().is_none());
            (format!("http://{addr}/repos/project"), project.join("runs"))
        } else {
            common::wait_for_server(&addr, &mut server.child);
            (format!("http://{addr}"), bucket.join("runs"))
        };
        let http = reqwest::blocking::Client::new();
        for number in 0..128 {
            assert!(!runs.exists(), "compacted after {number} publishes");
            let request = http.post(format!("{url}/api/bookmarks/mark-{number}"));
            let body = serde_json::json!({ "rev": "root()" });
            let response = request.json(&body).send().expect("set a bookmark");
            assert!(response.status().is_success(), "{:?}", response.text());
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        while !runs.exists() {
            assert!(
                Instant::now() < deadline,
                "no compaction, forge: {is_forge}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
