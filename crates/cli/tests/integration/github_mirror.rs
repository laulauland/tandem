//! End-to-end GitHub App push mirror flow through the real `tandem` binary:
//! configure mirror via `td repo mirror set`, sync via `td repo mirror sync`,
//! survive compaction and cold recovery from an empty cache directory, push
//! automatically via the event-driven background mirror worker, enforce admin
//! auth on mirror mutations, and redact secrets from errors and bucket state.

use crate::common;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, RawQuery, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use jj_tandem_client::{FileChange, FileChangeAction, SnapshotRequest, TandemClient};
use jj_tandem_protocol::forge::{
    GitHubMirrorResponse, MirrorSyncResponse, MirrorSyncState,
};
use jj_tandem_protocol::hex::to_hex;
use jj_tandem_protocol::wire;
use tempfile::TempDir;

const APP_ID: u64 = 7331;
const INSTALLATION_ID: u64 = 8442;
const GITHUB_OWNER: &str = "acme";
const GITHUB_REPO: &str = "demo";
const TANDEM_REPO: &str = "monorepo";
const GITHUB_API_VERSION: &str = "2022-11-28";

struct ForgeProcess {
    child: Child,
    addr: String,
    log_path: PathBuf,
}

impl ForgeProcess {
    fn start(
        repo: &Path,
        addr: &str,
        bucket: &Path,
        home: &Path,
        env: &[(&str, &str)],
        log_path: PathBuf,
    ) -> Self {
        std::fs::create_dir_all(repo).unwrap();
        let bucket_text = bucket.to_string_lossy().into_owned();
        let args = [
            "--auth",
            "none",
            "--bucket",
            bucket_text.as_str(),
            "--mirror-interval-secs",
            "2",
        ];
        let mut child =
            common::spawn_forge_server_with_log(repo, addr, &args, env, home, Some(&log_path));
        common::wait_for_forge_server(addr, &mut child);
        Self {
            child,
            addr: addr.to_string(),
            log_path,
        }
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn addr(&self) -> &str {
        &self.addr
    }

    fn logs(&self) -> String {
        std::fs::read_to_string(&self.log_path).unwrap_or_default()
    }
}

impl Drop for ForgeProcess {
    fn drop(&mut self) {
        self.stop();
    }
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };
        let triple = ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32);
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn base64url_decode(input: &str) -> Vec<u8> {
    let mut padded = input.replace('-', "+").replace('_', "/");
    while !padded.len().is_multiple_of(4) {
        padded.push('=');
    }
    let bytes = padded.as_bytes();
    let val = |ch: u8| -> u8 {
        match ch {
            b'A'..=b'Z' => ch - b'A',
            b'a'..=b'z' => ch - b'a' + 26,
            b'0'..=b'9' => ch - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => panic!("invalid base64url byte {ch}"),
        }
    };
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks_exact(4) {
        let n0 = val(chunk[0]);
        let n1 = val(chunk[1]);
        out.push((n0 << 2) | (n1 >> 4));
        if chunk[2] != b'=' {
            let n2 = val(chunk[2]);
            out.push((n1 << 4) | (n2 >> 2));
            if chunk[3] != b'=' {
                let n3 = val(chunk[3]);
                out.push((n2 << 6) | n3);
            }
        }
    }
    out
}

