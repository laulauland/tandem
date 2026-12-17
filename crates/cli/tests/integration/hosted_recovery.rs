use std::process::{Command, Stdio};
use std::time::Duration;

use crate::common::{
    self, assert_ok, free_addr, isolate_env, isolated_home, run_tandem_in_with_env,
    spawn_server_with_args_and_env_with_lines,
};

#[test]
fn named_repository_recovers_exact_bytes_and_accepts_another_publish() {
    let temporary = tempfile::tempdir().unwrap();
    let home = isolated_home(temporary.path());
    let cache = temporary.path().join("host-cache");
    let bucket = temporary.path().join("bucket");
    let distribution = temporary.path().join("distribution");
    std::fs::create_dir_all(&distribution).unwrap();
    std::fs::copy(
        common::tandem_bin(),
        distribution.join(if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            "td-aarch64-apple-darwin"
        } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
            "td-aarch64-unknown-linux-gnu"
        } else {
            "td-x86_64-unknown-linux-gnu"
        }),
    )
    .unwrap();
    let address = free_addr();
    let bucket_text = std::env::var("TANDEM_TEST_S3_BUCKET")
        .map(|base| {
            // Credentials stay in the AWS environment used by object_store. The
            // bucket URL carries only the bucket and an isolated object prefix.
            let prefix = format!(
                "stage1-hosted-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("system clock")
                    .as_nanos()
            );
            match base.split_once('?') {
                Some((location, query)) => {
                    format!("{}/{prefix}?{query}", location.trim_end_matches('/'))
                }
                None => format!("{}/{prefix}", base.trim_end_matches('/')),
            }
        })
        .unwrap_or_else(|_| bucket.to_string_lossy().to_string());
    let host_secret = jj_tandem_server::generate_admin_token();
    let distribution_text = distribution.to_string_lossy().to_string();
    let public_url = format!("http://{address}");
    let environment = [
        ("TANDEM_ADMIN_TOKEN", host_secret.as_str()),
        ("TANDEM_DISTRIBUTION_DIR", distribution_text.as_str()),
        ("TANDEM_PUBLIC_URL", public_url.as_str()),
    ];
    let (child, lines) = spawn_server_with_args_and_env_with_lines(
        &cache,
        &address,
        &[
            "--hosted",
            "--bucket",
            bucket_text.as_str(),
            "--log-level",
            "info",
        ],
        &environment,
        &home,
    );
    let mut server = ProcessGuard::with_lines(child, lines);
    let serving_pid = server.child.id();
    server.wait_for_listening(&address);
    let installed_td = install_from_host(&address, temporary.path(), &home);
    let credentials = home.join(".config/td/credentials");
    let installed_credentials = std::fs::read(&credentials).unwrap();
    install_from_host(&address, temporary.path(), &home);
    assert_eq!(
        std::fs::read(&credentials).unwrap(),
        installed_credentials,
        "reinstall replaced the existing same-host owner credential"
    );
    let forged = format!("{address} = tdmo_{}_{}\n", "0".repeat(64), "0".repeat(64));
    std::fs::write(&credentials, forged.as_bytes()).unwrap();
    install_from_host(&address, temporary.path(), &home);
    let repaired_credentials = std::fs::read(&credentials).unwrap();
    assert_ne!(
        repaired_credentials,
        forged.as_bytes(),
        "reinstall preserved a shaped but invalid owner credential"
    );
    let owner_token = std::str::from_utf8(&repaired_credentials)
        .unwrap()
        .split_once('=')
        .unwrap()
        .1
        .trim();
    let second_owner = create_owner(&address, &host_secret);
    let second_owner_token = second_owner["token"].as_str().unwrap();
    let repository_address = format!("http://{address}/acme/stage-one");
    let second_repository_address = format!("http://{address}/beta/stage-two");
    let first = temporary.path().join("first");
    let first_text = first.to_string_lossy().to_string();
    let peer = temporary.path().join("peer");
    let peer_text = peer.to_string_lossy().to_string();
    std::thread::scope(|scope| {
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let first_barrier = barrier.clone();
        let installed_td = &installed_td;
        let repository_address = &repository_address;
        let first_text = &first_text;
        let peer_text = &peer_text;
        let home = &home;
        let temporary = temporary.path();
        let first_clone = scope.spawn(move || {
            first_barrier.wait();
            run_binary_in(
                &installed_td,
                temporary,
                &[
                    "clone",
                    &repository_address,
                    &first_text,
                    "--workspace",
                    "agent-one",
                ],
                &home,
            )
        });
        let peer_clone = scope.spawn(move || {
            barrier.wait();
            run_tandem_in_with_env(
                temporary,
                &[
                    "clone",
                    &repository_address,
                    &peer_text,
                    "--workspace",
                    "agent-peer",
                ],
                &[("TANDEM_TOKEN", owner_token)],
                &home,
            )
        });
        assert_ok(
            &first_clone.join().unwrap(),
            "concurrent installed td clone",
        );
        assert_ok(&peer_clone.join().unwrap(), "concurrent peer clone");
    });
    let second = temporary.path().join("second");
    let second_text = second.to_string_lossy().to_string();
    assert_ok(
        &run_tandem_in_with_env(
            temporary.path(),
            &[
                "clone",
                &second_repository_address,
                &second_text,
                "--workspace",
                "agent-two",
            ],
            &[("TANDEM_TOKEN", second_owner_token)],
            &home,
        ),
        "second owner's hosted clone",
    );
    assert_eq!(
        server.child.id(),
        serving_pid,
        "both repositories use one host"
    );
    let cross_owner = reqwest::blocking::Client::new()
        .get(format!("{second_repository_address}/api/info"))
        .bearer_auth(owner_token)
        .send()
        .unwrap();
    assert_eq!(cross_owner.status(), reqwest::StatusCode::NOT_FOUND);

    let uploaded = reqwest::blocking::Client::new()
        .post(format!("{repository_address}/api/objects/file"))
        .bearer_auth(owner_token)
        .body(b"owner-one-private-object".to_vec())
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    let object_id = uploaded
        .headers()
        .get("tandem-object-id")
        .expect("object response id")
        .to_str()
        .unwrap();
    let object_denied = reqwest::blocking::Client::new()
        .get(format!("{repository_address}/api/objects/file/{object_id}"))
        .bearer_auth(second_owner_token)
        .send()
        .unwrap();
    assert_eq!(object_denied.status(), reqwest::StatusCode::NOT_FOUND);
    let mut forged_owner = owner_token.as_bytes().to_vec();
    let last = forged_owner.last_mut().unwrap();
    *last = if *last == b'a' { b'b' } else { b'a' };
    let forged_owner = String::from_utf8(forged_owner).unwrap();
    let forged = reqwest::blocking::Client::new()
        .get(format!("{repository_address}/api/info"))
        .bearer_auth(forged_owner)
        .send()
        .unwrap();
    assert_eq!(
        forged.status(),
        reqwest::StatusCode::NOT_FOUND,
        "a syntactically valid forged owner token was accepted"
    );

    let workspace: serde_json::Value = reqwest::blocking::Client::new()
        .post(format!("{repository_address}/api/tokens"))
        .bearer_auth(owner_token)
        .json(&serde_json::json!({"workspaceId":"agent-one","ttlSeconds":3600}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let scoped = workspace["token"].as_str().unwrap();
    let repository_scope_denied = reqwest::blocking::Client::new()
        .post(format!(
            "{second_repository_address}/api/workspaces/agent-one/writer"
        ))
        .bearer_auth(scoped)
        .json(&serde_json::json!({"holder":"agent-one","ttlSeconds":30}))
        .send()
        .unwrap();
    assert_eq!(
        repository_scope_denied.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "a workspace token was accepted by another repository"
    );
    let scope_denied = reqwest::blocking::Client::new()
        .post(format!(
            "{repository_address}/api/workspaces/agent-two/writer"
        ))
        .bearer_auth(scoped)
        .json(&serde_json::json!({"holder":"intruder","ttlSeconds":30}))
        .send()
        .unwrap();
    assert_eq!(
        scope_denied.status(),
        reqwest::StatusCode::FORBIDDEN,
        "workspace token escaped its workspace scope"
    );

    let mut expected = Vec::new();
    let mut peer_expected = Vec::new();
    let mut second_expected = Vec::new();
    let mut first_daemon = start_workspace_daemon(&first, &home);
    let mut peer_daemon = start_workspace_daemon(&peer, &home);
    let mut second_daemon = start_workspace_daemon(&second, &home);
    first_daemon.wait_for_output("writer=held");
    peer_daemon.wait_for_output("writer=held");
    second_daemon.wait_for_output("writer=held");
    for round in 0..3u8 {
        expected = vec![0, 1, 255, b'a', round, b'\n'];
        peer_expected = vec![255, 0, b'p', round, b'\n'];
        second_expected = vec![255, 0, b'b', round, b'\n'];
        std::fs::write(first.join("payload.bin"), &expected).unwrap();
        std::fs::write(peer.join("peer.bin"), &peer_expected).unwrap();
        std::fs::write(second.join("payload.bin"), &second_expected).unwrap();
        first_daemon.wait_for_output("published op=");
        peer_daemon.wait_for_output("published op=");
        second_daemon.wait_for_output("published op=");
        assert_eq!(std::fs::read(first.join("payload.bin")).unwrap(), expected);
        assert_eq!(std::fs::read(peer.join("peer.bin")).unwrap(), peer_expected);
    }
    let held_elsewhere = reqwest::blocking::Client::new()
        .post(format!(
            "{repository_address}/api/workspaces/agent-one/writer"
        ))
        .bearer_auth(scoped)
        .json(&serde_json::json!({"holder":"competing-writer","ttlSeconds":30}))
        .send()
        .unwrap();
    assert_eq!(held_elsewhere.status(), reqwest::StatusCode::CONFLICT);
    first_daemon.stop();
    peer_daemon.stop();
    second_daemon.stop();
    server.stop();
    std::fs::rename(&cache, temporary.path().join("discarded-cache")).unwrap();
    let interrupted_recovery = cache.join("repositories/acme/stage-one/.jj");
    std::fs::create_dir_all(&interrupted_recovery).unwrap();
    std::fs::write(
        interrupted_recovery.join("partial"),
        b"interrupted reconstruction",
    )
    .unwrap();

    let (child, lines) = spawn_server_with_args_and_env_with_lines(
        &cache,
        &address,
        &[
            "--hosted",
            "--bucket",
            bucket_text.as_str(),
            "--log-level",
            "info",
        ],
        &environment,
        &home,
    );
    let mut recovered = ProcessGuard::with_lines(child, lines);
    recovered.wait_for_listening(&address);
    let reacquired = reqwest::blocking::Client::new()
        .post(format!(
            "{repository_address}/api/workspaces/agent-one/writer"
        ))
        .bearer_auth(scoped)
        .json(&serde_json::json!({"holder":"reconnected-writer","ttlSeconds":30}))
        .send()
        .unwrap();
    assert_eq!(reacquired.status(), reqwest::StatusCode::OK);
    let fresh = temporary.path().join("fresh");
    let fresh_text = fresh.to_string_lossy().to_string();
    let fresh_environment = [
        ("TANDEM_TOKEN", owner_token),
        ("TANDEM_DISABLE_CACHE", "true"),
    ];
    assert_ok(
        &run_tandem_in_with_env(
            temporary.path(),
            &[
                "clone",
                &repository_address,
                &fresh_text,
                "--workspace",
                "agent-one",
            ],
            &fresh_environment,
            &home,
        ),
        "clone after cache loss",
    );
    assert_eq!(std::fs::read(fresh.join("payload.bin")).unwrap(), expected);
    let peer_revision = run_tandem_in_with_env(
        &fresh,
        &["file", "show", "-r", "agent-peer@", "peer.bin"],
        &fresh_environment,
        &home,
    );
    assert_ok(&peer_revision, "fresh observer reads peer revision");
    assert_eq!(peer_revision.stdout, peer_expected);
    assert!(!interrupted_recovery.join("partial").exists());
    let second_fresh = temporary.path().join("second-fresh");
    let second_fresh_text = second_fresh.to_string_lossy().to_string();
    let second_fresh_environment = [
        ("TANDEM_TOKEN", second_owner_token),
        ("TANDEM_DISABLE_CACHE", "true"),
    ];
    assert_ok(
        &run_tandem_in_with_env(
            temporary.path(),
            &[
                "clone",
                &second_repository_address,
                &second_fresh_text,
                "--workspace",
                "agent-two",
            ],
            &second_fresh_environment,
            &home,
        ),
        "second owner clone after total host cache loss",
    );
    assert_eq!(
        std::fs::read(second_fresh.join("payload.bin")).unwrap(),
        second_expected
    );

    recovered.stop();
    let heads = cache.join("repositories/acme/stage-one/.jj/repo/tandem/heads.json");
    std::fs::write(&heads, b"{").unwrap();
    let (child, lines) = spawn_server_with_args_and_env_with_lines(
        &cache,
        &address,
        &[
            "--hosted",
            "--bucket",
            bucket_text.as_str(),
            "--log-level",
            "info",
        ],
        &environment,
        &home,
    );
    let mut recovered = ProcessGuard::with_lines(child, lines);
    let other_owner = create_owner_when_ready(&address, &host_secret, &mut recovered);
    let other_owner_token = other_owner["token"].as_str().unwrap();
    let after_corruption = temporary.path().join("after-corruption");
    let after_corruption_text = after_corruption.to_string_lossy().to_string();
    assert_ok(
        &run_tandem_in_with_env(
            temporary.path(),
            &[
                "clone",
                &repository_address,
                &after_corruption_text,
                "--workspace",
                "agent-one",
            ],
            &fresh_environment,
            &home,
        ),
        "clone after corrupt cache reconstruction",
    );
    assert_eq!(
        std::fs::read(after_corruption.join("payload.bin")).unwrap(),
        expected
    );

    std::fs::write(
        after_corruption.join("payload.bin"),
        b"published after recovery\0\xff\n",
    )
    .unwrap();
    publish_one_change(&after_corruption, &home);
    let third = temporary.path().join("third");
    let third_text = third.to_string_lossy().to_string();
    assert_ok(
        &run_tandem_in_with_env(
            temporary.path(),
            &[
                "clone",
                &repository_address,
                &third_text,
                "--workspace",
                "agent-one",
            ],
            &fresh_environment,
            &home,
        ),
        "clone after second publish",
    );
    assert_eq!(
        std::fs::read(third.join("payload.bin")).unwrap(),
        b"published after recovery\0\xff\n"
    );

    let denied = run_tandem_in_with_env(
        temporary.path(),
        &[
            "clone",
            &repository_address,
            temporary.path().join("denied").to_str().unwrap(),
            "--workspace",
            "intruder",
        ],
        &[("TANDEM_TOKEN", other_owner_token)],
        &home,
    );
    assert!(
        !denied.status.success(),
        "another owner accessed the repository"
    );
}

#[cfg(unix)]
#[test]
fn installer_preserves_credentials_when_verification_is_unavailable() {
    let temporary = tempfile::tempdir().unwrap();
    let home = isolated_home(temporary.path());
    let fake_bin = temporary.path().join("fake-bin");
    let config = home.join(".config/td");
    std::fs::create_dir_all(&fake_bin).unwrap();
    std::fs::create_dir_all(&config).unwrap();
    common::write_test_executable(
        &fake_bin.join("curl"),
        r#"#!/bin/sh
case "$*" in
  */dl/*)
    previous=""
    for argument in "$@"; do
      if [ "$previous" = "-o" ]; then printf binary >"$argument"; exit 0; fi
      previous="$argument"
    done
    exit 2 ;;
  */install/token/verify*) printf 500; exit 0 ;;
  */install/token*) touch "$MINT_MARKER"; printf '{"token":"tdmo_%064d_%064d"}' 1 1; exit 0 ;;
esac
exit 2
"#,
    );
    let credential = format!(
        "native.example = tdmo_{}_{}\n",
        "a".repeat(64),
        "b".repeat(64)
    );
    let credentials = config.join("credentials");
    std::fs::write(&credentials, &credential).unwrap();
    let installer = temporary.path().join("install.sh");
    std::fs::write(
        &installer,
        include_str!("../../../server/assets/install.sh")
            .replace("@@TANDEM_PUBLIC_URL@@", "https://native.example"),
    )
    .unwrap();
    let marker = temporary.path().join("minted");
    let mut command = Command::new("/bin/sh");
    command.arg(&installer);
    isolate_env(&mut command, &home);
    command.env("TANDEM_INSTALL_BIN_DIR", temporary.path().join("installed"));
    command.env("MINT_MARKER", &marker);
    command.env("PATH", format!("{}:/usr/bin:/bin", fake_bin.display()));
    let output = command.output().unwrap();
    assert!(!output.status.success());
    assert_eq!(std::fs::read(&credentials).unwrap(), credential.as_bytes());
    assert!(!marker.exists(), "installer minted after an ambiguous 500");
}

