//! Step 2 forge workflows end-to-end: sparse clone, ephemeral read-only
//! checkout with a warm shared cache, server-side search outside the sparse
//! checkout, concurrent sharded workspace snapshots with cold recovery, and
//! landing with scope and conflict enforcement.

use crate::common;

use std::path::{Path, PathBuf};
use std::process::Child;

use jj_tandem_client::{FileChange, FileChangeAction, SnapshotRequest, TandemClient};
use jj_tandem_protocol::hex::to_hex;
use jj_tandem_protocol::wire;
use tempfile::TempDir;

const API_MAIN: &[u8] = b"fn main() {\n    println!(\"api service\");\n}\n";
const API_CARGO: &[u8] = b"[package]\nname = \"api\"\nversion = \"0.1.0\"\n";
const WEB_APP: &[u8] =
    b"export const apiBase = \"/api\";\nexport const banner = \"tandem-web-needle-42\";\nconsole.log(banner);\n";
const README: &[u8] = b"# monorepo\n\nfixture readme\n";
const WEB_NEEDLE: &str = "tandem-web-needle-42";
const WEB_NEEDLE_LINE: &str = "export const banner = \"tandem-web-needle-42\";";

struct ForgeProcess {
    child: Child,
    addr: String,
}

impl ForgeProcess {
    fn start(repo: &Path, addr: &str, bucket: &Path, home: &Path) -> Self {
        std::fs::create_dir_all(repo).unwrap();
        let mut args = vec!["--auth", "none", "--bucket"];
        let bucket_text = bucket.to_string_lossy().into_owned();
        args.push(&bucket_text);
        let mut child = common::spawn_forge_server(repo, addr, &args, &[], home);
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
}

impl Drop for ForgeProcess {
    fn drop(&mut self) {
        self.stop();
    }
}

struct ForgeHarness {
    tmp: TempDir,
    home: PathBuf,
    bucket: PathBuf,
    forge: ForgeProcess,
    repo_url: String,
    cold_restarts: usize,
}

impl ForgeHarness {
    fn start_with_monorepo() -> Self {
        let tmp = TempDir::new().unwrap();
        let home = common::isolated_home(tmp.path());
        let bucket = tmp.path().join("bucket");
        std::fs::create_dir_all(&bucket).unwrap();
        let cache = tmp.path().join("forge-cache");
        std::fs::create_dir_all(&cache).unwrap();
        let addr = common::free_addr();
        let forge = ForgeProcess::start(&cache, &addr, &bucket, &home);
        let source = create_source_git(tmp.path());
        let import = common::run_tandem_in(
            tmp.path(),
            &[
                "repo",
                "import",
                "--server",
                &forge.addr,
                source.to_str().unwrap(),
                "monorepo",
                "--branch",
                "main",
            ],
            &home,
        );
        common::assert_ok(&import, "td repo import monorepo");
        let repo_url = format!("http://{}/monorepo", forge.addr);
        Self {
            tmp,
            home,
            bucket,
            forge,
            repo_url,
            cold_restarts: 0,
        }
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        common::run_tandem_in(self.tmp.path(), args, &self.home)
    }

    fn run_in(&self, dir: &Path, args: &[&str]) -> std::process::Output {
        common::run_tandem_in(dir, args, &self.home)
    }

    fn run_with_env(&self, args: &[&str], env: &[(&str, &str)]) -> std::process::Output {
        common::run_tandem_in_with_env(self.tmp.path(), args, env, &self.home)
    }

    fn restart_cold(&mut self) {
        self.forge.stop();
        self.cold_restarts += 1;
        let cold_cache = self
            .tmp
            .path()
            .join(format!("forge-cache-cold-{}", self.cold_restarts));
        let addr = common::free_addr();
        self.forge = ForgeProcess::start(&cold_cache, &addr, &self.bucket, &self.home);
        self.repo_url = format!("http://{}/monorepo", self.forge.addr);
    }

