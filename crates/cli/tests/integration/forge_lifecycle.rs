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
        panic!("{context}: invalid JSON: {error}\nstdout:\n{text}\nstderr:\n{}", common::stderr_str(output))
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
        &[("TANDEM_CACHE_DIR", tmp.path().join("client-cache").to_str().unwrap())],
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
        &[("TANDEM_CACHE_DIR", tmp.path().join("client-cache").to_str().unwrap())],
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
        &[("TANDEM_CACHE_DIR", tmp.path().join("client-cache").to_str().unwrap())],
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
        stderr.contains("missing") && stderr.contains("--create") && stderr.contains("td repo create"),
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