struct ProcessGuard {
    child: std::process::Child,
    lines: Option<common::lines::Lines>,
}
impl ProcessGuard {
    fn new(child: std::process::Child) -> Self {
        Self { child, lines: None }
    }
    fn with_lines(child: std::process::Child, lines: common::lines::Lines) -> Self {
        Self {
            child,
            lines: Some(lines),
        }
    }
    fn wait_for_listening(&mut self, address: &str) {
        let lines = self.lines.as_mut().expect("host readiness stream");
        if lines
            .wait_for(Duration::from_secs(10), |line| {
                line.contains("tandem server listening on")
            })
            .is_none()
        {
            if let Ok(Some(status)) = self.child.try_wait() {
                panic!("host at {address} exited before announcing readiness ({status})");
            }
            panic!("host at {address} did not announce readiness before deadline");
        }
    }
    fn wait_for_output(&mut self, expected: &str) {
        let lines = self.lines.as_mut().expect("process output stream");
        if lines
            .wait_for(Duration::from_secs(10), |line| line.contains(expected))
            .is_none()
        {
            if let Ok(Some(status)) = self.child.try_wait() {
                panic!(
                    "process exited before output containing {expected:?} ({status}):\n{}",
                    lines.transcript()
                );
            }
            panic!(
                "process produced no output containing {expected:?}:\n{}",
                lines.transcript()
            );
        }
    }
    fn stop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}