fn generate_ephemeral_rsa_key_pem() -> String {
    let output = Command::new("openssl")
        .args([
            "genpkey",
            "-algorithm",
            "RSA",
            "-pkeyopt",
            "rsa_keygen_bits:2048",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("spawn openssl genpkey");
    assert!(
        output.status.success(),
        "openssl genpkey failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let pem = String::from_utf8(output.stdout).expect("PEM is UTF-8");
    assert!(pem.contains("-----BEGIN PRIVATE KEY-----"));
    pem
}

fn pem_body_fingerprint(pem: &str) -> String {
    pem.lines()
        .find(|line| !line.starts_with("-----") && line.len() >= 32)
        .expect("RSA PEM body line")
        .chars()
        .take(32)
        .collect()
}

fn verify_mock_github_headers(headers: &HeaderMap, expected_app_id: u64) {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .expect("Authorization header");
    let jwt = auth.strip_prefix("Bearer ").expect("Bearer JWT");
    let parts: Vec<&str> = jwt.split('.').collect();
    assert_eq!(parts.len(), 3, "JWT must have 3 dot-separated segments");
    let header_json: serde_json::Value =
        serde_json::from_slice(&base64url_decode(parts[0])).expect("decode JWT header");
    assert_eq!(header_json["alg"], "RS256");
    let payload_json: serde_json::Value =
        serde_json::from_slice(&base64url_decode(parts[1])).expect("decode JWT payload");
    assert_eq!(payload_json["iss"], expected_app_id.to_string());
    assert_eq!(
        headers
            .get(header::ACCEPT)
            .and_then(|value| value.to_str().ok()),
        Some("application/vnd.github+json")
    );
    assert_eq!(
        headers
            .get("x-github-api-version")
            .and_then(|value| value.to_str().ok()),
        Some(GITHUB_API_VERSION)
    );
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .expect("User-Agent header");
    assert!(ua.starts_with("tandem-forge/"), "unexpected User-Agent: {ua}");
}

#[derive(Clone)]
struct MockGitHubState {
    bare_repo: PathBuf,
    app_id: u64,
    installation_hits: Arc<AtomicUsize>,
    token_hits: Arc<AtomicUsize>,
    push_hits: Arc<AtomicUsize>,
    fail_push: Arc<AtomicBool>,
    tokens: Arc<Mutex<Vec<String>>>,
}

fn check_git_basic_auth(headers: &HeaderMap, state: &MockGitHubState) -> Result<(), Response> {
    let expected_token = state
        .tokens
        .lock()
        .unwrap()
        .last()
        .cloned()
        .expect("installation token minted before git push");
    let expected_b64 = base64_encode(format!("x-access-token:{expected_token}").as_bytes());
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if auth != format!("basic {expected_b64}") {
        return Err((
            StatusCode::UNAUTHORIZED,
            format!("unexpected auth header: {auth}"),
        )
            .into_response());
    }
    if state.fail_push.load(Ordering::Acquire) {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "simulated remote failure echoing auth={auth} token={expected_token} header={expected_b64}"
            ),
        )
            .into_response());
    }
    Ok(())
}