    fn addr(&self) -> &str {
        &self.forge.addr
    }
}

fn create_source_git(dir: &Path) -> PathBuf {
    let source = dir.join("source-git");
    std::fs::create_dir_all(source.join("services/api")).unwrap();
    std::fs::create_dir_all(source.join("services/web")).unwrap();
    std::fs::write(source.join("services/api/main.rs"), API_MAIN).unwrap();
    std::fs::write(source.join("services/api/Cargo.toml"), API_CARGO).unwrap();
    std::fs::write(source.join("services/web/app.ts"), WEB_APP).unwrap();
    std::fs::write(source.join("README.md"), README).unwrap();
    common::assert_ok(
        &common::run_git_in(&source, &["init", "-q", "-b", "main"]),
        "git init",
    );
    common::assert_ok(
        &common::run_git_in(&source, &["config", "user.name", "Forge V2 Test"]),
        "git config name",
    );
    common::assert_ok(
        &common::run_git_in(&source, &["config", "user.email", "forge-v2@example.com"]),
        "git config email",
    );
    common::assert_ok(
        &common::run_git_in(&source, &["config", "commit.gpgsign", "false"]),
        "git config gpgsign",
    );
    common::assert_ok(&common::run_git_in(&source, &["add", "--all"]), "git add");
    common::assert_ok(
        &common::run_git_in(&source, &["commit", "-q", "-m", "initial monorepo"]),
        "git commit",
    );
    source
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

fn get_json(addr: &str, path: &str) -> serde_json::Value {
    let response = common::http_client()
        .get(common::api_url(addr, path))
        .send()
        .unwrap_or_else(|err| panic!("GET {path}: {err}"));
    assert_eq!(
        response.status().as_u16(),
        200,
        "GET {path} answered HTTP {}",
        response.status().as_u16()
    );
    response.json().expect("decode JSON response")
}

fn get_file_response(addr: &str, repo: &str, path: &str, rev: &str) -> reqwest::blocking::Response {
    let mut url = reqwest::Url::parse(&common::api_url(
        addr,
        &format!("/repos/{repo}/api/files/{path}"),
    ))
    .expect("parse file URL");
    url.query_pairs_mut().append_pair("rev", rev);
    common::http_client()
        .get(url)
        .send()
        .unwrap_or_else(|err| panic!("GET {path} at {rev}: {err}"))
}

fn get_file_bytes(addr: &str, repo: &str, path: &str, rev: &str) -> Vec<u8> {
    let response = get_file_response(addr, repo, path, rev);
    assert_eq!(
        response.status().as_u16(),
        200,
        "GET {path} at {rev} answered HTTP {}",
        response.status().as_u16()
    );
    response.bytes().expect("read file bytes").to_vec()
}

fn heads_version(addr: &str) -> u64 {
    let heads = get_json(addr, "/repos/monorepo/api/heads");
    heads["version"].as_u64().expect("heads version")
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

fn agent_main_bytes(index: usize) -> Vec<u8> {
    format!(
        "fn main() {{\n    // agent-{index} changed api main\n    println!(\"agent-{index}\");\n}}\n"
    )
    .into_bytes()
}

fn agent_marker_bytes(index: usize) -> Vec<u8> {
    format!("agent-{index} marker\n").into_bytes()
}

#[test]
fn sparse_clone_materializes_only_requested_paths_with_exact_bytes() {
    let harness = ForgeHarness::start_with_monorepo();
    let clone_dir = harness.tmp.path().join("sparse-clone");

    let output = harness.run(&[
        "clone",
        &harness.repo_url,
        clone_dir.to_str().unwrap(),
        "--workspace",
        "agent-sparse",
        "--sparse",
        "services/api",
    ]);
    common::assert_ok(&output, "sparse clone");

    assert_eq!(
        std::fs::read(clone_dir.join("services/api/main.rs")).expect("services/api/main.rs"),
        API_MAIN,
        "sparse clone must materialize exact main.rs bytes"
    );
    assert_eq!(
        std::fs::read(clone_dir.join("services/api/Cargo.toml")).expect("services/api/Cargo.toml"),
        API_CARGO,
        "sparse clone must materialize exact Cargo.toml bytes"
    );
    assert!(
        !clone_dir.join("services/web").exists(),
        "sparse clone must not materialize services/web"
    );
    assert!(
        !clone_dir.join("README.md").exists(),
        "sparse clone must not materialize README.md"
    );
}

#[test]
fn ephemeral_ci_checkout_is_zero_write_readonly_and_cache_warm() {
    let harness = ForgeHarness::start_with_monorepo();
    let version_before = heads_version(harness.addr());
    let workspaces_before = get_json(harness.addr(), "/repos/monorepo/api/workspaces");
    let cache_dir = harness.tmp.path().join("ci-cache");
    let cache_text = cache_dir.to_string_lossy().into_owned();

    let first_dir = harness.tmp.path().join("ci-first");
    let first = harness.run_with_env(
        &[
            "checkout",
            &harness.repo_url,
            first_dir.to_str().unwrap(),
            "--rev",
            "main",
            "--sparse",
            "services/api",
        ],
        &[("TANDEM_AS", "readonly"), ("TANDEM_CACHE_DIR", &cache_text)],
    );
    common::assert_ok(&first, "readonly ephemeral checkout");
    let first_stdout = common::stdout_str(&first);
    assert!(
        first_stdout.contains("Checked out") && first_stdout.contains("2 files"),
        "checkout summary:\n{first_stdout}"
    );
    assert_eq!(
        std::fs::read(first_dir.join("services/api/main.rs")).expect("main.rs"),
        API_MAIN,
        "ephemeral checkout must write exact main.rs bytes"
    );
    assert_eq!(
        std::fs::read(first_dir.join("services/api/Cargo.toml")).expect("Cargo.toml"),
        API_CARGO,
        "ephemeral checkout must write exact Cargo.toml bytes"
    );
    assert!(
        !first_dir.join("services/web").exists(),
        "ephemeral checkout must not materialize services/web"
    );
    assert!(
        !first_dir.join(".jj").exists(),
        "ephemeral checkout must not create .jj"
    );

    assert_eq!(
        heads_version(harness.addr()),
        version_before,
        "ephemeral checkout must not move or version the global heads"
    );
    let workspaces_after = get_json(harness.addr(), "/repos/monorepo/api/workspaces");
    assert_eq!(
        workspaces_after, workspaces_before,
        "ephemeral checkout must not register a workspace"
    );

    let second_dir = harness.tmp.path().join("ci-second");
    let second = harness.run_with_env(
        &[
            "checkout",
            &harness.repo_url,
            second_dir.to_str().unwrap(),
            "--rev",
            "main",
            "--sparse",
            "services/api",
        ],
        &[("TANDEM_AS", "readonly"), ("TANDEM_CACHE_DIR", &cache_text)],
    );
    common::assert_ok(&second, "warm ephemeral checkout");
    let second_stdout = common::stdout_str(&second);
    assert!(
        second_stdout.contains("0 objects fetched"),
        "warm checkout should fetch no objects:\n{second_stdout}"
    );
    assert_eq!(
        std::fs::read(second_dir.join("services/api/main.rs")).expect("main.rs"),
        API_MAIN
    );
    assert_eq!(
        std::fs::read(second_dir.join("services/api/Cargo.toml")).expect("Cargo.toml"),
        API_CARGO
    );
    assert!(!second_dir.join("services/web").exists());
    assert!(!second_dir.join(".jj").exists());
    assert_eq!(
        heads_version(harness.addr()),
        version_before,
        "warm checkout must not move the global heads"
    );
}

#[test]
fn server_search_finds_matches_outside_sparse_checkout() {
    let harness = ForgeHarness::start_with_monorepo();
    let clone_dir = harness.tmp.path().join("agent-sparse");
    let clone = harness.run(&[
        "clone",
        &harness.repo_url,
        clone_dir.to_str().unwrap(),
        "--workspace",
        "agent-sparse",
        "--sparse",
        "services/api",
    ]);
    common::assert_ok(&clone, "sparse clone");
    assert!(
        !clone_dir.join("services/web").exists(),
        "services/web must not be on disk for the search assertion to mean anything"
    );

    // No --server: the search resolves the linked server from the workspace.
    let json_output = harness.run_in(
        &clone_dir,
        &["search", WEB_NEEDLE, "--rev", "main", "--json"],
    );
    let json = parse_json(&json_output, "td search --json from sparse clone");
    assert_eq!(json["query"], WEB_NEEDLE);
    let matches = json["matches"].as_array().expect("matches array");
    assert!(
        matches.iter().any(|item| {
            item["path"] == "services/web/app.ts"
                && item["lineNumber"] == 2
                && item["line"] == WEB_NEEDLE_LINE
        }),
        "expected match in services/web/app.ts line 2, got: {json}"
    );
    assert_eq!(json["truncated"], false);

    let regex_output = harness.run_in(
        &clone_dir,
        &[
            "search",
            "tandem-web-needle-[0-9]+",
            "--rev",
            "main",
            "--regex",
            "--server",
            &harness.repo_url,
            "--json",
        ],
    );
    let regex_json = parse_json(&regex_output, "td search --regex");
    let regex_matches = regex_json["matches"].as_array().expect("regex matches");
    assert!(
        regex_matches
            .iter()
            .any(|item| { item["path"] == "services/web/app.ts" && item["lineNumber"] == 2 }),
        "regex search did not find services/web/app.ts line 2: {regex_json}"
    );

    let text_output = harness.run(&[
        "search",
        WEB_NEEDLE,
        "--rev",
        "main",
        "--server",
        &harness.repo_url,
    ]);
    common::assert_ok(&text_output, "td search text mode");
    let expected_line = format!("services/web/app.ts:2:{WEB_NEEDLE_LINE}");
    assert!(
        common::stdout_str(&text_output).contains(&expected_line),
        "text search output missing {expected_line:?}:\n{}",
        common::stdout_str(&text_output)
    );
}

#[test]
fn sharded_workspace_concurrency_cold_recovery_and_land() {
    let mut harness = ForgeHarness::start_with_monorepo();
    let version_before = heads_version(harness.addr());

    let repo_url = format!("http://{}/repos/monorepo", harness.addr());
    let handles: Vec<_> = (1..=6)
        .map(|index| {
            let repo_url = repo_url.clone();
            std::thread::spawn(move || {
                let client = TandemClient::connect_with_cache(&repo_url, &[], None, None)
                    .expect("connect client");
                let workspace = format!("agent-{index}");
                let changes = vec![
                    upsert_change(&client, "services/api/main.rs", &agent_main_bytes(index)),
                    upsert_change(
                        &client,
                        &format!("services/api/agent-{index}.txt"),
                        &agent_marker_bytes(index),
                    ),
                ];
                let response = client
                    .forge_snapshot(
                        &workspace,
                        &SnapshotRequest {
                            expected_version: Some(0),
                            base_rev: Some("main".to_string()),
                            description: Some(format!("{workspace} snapshot")),
                            sparse_paths: None,
                            changes,
                        },
                    )
                    .unwrap_or_else(|error| panic!("snapshot {workspace}: {error:#}"));
                assert_eq!(response.workspace, workspace);
                assert_eq!(response.shard_version, 1);
                (workspace, response.commit_id, response.change_id)
            })
        })
        .collect();
    let mut snapshots = Vec::new();
    for handle in handles {
        snapshots.push(handle.join().expect("snapshot thread"));
    }
    snapshots.sort_by(|left, right| left.0.cmp(&right.0));

    assert_eq!(
        heads_version(harness.addr()),
        version_before,
        "sharded workspace snapshots must not move the global heads version"
    );

    let listed = harness.run(&["workspaces", "--server", &harness.repo_url, "--json"]);
    let listed = parse_json(&listed, "td workspaces --json");
    let workspaces = listed["workspaces"].as_array().expect("workspaces array");
    for (name, commit_id, change_id) in &snapshots {
        let workspace = workspaces
            .iter()
            .find(|workspace| workspace["name"] == *name)
            .unwrap_or_else(|| panic!("workspace {name} missing from list: {listed}"));
        assert_eq!(workspace["sharded"], true, "workspace {name} not sharded");
        assert_eq!(workspace["shardVersion"], 1);
        assert_eq!(workspace["commitId"], *commit_id);
        assert_eq!(workspace["changeId"], *change_id);
    }
    let text = harness.run(&["workspaces", "--server", &harness.repo_url]);
    common::assert_ok(&text, "td workspaces text mode");
    let text = common::stdout_str(&text);
    for index in 1..=6 {
        assert!(
            text.contains(&format!("agent-{index}\t")) && text.contains("sharded=true"),
            "text workspaces listing missing agent-{index} or sharded flag:\n{text}"
        );
    }

    // Cold recovery from the bucket into a brand-new empty repository cache.
    harness.restart_cold();
    let recovered = get_json(harness.addr(), "/repos/monorepo/api/workspaces");
    let recovered_workspaces = recovered["workspaces"]
        .as_array()
        .expect("recovered workspaces");
    for (name, commit_id, change_id) in &snapshots {
        let workspace = recovered_workspaces
            .iter()
            .find(|workspace| workspace["name"] == *name)
            .unwrap_or_else(|| panic!("workspace {name} missing after cold restart: {recovered}"));
        assert_eq!(workspace["sharded"], true);
        assert_eq!(workspace["shardVersion"], 1);
        assert_eq!(workspace["commitId"], *commit_id);
        assert_eq!(workspace["changeId"], *change_id);
    }
    assert_eq!(
        get_file_bytes(
            harness.addr(),
            "monorepo",
            "services/api/main.rs",
            "workspace:agent-3",
        ),
        agent_main_bytes(3),
        "cold recovery must serve exact workspace:agent-3 bytes"
    );
    assert_eq!(
        get_file_bytes(
            harness.addr(),
            "monorepo",
            "services/api/agent-3.txt",
            "workspace:agent-3",
        ),
        agent_marker_bytes(3)
    );

    // A workspace-scoped identity cannot move main.
    let denied = harness.run_with_env(
        &[
            "land",
            "workspace:agent-1",
            "--into",
            "main",
            "--server",
            &harness.repo_url,
        ],
        &[("TANDEM_AS", "workspace:agent-1")],
    );
    assert!(
        !denied.status.success(),
        "workspace scope landed onto main successfully"
    );
    let denied_stderr = common::stderr_str(&denied);
    assert!(
        denied_stderr.contains("403") && denied_stderr.contains("main"),
        "scope refusal should name 403 and main:\n{denied_stderr}"
    );

    // Admin lands agent-1 onto main. To do it again changes nothing.
    let land = || {
        let landed = harness.run(&[
            "land",
            "workspace:agent-1",
            "--into",
            "main",
            "--server",
            &harness.repo_url,
        ]);
        common::assert_ok(&landed, "admin land workspace:agent-1 onto main");
        let hint = common::stderr_str(&landed);
        assert!(
            hint.contains("hint: before you edit workspace agent-1 with td again, run `td new`"),
            "{hint}"
        );
        common::stdout_str(&landed)
    };
    let landed = land();
    let id = landed
        .strip_prefix("landed ")
        .and_then(|text| text.strip_suffix(" onto main\n"))
        .expect(&landed);
    assert_eq!(land(), format!("already landed: main stays at {id}\n"));

    let landed_dir = harness.tmp.path().join("landed-main");
    let checkout = harness.run(&[
        "checkout",
        &harness.repo_url,
        landed_dir.to_str().unwrap(),
        "--rev",
        "main",
    ]);
    common::assert_ok(&checkout, "checkout main after land");
    assert_eq!(
        std::fs::read(landed_dir.join("services/api/main.rs")).expect("landed main.rs"),
        agent_main_bytes(1),
        "main must hold agent-1's exact main.rs bytes"
    );
    assert_eq!(
        std::fs::read(landed_dir.join("services/api/agent-1.txt")).expect("agent-1.txt"),
        agent_marker_bytes(1),
        "main must hold agent-1's exact marker bytes"
    );
    assert_eq!(
        std::fs::read(landed_dir.join("services/api/Cargo.toml")).expect("Cargo.toml"),
        API_CARGO,
        "landing must preserve untouched base files"
    );
    assert_eq!(
        std::fs::read(landed_dir.join("services/web/app.ts")).expect("app.ts"),
        WEB_APP,
        "landing must preserve untouched web files"
    );

    // Cold recovery after landing preserves exact landed bytes on main.
    harness.restart_cold();
    assert_eq!(
        get_file_bytes(harness.addr(), "monorepo", "services/api/main.rs", "main",),
        agent_main_bytes(1),
        "cold restart must preserve landed main.rs bytes"
    );
    assert_eq!(
        get_file_bytes(
            harness.addr(),
            "monorepo",
            "services/api/agent-1.txt",
            "main",
        ),
        agent_marker_bytes(1)
    );
    assert_eq!(
        get_file_bytes(harness.addr(), "monorepo", "services/web/app.ts", "main",),
        WEB_APP
    );

    // agent-2 branched from the old main (base_rev before agent-1 landed)
    // and changed the same file, so landing it must fail with a 409 conflict.
    let conflict = harness.run(&[
        "land",
        "workspace:agent-2",
        "--into",
        "main",
        "--server",
        &harness.repo_url,
    ]);
    assert!(
        !conflict.status.success(),
        "conflicting land of agent-2 succeeded"
    );
    let conflict_stderr = common::stderr_str(&conflict);
    assert!(
        conflict_stderr.contains("409"),
        "conflict refusal should name HTTP 409:\n{conflict_stderr}"
    );
    assert!(
        conflict_stderr.contains("services/api/main.rs"),
        "conflict refusal should name the conflicted path:\n{conflict_stderr}"
    );
    assert!(
        conflict_stderr.to_lowercase().contains("conflict"),
        "conflict refusal should mention the conflict:\n{conflict_stderr}"
    );
    assert_eq!(
        get_file_bytes(harness.addr(), "monorepo", "services/api/main.rs", "main",),
        agent_main_bytes(1),
        "refused conflicting land must leave main holding agent-1's bytes"
    );
    assert_eq!(
        get_file_response(
            harness.addr(),
            "monorepo",
            "services/api/agent-2.txt",
            "main",
        )
        .status()
        .as_u16(),
        404,
        "refused conflicting land must not add agent-2's file to main"
    );
}

#[test]
fn ci_checks_report_list_permissions_and_openapi() {
    let harness = ForgeHarness::start_with_monorepo();
    let admin_base_url = format!("http://{}/repos/monorepo", harness.addr());
    let client = TandemClient::connect_with_cache(&admin_base_url, &[], None, None)
        .expect("connect admin client");
    let snapshot = client
        .forge_snapshot(
            "agent-ci",
            &SnapshotRequest {
                expected_version: Some(0),
                base_rev: Some("main".to_string()),
                description: Some("agent-ci check fixture".to_string()),
                sparse_paths: None,
                changes: vec![upsert_change(
                    &client,
                    "services/api/main.rs",
                    &agent_main_bytes(9),
                )],
            },
        )
        .expect("snapshot agent-ci");
    let landed = parse_json(
        &harness.run(&[
            "land",
            "workspace:agent-ci",
            "--into",
            "main",
            "--server",
            &harness.repo_url,
            "--json",
        ]),
        "land agent-ci onto main",
    );
    assert_eq!(landed["changeId"], snapshot.change_id);
    let landed_commit = landed["landedCommitId"]
        .as_str()
        .expect("landed commit id")
        .to_string();

    let report = parse_json(
        &harness.run_with_env(
            &[
                "checks",
                "report",
                "--server",
                &harness.repo_url,
                "--name",
                "unit",
                "--status",
                "passed",
                "--rev",
                "main",
                "--summary",
                "all green",
                "--json",
            ],
            &[("TANDEM_AS", "ci")],
        ),
        "td checks report as ci",
    );
    assert_eq!(report["name"], "unit");
    assert_eq!(report["status"], "passed");
    assert_eq!(report["reporter"], "local:ci");
    assert_eq!(report["summary"], "all green");
    assert_eq!(report["changeId"], snapshot.change_id);
    assert_eq!(report["commitId"], landed_commit);

    for identity in ["readonly", "workspace:agent-1"] {
        let denied = harness.run_with_env(
            &[
                "checks",
                "report",
                "--server",
                &harness.repo_url,
                "--name",
                "unit",
                "--status",
                "passed",
                "--rev",
                "main",
                "--summary",
                "should not land",
            ],
            &[("TANDEM_AS", identity)],
        );
        assert!(
            !denied.status.success(),
            "checks report as {identity} unexpectedly succeeded"
        );
        let stderr = common::stderr_str(&denied);
        assert!(
            stderr.contains("403") && stderr.contains("cannot report CI checks"),
            "checks report refusal as {identity} should name 403:\n{stderr}"
        );
    }

    let listed = parse_json(
        &harness.run(&[
            "checks",
            "list",
            "--server",
            &harness.repo_url,
            "--rev",
            "main",
            "--json",
        ]),
        "td checks list --json",
    );
    let checks = listed["checks"].as_array().expect("checks array");
    assert_eq!(checks.len(), 1, "listed checks: {listed}");
    assert_eq!(checks[0]["name"], "unit");
    assert_eq!(checks[0]["status"], "passed");
    assert_eq!(checks[0]["reporter"], "local:ci");
    assert_eq!(checks[0]["summary"], "all green");
    assert_eq!(checks[0]["changeId"], snapshot.change_id);
    assert_eq!(checks[0]["commitId"], landed_commit);

    let openapi = get_json(harness.addr(), "/api/openapi.json");
    assert_eq!(openapi["openapi"], "3.1.0");
    for path in [
        "/api/checks",
        "/api/land",
        "/api/objects:stream",
        "/api/ops:stream",
        "/api/workspaces/{id}/snapshot",
    ] {
        assert!(
            openapi["paths"].get(path).is_some(),
            "OpenAPI document is missing path {path}"
        );
    }
}