impl Drop for ProcessGuard {
    fn drop(&mut self) {
        self.stop();
    }
}

fn publish_one_change(workspace: &std::path::Path, home: &std::path::Path) {
    let mut command = Command::new(common::tandem_bin());
    command.args(["daemon", workspace.to_str().unwrap(), "--debounce-ms", "10"]);
    isolate_env(&mut command, home);
    command.stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = command.spawn().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut daemon = ProcessGuard::new(child);
    let mut lines = common::lines::Lines::from(stdout);
    assert!(
        lines
            .wait_for(Duration::from_secs(10), |line| line
                .starts_with("published op="))
            .is_some(),
        "workspace daemon did not publish:\n{}",
        lines.transcript()
    );
    daemon.stop();
}

fn start_workspace_daemon(workspace: &std::path::Path, home: &std::path::Path) -> ProcessGuard {
    let mut command = Command::new(common::tandem_bin());
    command.args(["daemon", workspace.to_str().unwrap(), "--debounce-ms", "10"]);
    isolate_env(&mut command, home);
    command.stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = command.spawn().unwrap();
    let stdout = child.stdout.take().unwrap();
    ProcessGuard::with_lines(child, common::lines::Lines::from(stdout))
}

fn create_owner_when_ready(
    address: &str,
    host_secret: &str,
    host: &mut ProcessGuard,
) -> serde_json::Value {
    host.wait_for_listening(address);
    create_owner(address, host_secret)
}

