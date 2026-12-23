//! The self-hosted forge lifecycle driven through the CLI: identity, catalog,
//! Git import, tokenless clone, publish, cold cache recovery from the bucket,
//! and deletion.

use crate::common;

use std::path::Path;
use std::process::Child;

use tempfile::TempDir;

struct ForgeProcess {
    child: Child,
    addr: String,
}

impl ForgeProcess {
    fn start(repo: &Path, addr: &str, bucket: &Path, home: &Path) -> Self {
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

fn create_source_git(dir: &Path) -> (std::path::PathBuf, Vec<u8>, Vec<u8>, String) {
    let source = dir.join("source-git");
    std::fs::create_dir_all(&source).unwrap();
    common::assert_ok(
        &common::run_git_in(&source, &["init", "-q", "-b", "main"]),
        "git init",
    );
    common::assert_ok(
        &common::run_git_in(&source, &["config", "user.name", "Forge Test"]),
        "git config name",
    );
    common::assert_ok(
        &common::run_git_in(&source, &["config", "user.email", "forge@example.com"]),
        "git config email",
    );
    common::assert_ok(
        &common::run_git_in(&source, &["config", "commit.gpgsign", "false"]),
        "git config gpgsign",
    );
    let root_bytes = b"imported git bytes \x00\xff\n".to_vec();
    let nested_bytes = b"nested from git\n".to_vec();
    std::fs::write(source.join("hello.txt"), &root_bytes).unwrap();
    std::fs::create_dir_all(source.join("nested")).unwrap();
    std::fs::write(source.join("nested/readme.txt"), &nested_bytes).unwrap();
    common::assert_ok(&common::run_git_in(&source, &["add", "--all"]), "git add");
    common::assert_ok(
        &common::run_git_in(&source, &["commit", "-q", "-m", "initial import"]),
        "git commit",
    );
    let tip_output = common::run_git_in(&source, &["rev-parse", "HEAD"]);
    common::assert_ok(&tip_output, "git rev-parse HEAD");
    let tip = common::stdout_str(&tip_output).trim().to_string();
    (source, root_bytes, nested_bytes, tip)
}

fn parse_json(output: &std::process::Output, context: &str) -> serde_json::Value {
    let text = common::stdout_str(output);
    serde_json::from_str(&text).unwrap_or_else(|error| {
        panic!(
            "{context}: invalid JSON: {error}\nstdout:\n{text}\nstderr:\n{}",
            common::stderr_str(output)
        )
    })
}

#[test]
fn forge_imports_clones_publishes_recovers_from_bucket_and_deletes() {
    let tmp = TempDir::new().unwrap();
    let home = common::isolated_home(tmp.path());
    let bucket = tmp.path().join("bucket");
    std::fs::create_dir_all(&bucket).unwrap();
    let first_cache = tmp.path().join("forge-cache");
    let second_cache = tmp.path().join("forge-cache-cold");
    std::fs::create_dir_all(&first_cache).unwrap();
    std::fs::create_dir_all(&second_cache).unwrap();

    let addr = common::free_addr();
    let mut forge = ForgeProcess::start(&first_cache, &addr, &bucket, &home);
    let base = format!("http://{}", forge.addr);

    // ── Identity over the unauthenticated local forge ────────────────
    let whoami_output = common::run_tandem_in(
        tmp.path(),
        &["whoami", "--server", &forge.addr, "--json"],
        &home,
    );
    common::assert_ok(&whoami_output, "td whoami --json");
    let whoami = parse_json(&whoami_output, "whoami");
    assert_eq!(whoami["identity"], "local");
    assert_eq!(whoami["authMode"], "none");
    assert_eq!(whoami["role"], "admin");
    assert_eq!(whoami["workspace"], serde_json::Value::Null);
    assert_eq!(whoami["repos"], serde_json::json!(["*"]));

    // ── Repository creation and listing ──────────────────────────────
    let create_output = common::run_tandem_in(
        tmp.path(),
        &[
            "repo",
            "create",
            "--server",
            &forge.addr,
            "project",
            "--description",
            "forge lifecycle project",
            "--json",
        ],
        &home,
    );
    common::assert_ok(&create_output, "td repo create");
    let created = parse_json(&create_output, "repo create");
    assert_eq!(created["name"], "project");
    assert_eq!(created["description"], "forge lifecycle project");

    let list_output = common::run_tandem_in(
        tmp.path(),
        &["repo", "list", "--server", &forge.addr, "--json"],
        &home,
    );
    common::assert_ok(&list_output, "td repo list");
    let listed = parse_json(&list_output, "repo list");
    assert!(
        listed["repos"]
            .as_array()
            .unwrap()
            .iter()
            .any(|repo| repo["name"] == "project"),
        "project missing from repo list: {listed}"
    );
    assert_eq!(forge.addr, addr);

    // ── Import a local Git repository ────────────────────────────────
    let (source, root_bytes, nested_bytes, tip) = create_source_git(tmp.path());
    let source_text = source.to_string_lossy().into_owned();
    let import_output = common::run_tandem_in(
        tmp.path(),
        &[
            "repo",
            "import",
            "--server",
            &forge.addr,
            &source_text,
            "imported",
            "--branch",
            "main",
            "--json",
        ],
        &home,
    );
    common::assert_ok(&import_output, "td repo import");
    let imported = parse_json(&import_output, "repo import");
    assert_eq!(imported["repo"]["name"], "imported");
    assert!(
        imported["importedBookmarks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|bookmark| bookmark == "main"),
        "imported bookmarks: {imported}"
    );
    assert_eq!(imported["headCommitId"], tip);

    // ── Clone the imported repository tokenlessly ────────────────────
    let clone_dir = tmp.path().join("cloned");
    let clone_output = common::run_tandem_in_with_env(
        tmp.path(),
        &[
            "clone",
            &format!("{base}/repos/imported"),
            clone_dir.to_str().unwrap(),
            "--workspace",
            "agent-a",
        ],
        &[(
            "TANDEM_CACHE_DIR",
            tmp.path().join("client-cache").to_str().unwrap(),
        )],
        &home,
    );
    common::assert_ok(&clone_output, "td clone imported repository");
    assert_eq!(
        std::fs::read(clone_dir.join("hello.txt")).expect("hello.txt materialized"),
        root_bytes,
        "imported root file bytes"
    );
    assert_eq!(
        std::fs::read(clone_dir.join("nested/readme.txt")).expect("nested/readme.txt materialized"),
        nested_bytes,
        "imported nested file bytes"
    );

    // ── Publish a new file through Tandem ────────────────────────────
    let new_bytes = b"published through tandem \x00\xff\n".to_vec();
    std::fs::write(clone_dir.join("new.txt"), &new_bytes).unwrap();
    let publish_output = common::run_tandem_in_with_env(
        &clone_dir,
        &["new", "-m", "publish new file"],
        &[(
            "TANDEM_CACHE_DIR",
            tmp.path().join("client-cache").to_str().unwrap(),
        )],
        &home,
    );
    common::assert_ok(&publish_output, "publish new file");
    let show = common::run_tandem_in_with_env(
        &clone_dir,
        &[
            "file",
            "show",
            "--ignore-working-copy",
            "-r",
            "agent-a@",
            "new.txt",
        ],
        &[(
            "TANDEM_CACHE_DIR",
            tmp.path().join("client-cache").to_str().unwrap(),
        )],
        &home,
    );
    common::assert_ok(&show, "read published new.txt from server");
    assert_eq!(show.stdout, new_bytes);

    // ── Restart against an empty cache dir and the same bucket ───────
    forge.stop();
    let restarted_addr = common::free_addr();
    forge = ForgeProcess::start(&second_cache, &restarted_addr, &bucket, &home);
    let restarted_base = format!("http://{}", forge.addr);

    let list_after_restart = common::run_tandem_in(
        tmp.path(),
        &["repo", "list", "--server", &forge.addr, "--json"],
        &home,
    );
    common::assert_ok(&list_after_restart, "td repo list after cold restart");
    let listed_after = parse_json(&list_after_restart, "repo list after restart");
    for expected in ["imported", "project"] {
        assert!(
            listed_after["repos"]
                .as_array()
                .unwrap()
                .iter()
                .any(|repo| repo["name"] == expected),
            "{expected} missing after cold restart: {listed_after}"
        );
    }

    // A fresh client cache directory proves the bytes came from the bucket,
    // not from the first clone's local cache.
    let recovered_dir = tmp.path().join("recovered");
    let fresh_cache = tmp.path().join("fresh-client-cache");
    let recover_output = common::run_tandem_in_with_env(
        tmp.path(),
        &[
            "clone",
            &format!("{restarted_base}/repos/imported"),
            recovered_dir.to_str().unwrap(),
            "--workspace",
            "agent-a",
        ],
        &[("TANDEM_CACHE_DIR", fresh_cache.to_str().unwrap())],
        &home,
    );
    common::assert_ok(&recover_output, "clone after cold restart");
    assert_eq!(
        std::fs::read(recovered_dir.join("hello.txt")).expect("hello.txt recovered"),
        root_bytes,
        "imported root file bytes after cold recovery"
    );
    assert_eq!(
        std::fs::read(recovered_dir.join("nested/readme.txt"))
            .expect("nested/readme.txt recovered"),
        nested_bytes,
        "imported nested file bytes after cold recovery"
    );
    assert_eq!(
        std::fs::read(recovered_dir.join("new.txt")).expect("new.txt recovered"),
        new_bytes,
        "Tandem publish bytes after cold recovery"
    );

    // ── Delete the repository ────────────────────────────────────────
    let delete_output = common::run_tandem_in(
        tmp.path(),
        &["repo", "delete", "--server", &forge.addr, "imported"],
        &home,
    );
    common::assert_ok(&delete_output, "td repo delete");
    let list_after_delete = common::run_tandem_in(
        tmp.path(),
        &["repo", "list", "--server", &forge.addr, "--json"],
        &home,
    );
    common::assert_ok(&list_after_delete, "td repo list after delete");
    let listed_after_delete = parse_json(&list_after_delete, "repo list after delete");
    assert!(
        !listed_after_delete["repos"]
            .as_array()
            .unwrap()
            .iter()
            .any(|repo| repo["name"] == "imported"),
        "deleted repository still listed: {listed_after_delete}"
    );
}

#[test]
fn clone_reports_missing_repository_and_creates_it_with_create_flag() {
    let tmp = TempDir::new().unwrap();
    let home = common::isolated_home(tmp.path());
    let bucket = tmp.path().join("bucket");
    std::fs::create_dir_all(&bucket).unwrap();
    let cache = tmp.path().join("forge-cache");
    std::fs::create_dir_all(&cache).unwrap();
    let addr = common::free_addr();
    let forge = ForgeProcess::start(&cache, &addr, &bucket, &home);
    let repo_url = format!("http://{}/repos/missing", forge.addr);

    let invalid = common::run_tandem_in(
        tmp.path(),
        &[
            "clone",
            &repo_url,
            "invalid",
            "--create",
            "--sparse",
            "../outside",
        ],
        &home,
    );
    assert!(!invalid.status.success());
    assert!(common::stderr_str(&invalid).contains("invalid sparse path"));

    // Invalid sparse input must leave the repository uncreated.
    let first = tmp.path().join("first");
    let fail = common::run_tandem_in(
        tmp.path(),
        &[
            "clone",
            &repo_url,
            first.to_str().unwrap(),
            "--workspace",
            "agent-a",
        ],
        &home,
    );
    assert!(!fail.status.success(), "clone of a missing repo succeeded");
    let stderr = common::stderr_str(&fail);
    assert!(
        stderr.contains("missing")
            && stderr.contains("--create")
            && stderr.contains("td repo create"),
        "missing-repository error should name the repo and the two ways to create it:\n{stderr}"
    );

    let created_dir = tmp.path().join("created");
    let create = common::run_tandem_in(
        tmp.path(),
        &[
            "clone",
            &repo_url,
            created_dir.to_str().unwrap(),
            "--workspace",
            "agent-a",
            "--create",
        ],
        &home,
    );
    common::assert_ok(&create, "clone --create missing repository");
    assert!(created_dir.join(".jj").is_dir());
    let listed = common::run_tandem_in(
        tmp.path(),
        &["repo", "list", "--server", &forge.addr, "--json"],
        &home,
    );
    common::assert_ok(&listed, "repo list after clone --create");
    let listed = parse_json(&listed, "repo list");
    assert!(
        listed["repos"]
            .as_array()
            .unwrap()
            .iter()
            .any(|repo| repo["name"] == "missing"),
        "clone --create did not create the repository: {listed}"
    );
}

fn replace_bytes(bytes: &[u8], old: &[u8], new: &[u8]) -> Vec<u8> {
    let at = bytes
        .windows(old.len())
        .position(|part| part == old)
        .unwrap();
    [&bytes[..at], new, &bytes[at + old.len()..]].concat()
}

#[test]
fn forge_bundle_import_export_compacted_cold_recovery_and_purge() {
    use std::os::unix::fs::PermissionsExt as _;

    let tmp = TempDir::new().unwrap();
    let home = common::isolated_home(tmp.path());
    let bucket = tmp.path().join("bucket");
    let first_cache = tmp.path().join("forge-cache");
    let second_cache = tmp.path().join("forge-cache-cold");
    let client_cache = tmp.path().join("client-cache");
    std::fs::create_dir_all(&bucket).unwrap();
    std::fs::create_dir_all(&first_cache).unwrap();
    std::fs::create_dir_all(&second_cache).unwrap();
    std::fs::create_dir_all(&client_cache).unwrap();

    // Multi-branch local Git repo with nested bytes and an executable script.
    let source = tmp.path().join("multi-branch-src");
    std::fs::create_dir_all(source.join("nested")).unwrap();
    common::assert_ok(
        &common::run_git_in(&source, &["init", "-q", "-b", "main"]),
        "git init",
    );
    common::assert_ok(
        &common::run_git_in(&source, &["config", "user.name", "Lifecycle Test"]),
        "git config name",
    );
    common::assert_ok(
        &common::run_git_in(&source, &["config", "user.email", "life@example.com"]),
        "git config email",
    );
    common::assert_ok(
        &common::run_git_in(&source, &["config", "commit.gpgsign", "false"]),
        "git config gpgsign",
    );
    let nested_bytes = b"nested bundle bytes \x00\xff\n".to_vec();
    let script_bytes = b"#!/bin/sh\necho hi\n".to_vec();
    std::fs::write(source.join("nested/data.bin"), &nested_bytes).unwrap();
    let script_path = source.join("run.sh");
    std::fs::write(&script_path, &script_bytes).unwrap();
    let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script_path, perms).unwrap();
    common::assert_ok(&common::run_git_in(&source, &["add", "--all"]), "git add 1");
    common::assert_ok(
        &common::run_git_in(&source, &["commit", "-q", "-m", "base commit"]),
        "git commit 1",
    );
    let feature_sha = common::stdout_str(&common::run_git_in(&source, &["rev-parse", "HEAD"]))
        .trim()
        .to_string();
    common::assert_ok(
        &common::run_git_in(&source, &["branch", "feature"]),
        "branch feature",
    );

    let main_extra = b"second main commit\n".to_vec();
    std::fs::write(source.join("main.txt"), &main_extra).unwrap();
    common::assert_ok(&common::run_git_in(&source, &["add", "--all"]), "git add 2");
    common::assert_ok(
        &common::run_git_in(&source, &["commit", "-q", "-m", "main commit"]),
        "git commit 2",
    );

    // Old Git clients wrote group-writable files. jj does not write that mode.
    let main_tree = common::run_git_in(&source, &["cat-file", "tree", "main^{tree}"]);
    let old_tree = replace_bytes(&main_tree.stdout, b"100644 main.txt", b"100664 main.txt");
    std::fs::write(tmp.path().join("old-tree"), &old_tree).unwrap();
    let git_id = |args: &[&str]| {
        let output = common::run_git_in(&source, args);
        common::assert_ok(&output, args[0]);
        common::stdout_str(&output).trim().to_string()
    };
    let old_tree_id = git_id(&[
        "hash-object",
        "-w",
        "-t",
        "tree",
        "--literally",
        "../old-tree",
    ]);
    let old_commit = git_id(&["commit-tree", "-p", "main", "-m", "old modes", &old_tree_id]);
    git_id(&["update-ref", "refs/heads/main", &old_commit]);
    git_id(&["reset", "-q", "--hard"]);

    let addr = common::free_addr();
    let mut forge = ForgeProcess::start(&first_cache, &addr, &bucket, &home);
    let source_str = source.to_string_lossy().into_owned();

    // Default import uploads a Git bundle from the client.
    let imported = common::run_tandem_in(
        tmp.path(),
        &[
            "repo",
            "import",
            "--server",
            &forge.addr,
            &source_str,
            "bundle-repo",
            "--branch",
            "main",
            "--json",
        ],
        &home,
    );
    common::assert_ok(&imported, "td repo import (bundle default)");
    let imported_json = parse_json(&imported, "bundle import");
    assert_eq!(imported_json["repo"]["name"], "bundle-repo");

    // Clone, publish a change, and move main.
    let clone_dir = tmp.path().join("bundle-clone");
    let env = [("TANDEM_CACHE_DIR", client_cache.to_str().unwrap())];
    common::assert_ok(
        &common::run_tandem_in_with_env(
            tmp.path(),
            &[
                "clone",
                &format!("http://{}/bundle-repo", forge.addr),
                clone_dir.to_str().unwrap(),
                "--workspace",
                "agent-a",
            ],
            &env,
            &home,
        ),
        "td clone bundle-repo",
    );
    let landed_bytes = b"landed in tandem\n".to_vec();
    std::fs::write(clone_dir.join("landed.txt"), &landed_bytes).unwrap();
    common::assert_ok(
        &common::run_tandem_in_with_env(&clone_dir, &["describe", "-m", "add landed"], &env, &home),
        "td describe",
    );
    common::assert_ok(
        &common::run_tandem_in_with_env(
            &clone_dir,
            &["bookmark", "set", "main", "-r", "@"],
            &env,
            &home,
        ),
        "td bookmark set main",
    );
    let main_log = common::run_tandem_in_with_env(
        &clone_dir,
        &["log", "-r", "main", "--no-graph", "-T", "commit_id"],
        &env,
        &home,
    );
    common::assert_ok(&main_log, "read main commit id");
    let landed_main_sha = common::stdout_str(&main_log).trim().to_string();

    // Compact with GC, then cold-restart with an empty cache dir.
    common::assert_ok(
        &common::run_tandem_in(
            tmp.path(),
            &[
                "repo",
                "compact",
                "--server",
                &forge.addr,
                "bundle-repo",
                "--gc",
                "--json",
            ],
            &home,
        ),
        "td repo compact --gc",
    );
    forge.stop();
    let cold_addr = common::free_addr();
    forge = ForgeProcess::start(&second_cache, &cold_addr, &bucket, &home);

    // A client without a cache reads the commit with the old modes.
    let cold_clone = tmp.path().join("cold-clone");
    let cold_client_cache = tmp.path().join("cold-client-cache");
    let cold_env = [("TANDEM_CACHE_DIR", cold_client_cache.to_str().unwrap())];
    common::assert_ok(
        &common::run_tandem_in_with_env(
            tmp.path(),
            &[
                "clone",
                &format!("http://{}/bundle-repo", forge.addr),
                cold_clone.to_str().unwrap(),
                "--workspace",
                "agent-b",
            ],
            &cold_env,
            &home,
        ),
        "td clone from the cold host",
    );
    common::assert_ok(
        &common::run_tandem_in_with_env(&cold_clone, &["new", &old_commit], &cold_env, &home),
        "td new on the old commit",
    );
    assert_eq!(
        std::fs::read(cold_clone.join("main.txt")).unwrap(),
        main_extra
    );
    assert_eq!(
        std::fs::read(cold_clone.join("nested/data.bin")).unwrap(),
        nested_bytes
    );

    // Export both unpacked Git repo and raw bundle file from cold-recovered host.
    let export_dir = tmp.path().join("exported-git");
    let export_bundle = tmp.path().join("exported.bundle");
    let repo_url = format!("http://{}/bundle-repo", forge.addr);
    let export_dir_out = common::run_tandem_in(
        tmp.path(),
        &[
            "repo",
            "export",
            "--server",
            &repo_url,
            export_dir.to_str().unwrap(),
            "--json",
        ],
        &home,
    );
    common::assert_ok(&export_dir_out, "td repo export (unpacked)");
    let export_bundle_out = common::run_tandem_in(
        tmp.path(),
        &[
            "repo",
            "export",
            "--server",
            &repo_url,
            export_bundle.to_str().unwrap(),
            "--bundle",
            "--json",
        ],
        &home,
    );
    common::assert_ok(&export_bundle_out, "td repo export (--bundle)");
    assert!(std::fs::read(&export_bundle)
        .unwrap()
        .starts_with(b"# v2 git bundle"));
    common::assert_ok(
        &common::run_git_in(&export_dir, &["fsck", "--full"]),
        "git fsck of the export",
    );
    assert_eq!(
        common::run_git_in(&export_dir, &["cat-file", "tree", &old_tree_id]).stdout,
        old_tree
    );
    assert_eq!(
        common::stdout_str(&common::run_git_in(&export_dir, &["rev-parse", "main^"])).trim(),
        old_commit
    );

    let branches = common::stdout_str(&common::run_git_in(
        &export_dir,
        &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
    ));
    let branch_list: Vec<&str> = branches.lines().filter(|l| !l.is_empty()).collect();
    assert_eq!(branch_list, vec!["feature", "main"]);
    assert_eq!(
        common::stdout_str(&common::run_git_in(&export_dir, &["rev-parse", "feature"])).trim(),
        feature_sha
    );
    assert_eq!(
        common::stdout_str(&common::run_git_in(&export_dir, &["rev-parse", "main"])).trim(),
        landed_main_sha
    );
    assert_eq!(
        std::fs::read(export_dir.join("nested/data.bin")).unwrap(),
        nested_bytes
    );
    assert_eq!(
        std::fs::read(export_dir.join("main.txt")).unwrap(),
        main_extra
    );
    assert_eq!(
        std::fs::read(export_dir.join("landed.txt")).unwrap(),
        landed_bytes
    );
    assert_eq!(
        std::fs::read(export_dir.join("run.sh")).unwrap(),
        script_bytes
    );
    assert_eq!(
        std::fs::metadata(export_dir.join("run.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0o111
    );

    // Also exercise --server-local import and soft delete vs --purge.
    common::assert_ok(
        &common::run_tandem_in(
            tmp.path(),
            &[
                "repo",
                "import",
                "--server",
                &forge.addr,
                "--server-local",
                &source_str,
                "server-local-repo",
                "--json",
            ],
            &home,
        ),
        "td repo import --server-local",
    );
    let server_local_export = tmp.path().join("server-local-export");
    common::assert_ok(
        &common::run_tandem_in(
            tmp.path(),
            &[
                "repo",
                "export",
                "--server",
                &format!("http://{}/server-local-repo", forge.addr),
                server_local_export.to_str().unwrap(),
                "--json",
            ],
            &home,
        ),
        "export server-local-repo",
    );
    assert_eq!(
        std::fs::read(server_local_export.join("nested/data.bin")).unwrap(),
        nested_bytes
    );

    let soft_bucket = common::repository_dir(&bucket, "server-local-repo");
    assert!(soft_bucket.exists());
    common::assert_ok(
        &common::run_tandem_in(
            tmp.path(),
            &[
                "repo",
                "delete",
                "--server",
                &forge.addr,
                "server-local-repo",
            ],
            &home,
        ),
        "soft delete server-local-repo",
    );
    assert!(
        soft_bucket.exists(),
        "soft delete should leave bucket prefix intact"
    );

    let purge_bucket = common::repository_dir(&bucket, "bundle-repo");
    assert!(purge_bucket.exists());
    common::assert_ok(
        &common::run_tandem_in(
            tmp.path(),
            &[
                "repo",
                "delete",
                "--server",
                &forge.addr,
                "bundle-repo",
                "--purge",
            ],
            &home,
        ),
        "purge delete bundle-repo",
    );
    let remaining: Vec<_> = if purge_bucket.exists() {
        walk_files(&purge_bucket)
            .into_iter()
            .filter(|path| {
                path.file_name().and_then(|name| name.to_str()) != Some(".tandem-bucket-lock")
            })
            .collect()
    } else {
        Vec::new()
    };
    assert!(
        remaining.is_empty(),
        "purged repository left bucket files behind: {remaining:?}"
    );
}

fn walk_files(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(walk_files(&path));
        } else {
            out.push(path);
        }
    }
    out
}