async fn mock_get_installation(
    State(state): State<MockGitHubState>,
    AxumPath((owner, repo)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    verify_mock_github_headers(&headers, state.app_id);
    assert_eq!(owner, GITHUB_OWNER);
    assert_eq!(repo, GITHUB_REPO);
    state.installation_hits.fetch_add(1, Ordering::AcqRel);
    Json(serde_json::json!({ "id": INSTALLATION_ID })).into_response()
}

async fn mock_create_token(
    State(state): State<MockGitHubState>,
    AxumPath(installation_id): AxumPath<u64>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> Response {
    verify_mock_github_headers(&headers, state.app_id);
    assert_eq!(installation_id, INSTALLATION_ID);
    assert_eq!(
        body,
        serde_json::json!({
            "repositories": [GITHUB_REPO],
            "permissions": { "contents": "write" }
        })
    );
    let n = state.token_hits.fetch_add(1, Ordering::AcqRel) + 1;
    let token = format!("ghs_e2e_secret_token_{n}_xyz987");
    state.tokens.lock().unwrap().push(token.clone());
    (
        StatusCode::CREATED,
        Json(serde_json::json!({
            "token": token,
        })),
    )
        .into_response()
}

async fn mock_git_info_refs(
    State(state): State<MockGitHubState>,
    AxumPath((owner, repo_git)): AxumPath<(String, String)>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
) -> Response {
    assert_eq!(owner, GITHUB_OWNER);
    assert_eq!(repo_git, format!("{GITHUB_REPO}.git"));
    assert_eq!(raw_query.as_deref(), Some("service=git-receive-pack"));
    if let Err(response) = check_git_basic_auth(&headers, &state) {
        return response;
    }
    let output = Command::new("git")
        .arg("receive-pack")
        .arg("--stateless-rpc")
        .arg("--advertise-refs")
        .arg(&state.bare_repo)
        .output()
        .expect("git receive-pack --advertise-refs");
    assert!(
        output.status.success(),
        "advertise-refs failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let announce = b"# service=git-receive-pack\n";
    let mut payload = format!("{:04x}", announce.len() + 4).into_bytes();
    payload.extend_from_slice(announce);
    payload.extend_from_slice(b"0000");
    payload.extend_from_slice(&output.stdout);
    (
        [(
            header::CONTENT_TYPE,
            "application/x-git-receive-pack-advertisement",
        )],
        payload,
    )
        .into_response()
}

async fn mock_git_receive_pack(
    State(state): State<MockGitHubState>,
    AxumPath((owner, repo_git)): AxumPath<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    assert_eq!(owner, GITHUB_OWNER);
    assert_eq!(repo_git, format!("{GITHUB_REPO}.git"));
    if let Err(response) = check_git_basic_auth(&headers, &state) {
        return response;
    }
    state.push_hits.fetch_add(1, Ordering::AcqRel);
    let mut child = Command::new("git")
        .arg("receive-pack")
        .arg("--stateless-rpc")
        .arg(&state.bare_repo)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn git receive-pack");
    {
        use std::io::Write as _;
        child
            .stdin
            .take()
            .expect("receive-pack stdin")
            .write_all(&body)
            .expect("write pack body");
    }
    let output = child.wait_with_output().expect("wait git receive-pack");
    assert!(
        output.status.success(),
        "receive-pack failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    (
        [(header::CONTENT_TYPE, "application/x-git-receive-pack-result")],
        output.stdout,
    )
        .into_response()
}

struct MockGitHubServer {
    base_url: String,
    state: MockGitHubState,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MockGitHubServer {
    fn start(bare_repo: PathBuf) -> Self {
        let state = MockGitHubState {
            bare_repo,
            app_id: APP_ID,
            installation_hits: Arc::new(AtomicUsize::new(0)),
            token_hits: Arc::new(AtomicUsize::new(0)),
            push_hits: Arc::new(AtomicUsize::new(0)),
            fail_push: Arc::new(AtomicBool::new(false)),
            tokens: Arc::new(Mutex::new(Vec::new())),
        };
        let router_state = state.clone();
        let (addr_tx, addr_rx) = std::sync::mpsc::channel();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let handle = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build mock GitHub tokio runtime");
            rt.block_on(async move {
                let router = Router::new()
                    .route(
                        "/repos/{owner}/{repo}/installation",
                        get(mock_get_installation),
                    )
                    .route(
                        "/app/installations/{installation_id}/access_tokens",
                        post(mock_create_token),
                    )
                    .route("/{owner}/{repo_git}/info/refs", get(mock_git_info_refs))
                    .route(
                        "/{owner}/{repo_git}/git-receive-pack",
                        post(mock_git_receive_pack),
                    )
                    .with_state(router_state);
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind mock GitHub listener");
                let addr = listener.local_addr().expect("mock GitHub local_addr");
                addr_tx.send(addr).expect("send mock GitHub addr");
                axum::serve(listener, router)
                    .with_graceful_shutdown(async move {
                        let _ = shutdown_rx.await;
                    })
                    .await
                    .expect("serve mock GitHub");
            });
        });
        let addr = addr_rx.recv().expect("receive mock GitHub addr");
        Self {
            base_url: format!("http://{addr}"),
            state,
            shutdown: Some(shutdown_tx),
            handle: Some(handle),
        }
    }
}

impl Drop for MockGitHubServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn git_bytes(git_dir: &Path, args: &[&str]) -> Vec<u8> {
    let output = Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git_show_optional(git_dir: &Path, spec: &str) -> Option<Vec<u8>> {
    let output = Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(["show", spec])
        .output()
        .expect("run git show");
    output.status.success().then_some(output.stdout)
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

fn snapshot_and_land(
    tmp: &Path,
    home: &Path,
    repo_url: &str,
    repo_base_url: &str,
    workspace: &str,
    base_rev: Option<&str>,
    path: &str,
    bytes: &[u8],
    description: &str,
) {
    let admin = TandemClient::connect_with_cache(repo_base_url, &[], None, None)
        .expect("connect to forge repo");
    admin
        .forge_snapshot(
            workspace,
            &SnapshotRequest {
                expected_version: Some(0),
                base_rev: base_rev.map(str::to_string),
                description: Some(description.to_string()),
                sparse_paths: None,
                changes: vec![upsert_change(&admin, path, bytes)],
            },
        )
        .unwrap_or_else(|error| panic!("snapshot {workspace}: {error:#}"));
    drop(admin);

    let landed = common::run_tandem_in(
        tmp,
        &[
            "land",
            &format!("workspace:{workspace}"),
            "--into",
            "main",
            "--server",
            repo_url,
        ],
        home,
    );
    common::assert_ok(&landed, "td land onto main");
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

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).expect("read directory") {
        let entry = entry.expect("dir entry");
        let path = entry.path();
        if entry.file_type().expect("entry type").is_dir() {
            found.extend(files_under(&path));
        } else {
            found.push(path);
        }
    }
    found
}

fn assert_no_secrets(label: &str, text: &str, secrets: &[String]) {
    assert!(
        !text.contains("PRIVATE KEY"),
        "{label} leaked PEM header marker"
    );
    for secret in secrets {
        assert!(!text.contains(secret), "{label} leaked secret material");
    }
}

#[test]
fn github_mirror_cli_cold_recovery_background_sync_auth_and_redaction() {
    let tmp = TempDir::new().unwrap();
    let home = common::isolated_home(tmp.path());
    let bucket = tmp.path().join("bucket");
    std::fs::create_dir_all(&bucket).unwrap();
    let repo1 = tmp.path().join("repo-1");
    let repo2 = tmp.path().join("repo-2");
    let bare_repo = tmp.path().join("remote.git");

    let init = Command::new("git")
        .args(["init", "--bare", "-q"])
        .arg(&bare_repo)
        .output()
        .expect("init bare git repo");
    assert!(
        init.status.success(),
        "git init --bare failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    let pem = generate_ephemeral_rsa_key_pem();
    let pem_fingerprint = pem_body_fingerprint(&pem);
    let key_path = tmp.path().join("github-app.pem");
    std::fs::write(&key_path, &pem).expect("write ephemeral PEM file");
    let key_path_str = key_path.to_string_lossy().into_owned();

    let mock = MockGitHubServer::start(bare_repo.clone());
    let app_id_str = APP_ID.to_string();
    let server_env = [
        ("TANDEM_GITHUB_APP_ID", app_id_str.as_str()),
        ("TANDEM_GITHUB_APP_PRIVATE_KEY_PATH", key_path_str.as_str()),
        ("TANDEM_GITHUB_API_BASE", mock.base_url.as_str()),
        ("TANDEM_GITHUB_WEB_BASE", mock.base_url.as_str()),
    ];

    // 1. Start forge, create repo, land first file, configure mirror, sync.
    let first_addr = common::free_addr();
    let mut forge = ForgeProcess::start(
        &repo1,
        &first_addr,
        &bucket,
        &home,
        &server_env,
        tmp.path().join("server-1.log"),
    );
    let addr = forge.addr().to_string();
    let repo_url = format!("http://{addr}/{TANDEM_REPO}");
    let repo_base_url = format!("http://{addr}/repos/{TANDEM_REPO}");
    let mirror_target = format!("{GITHUB_OWNER}/{GITHUB_REPO}");

    let created = common::run_tandem_in(
        tmp.path(),
        &["repo", "create", "--server", &addr, TANDEM_REPO],
        &home,
    );
    common::assert_ok(&created, "td repo create");

    let first_bytes = b"mirror first file \x00\xfe\n".to_vec();
    snapshot_and_land(
        tmp.path(),
        &home,
        &repo_url,
        &repo_base_url,
        "agent-1",
        None,
        "first.txt",
        &first_bytes,
        "first mirrored commit",
    );

    let set_resp: GitHubMirrorResponse = serde_json::from_value(parse_json(
        &common::run_tandem_in(
            tmp.path(),
            &[
                "repo",
                "mirror",
                "set",
                "--server",
                &repo_url,
                &mirror_target,
                "--bookmark",
                "main",
                "--json",
            ],
            &home,
        ),
        "td repo mirror set",
    ))
    .expect("decode set GitHubMirrorResponse");
    assert!(set_resp.app_configured);
    let cfg = set_resp.config.expect("mirror config after set");
    assert_eq!(cfg.owner, GITHUB_OWNER);
    assert_eq!(cfg.repo, GITHUB_REPO);
    assert_eq!(cfg.bookmarks, vec!["main".to_string()]);
    assert!(cfg.enabled);

    let sync_resp: MirrorSyncResponse = serde_json::from_value(parse_json(
        &common::run_tandem_in(
            tmp.path(),
            &["repo", "mirror", "sync", "--server", &repo_url, "--json"],
            &home,
        ),
        "td repo mirror sync",
    ))
    .expect("decode MirrorSyncResponse");
    assert!(!sync_resp.skipped);
    assert_eq!(sync_resp.status.state, MirrorSyncState::Synced);
    assert!(sync_resp.pushed_refs.contains_key("main"));
    assert_eq!(
        git_bytes(&bare_repo, &["show", "refs/heads/main:first.txt"]),
        first_bytes
    );

    let status_value = parse_json(
        &common::run_tandem_in(
            tmp.path(),
            &["repo", "mirror", "status", "--server", &repo_url, "--json"],
            &home,
        ),
        "td repo mirror status",
    );
    assert_eq!(status_value["appConfigured"], true);
    assert_eq!(status_value["status"]["state"], "synced");
    let status_resp: GitHubMirrorResponse =
        serde_json::from_value(status_value).expect("decode status GitHubMirrorResponse");
    assert!(status_resp.app_configured);
    assert_eq!(
        status_resp.status.as_ref().map(|s| s.state),
        Some(MirrorSyncState::Synced)
    );

    // 2. Compact with GC, cold-restart against empty cache dir, verify mirror
    //    config survived, land second commit chained from main, and wait for
    //    the event-driven background mirror to push it automatically.
    let compact = common::run_tandem_in(
        tmp.path(),
        &[
            "repo",
            "compact",
            "--server",
            &format!("http://{addr}"),
            TANDEM_REPO,
            "--gc",
        ],
        &home,
    );
    common::assert_ok(&compact, "td repo compact --gc");

    let server1_logs = forge.logs();
    forge.stop();
    drop(forge);
    std::fs::remove_dir_all(&repo1).expect("remove repo1 cache dir");
    assert!(!repo1.exists());

    let second_addr = common::free_addr();
    let forge = ForgeProcess::start(
        &repo2,
        &second_addr,
        &bucket,
        &home,
        &server_env,
        tmp.path().join("server-2.log"),
    );
    let addr = forge.addr().to_string();
    let repo_url = format!("http://{addr}/{TANDEM_REPO}");
    let repo_base_url = format!("http://{addr}/repos/{TANDEM_REPO}");

    let recovered_status: GitHubMirrorResponse = serde_json::from_value(parse_json(
        &common::run_tandem_in(
            tmp.path(),
            &["repo", "mirror", "status", "--server", &repo_url, "--json"],
            &home,
        ),
        "td repo mirror status after cold boot",
    ))
    .expect("decode recovered GitHubMirrorResponse");
    assert!(recovered_status.app_configured);
    let recovered_cfg = recovered_status
        .config
        .expect("mirror config survived cold boot");
    assert_eq!(recovered_cfg.owner, GITHUB_OWNER);
    assert_eq!(recovered_cfg.repo, GITHUB_REPO);
    assert_eq!(recovered_cfg.bookmarks, vec!["main".to_string()]);
    assert!(recovered_cfg.enabled);

    let pushes_before_bg = mock.state.push_hits.load(Ordering::Acquire);
    let second_bytes = b"mirror second file auto-pushed\n".to_vec();
    snapshot_and_land(
        tmp.path(),
        &home,
        &repo_url,
        &repo_base_url,
        "agent-2",
        Some("main"),
        "second.txt",
        &second_bytes,
        "second mirrored commit",
    );

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(actual) = git_show_optional(&bare_repo, "refs/heads/main:second.txt") {
            assert_eq!(actual, second_bytes);
            break;
        }
        if Instant::now() > deadline {
            panic!(
                "background mirror did not push second.txt before deadline (pushes before={pushes_before_bg}, now={})\nserver2 logs:\n{}",
                mock.state.push_hits.load(Ordering::Acquire),
                forge.logs()
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(
        git_bytes(&bare_repo, &["show", "refs/heads/main:first.txt"]),
        first_bytes
    );
    assert_eq!(
        git_bytes(&bare_repo, &["show", "refs/heads/main:second.txt"]),
        second_bytes
    );
    assert!(mock.state.push_hits.load(Ordering::Acquire) > pushes_before_bg);

    // 3. Enforce admin-only mutations while allowing status reads for non-admins.
    for identity in ["readonly", "workspace:agent-a"] {
        let env = [("TANDEM_AS", identity)];
        let status_ok = common::run_tandem_in_with_env(
            tmp.path(),
            &["repo", "mirror", "status", "--server", &repo_url, "--json"],
            &env,
            &home,
        );
        common::assert_ok(
            &status_ok,
            &format!("mirror status allowed for {identity}"),
        );

        for (label, args) in [
            (
                "mirror set",
                vec![
                    "repo",
                    "mirror",
                    "set",
                    "--server",
                    &repo_url,
                    &mirror_target,
                ],
            ),
            (
                "mirror sync",
                vec!["repo", "mirror", "sync", "--server", &repo_url],
            ),
            (
                "mirror remove",
                vec!["repo", "mirror", "remove", "--server", &repo_url],
            ),
        ] {
            let denied = common::run_tandem_in_with_env(tmp.path(), &args, &env, &home);
            assert!(
                !denied.status.success(),
                "{label} unexpectedly succeeded for {identity}"
            );
            let stderr = common::stderr_str(&denied);
            assert!(
                stderr.contains("403"),
                "{label} for {identity} should fail with HTTP 403, got:\n{stderr}"
            );
        }
    }

    // 4. Force push failure echoing auth header/token; assert secrets never leak.
    mock.state.fail_push.store(true, Ordering::Release);
    let third_bytes = b"mirror third file fails push\n".to_vec();
    snapshot_and_land(
        tmp.path(),
        &home,
        &repo_url,
        &repo_base_url,
        "agent-3",
        Some("main"),
        "third.txt",
        &third_bytes,
        "third commit to trigger failed push",
    );

    let failed_sync = common::run_tandem_in(
        tmp.path(),
        &[
            "repo",
            "mirror",
            "sync",
            "--server",
            &repo_url,
            "--force",
            "--json",
        ],
        &home,
    );
    assert!(
        !failed_sync.status.success(),
        "mirror sync should fail when remote returns HTTP 500"
    );

    let error_status_output = common::run_tandem_in(
        tmp.path(),
        &["repo", "mirror", "status", "--server", &repo_url, "--json"],
        &home,
    );
    let error_status: GitHubMirrorResponse = serde_json::from_value(parse_json(
        &error_status_output,
        "td repo mirror status after failure",
    ))
    .expect("decode error GitHubMirrorResponse");
    let sync_status = error_status.status.expect("error status persisted");
    assert_eq!(sync_status.state, MirrorSyncState::Error);
    let last_error = sync_status.last_error.expect("last_error populated");
    assert!(
        last_error.contains("[REDACTED]"),
        "expected redacted marker in lastError, got: {last_error}"
    );

    let minted_tokens = mock.state.tokens.lock().unwrap().clone();
    assert!(
        !minted_tokens.is_empty(),
        "expected at least one minted installation token"
    );
    let mut secrets = vec![pem_fingerprint];
    for token in &minted_tokens {
        let b64 = base64_encode(format!("x-access-token:{token}").as_bytes());
        secrets.push(token.clone());
        secrets.push(b64);
    }

    assert_no_secrets(
        "failed sync stdout",
        &common::stdout_str(&failed_sync),
        &secrets,
    );
    assert_no_secrets(
        "failed sync stderr",
        &common::stderr_str(&failed_sync),
        &secrets,
    );
    assert_no_secrets(
        "mirror status API response",
        &common::stdout_str(&error_status_output),
        &secrets,
    );
    assert_no_secrets("mirror status lastError", &last_error, &secrets);
    assert_no_secrets("server-1 logs", &server1_logs, &secrets);
    assert_no_secrets("server-2 logs", &forge.logs(), &secrets);

    let github_json = bucket
        .join("repos")
        .join(TANDEM_REPO)
        .join("mirror")
        .join("github.json");
    let status_json = bucket
        .join("repos")
        .join(TANDEM_REPO)
        .join("mirror")
        .join("status.json");
    assert!(github_json.is_file(), "missing {}", github_json.display());
    assert!(status_json.is_file(), "missing {}", status_json.display());
    for file in files_under(&bucket) {
        let bytes = std::fs::read(&file)
            .unwrap_or_else(|error| panic!("read bucket file {}: {error}", file.display()));
        let text = String::from_utf8_lossy(&bytes);
        assert_no_secrets(&format!("bucket file {}", file.display()), &text, &secrets);
    }
}