fn create_owner(address: &str, host_secret: &str) -> serde_json::Value {
    common::http_client()
        .post(format!("http://{address}/api/owners"))
        .bearer_auth(host_secret)
        .send()
        .expect("send owner creation request")
        .error_for_status()
        .expect("host rejected owner creation after announcing readiness")
        .json()
        .expect("decode owner response")
}

fn install_from_host(
    address: &str,
    temporary: &std::path::Path,
    home: &std::path::Path,
) -> std::path::PathBuf {
    let script = common::http_client()
        .get(format!("http://{address}/install.sh"))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .unwrap();
    let script_path = temporary.join("install.sh");
    std::fs::write(&script_path, script).unwrap();
    let bin = temporary.join("installed-bin");
    let mut command = Command::new("sh");
    command.arg(&script_path);
    isolate_env(&mut command, home);
    command.env("TANDEM_INSTALL_BASE", format!("http://{address}"));
    command.env("TANDEM_INSTALL_BIN_DIR", &bin);
    command.env_remove("TANDEM_INSTALL_TARGET");
    let output = command.output().unwrap();
    assert_ok(&output, "native installer");
    bin.join("td")
}

fn run_binary_in(
    binary: &std::path::Path,
    directory: &std::path::Path,
    args: &[&str],
    home: &std::path::Path,
) -> std::process::Output {
    let mut command = Command::new(binary);
    command.current_dir(directory).args(args);
    isolate_env(&mut command, home);
    command.output().unwrap()
}

#[test]
fn clone_reports_creation_rate_limit_without_creating_a_workspace() {
    let temporary = tempfile::tempdir().unwrap();
    let home = isolated_home(temporary.path());
    let address = free_addr();
    let secret = jj_tandem_server::generate_admin_token();
    let (child, lines) = spawn_server_with_args_and_env_with_lines(
        &temporary.path().join("cache"),
        &address,
        &[
            "--hosted",
            "--log-level",
            "info",
            "--bucket",
            temporary.path().join("bucket").to_str().unwrap(),
        ],
        &[("TANDEM_ADMIN_TOKEN", &secret)],
        &home,
    );
    let mut server = ProcessGuard::with_lines(child, lines);
    server.wait_for_listening(&address);
    let http = reqwest::blocking::Client::new();
    let base = format!("http://{address}");
    let owner: serde_json::Value = http
        .post(format!("{base}/install/token"))
        .send()
        .unwrap()
        .json()
        .unwrap();
    let token = owner["token"].as_str().unwrap();
    for _ in 0..10 {
        assert!(http
            .put(format!("{base}/rate-owner/project"))
            .bearer_auth(token)
            .send()
            .unwrap()
            .status()
            .is_success());
    }
    let destination = temporary.path().join("rejected");
    let url = format!("{base}/rate-owner/another-project");
    let output = run_tandem_in_with_env(
        temporary.path(),
        &[
            "clone",
            &url,
            destination.to_str().unwrap(),
            "--workspace",
            "agent-a",
        ],
        &[("TANDEM_TOKEN", token)],
        &home,
    );
    assert!(!output.status.success());
    let message = String::from_utf8(output.stderr).unwrap();
    assert!(message.contains(&url));
    assert!(message.contains("rate limited; retry in"));
    assert!(!message.contains(token));
    assert!(!destination.exists());
}
