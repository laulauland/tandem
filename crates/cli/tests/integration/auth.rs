//! Tailscale capability authentication and workspace scope, from the outside.
//!
//! A real Unix-socket mock `tailscaled` answers `WhoIs` lookups for
//! peers with different tags and grants, including a peer with an empty
//! capability. A loopback proxy adds `X-Forwarded-For`
//! per persona so CLI commands and raw HTTP share the same identities without
//! a real Tailscale daemon.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::View;
use jj_lib::ref_name::WorkspaceNameBuf;
use prost::Message as _;

use crate::common;

const CAP_KEY: &str = "tandem.test/cap/forge";
const ADMIN_IP: &str = "100.64.0.2";
const AGENT_IP: &str = "100.64.0.3";
const CI_IP: &str = "100.64.0.4";
const UNKNOWN_IP: &str = "100.64.0.5";
const SCOPED_HUMAN_IP: &str = "100.64.0.6";
const EMPTY_CAP_IP: &str = "100.64.0.7";

// ─── Mock tailscaled ──────────────────────────────────────────────────────────

struct MockTailscale {
    _dir: tempfile::TempDir,
    socket: PathBuf,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockTailscale {
    fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("tailscaled.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let handle = thread::spawn(move || {
            while !stop_thread.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        thread::spawn(move || serve_whois(stream));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            _dir: dir,
            socket,
            stop,
            handle: Some(handle),
        }
    }

    fn socket_string(&self) -> String {
        self.socket.to_string_lossy().into_owned()
    }
}

impl Drop for MockTailscale {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn whois_body(peer_ip: &str) -> String {
    match peer_ip {
        ADMIN_IP => format!(
            r#"{{
                "Node": {{"ComputedName": "admin-laptop", "Name": "admin-laptop.tailnet.ts.net.", "Tags": []}},
                "UserProfile": {{"LoginName": "admin@example.com"}},
                "CapMap": {{"{CAP_KEY}": [{{"role": "admin", "repos": ["*"]}}]}}
            }}"#
        ),
        AGENT_IP => format!(
            r#"{{
                "Node": {{"ComputedName": "agent-7", "Name": "agent-7.tailnet.ts.net.", "Tags": ["tag:agent"]}},
                "CapMap": {{"{CAP_KEY}": [{{"role": "workspace", "repos": ["*"], "workspace": "$node"}}]}}
            }}"#
        ),
        CI_IP => r#"{
                "Node": {"ComputedName": "ci-runner", "Name": "ci-runner.tailnet.ts.net.", "Tags": ["tag:ci"]}
            }"#
        .to_string(),
        SCOPED_HUMAN_IP => format!(
            r#"{{
                "Node": {{"ComputedName": "laptop", "Name": "laptop.tailnet.ts.net.", "Tags": []}},
                "UserProfile": {{"LoginName": "scoped@example.com"}},
                "CapMap": {{"{CAP_KEY}": [{{"role": "workspace", "repos": ["allowed"], "workspace": "laptop"}}]}}
            }}"#
        ),
        EMPTY_CAP_IP => format!(
            r#"{{
                "UserProfile": {{"LoginName": "someone@example.com"}},
                "CapMap": {{"{CAP_KEY}": []}}
            }}"#
        ),
        _ => r#"{
                "Node": {"ComputedName": "database-node", "Name": "database-node.tailnet.ts.net.", "Tags": ["tag:database"]},
                "UserProfile": {"LoginName": "someone@example.com"}
            }"#
        .to_string(),
    }
}

fn decode_percent_basic(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(value) = u8::from_str_radix(hex, 16) {
                    out.push(value);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn serve_whois(mut stream: UnixStream) {
    let mut request = Vec::new();
    let mut buffer = [0u8; 1024];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => return,
            Ok(read) => {
                request.extend_from_slice(&buffer[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            Err(_) => return,
        }
    }
    let text = String::from_utf8_lossy(&request);
    let peer_ip = text
        .split_whitespace()
        .find_map(|part| part.strip_prefix("/localapi/v0/whois?addr="))
        .map(decode_percent_basic)
        .map(|addr| {
            if let Ok(sock) = addr.parse::<std::net::SocketAddr>() {
                sock.ip().to_string()
            } else if let Ok(ip) = addr.parse::<std::net::IpAddr>() {
                ip.to_string()
            } else {
                addr.rsplit_once(':')
                    .map(|(host, _)| host.trim_matches(['[', ']']).to_string())
                    .unwrap_or(addr)
            }
        })
        .unwrap_or_default();
    let body = whois_body(&peer_ip);
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Both);
}

// ─── Loopback persona proxy ───────────────────────────────────────────────────

struct PersonaProxy {
    addr: String,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl PersonaProxy {
    fn start(server_addr: &str, forwarded_for: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let server = server_addr.to_string();
        let forwarded_for = forwarded_for.to_string();
        let handle = thread::spawn(move || {
            while !stop_thread.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let server = server.clone();
                        let forwarded_for = forwarded_for.clone();
                        thread::spawn(move || {
                            handle_proxy_connection(stream, &server, &forwarded_for)
                        });
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for PersonaProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn handle_proxy_connection(mut client: TcpStream, server: &str, forwarded_for: &str) {
    let _ = client.set_read_timeout(Some(Duration::from_secs(30)));
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match client.read(&mut byte) {
            Ok(0) => return,
            Ok(_) => {
                head.push(byte[0]);
                if head.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            Err(_) => return,
        }
    }
    let head_text = String::from_utf8_lossy(&head).to_string();
    let content_length = head_text
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    let mut body = vec![0u8; content_length];
    if content_length > 0 && client.read_exact(&mut body).is_err() {
        return;
    }

    let mut lines = head_text.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut forwarded = format!("{request_line}\r\n");
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, _)) = line.split_once(':') else {
            continue;
        };
        let lower = name.trim().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "x-forwarded-for" | "connection" | "tailscale-user-login" | "tailscale-node-name"
        ) {
            continue;
        }
        forwarded.push_str(line);
        forwarded.push_str("\r\n");
    }
    forwarded.push_str(&format!(
        "X-Forwarded-For: {forwarded_for}\r\nConnection: close\r\n\r\n"
    ));

    let Ok(mut upstream) = TcpStream::connect(server) else {
        return;
    };
    let _ = upstream.set_read_timeout(Some(Duration::from_secs(30)));
    if upstream.write_all(forwarded.as_bytes()).is_err() {
        return;
    }
    if !body.is_empty() && upstream.write_all(&body).is_err() {
        return;
    }
    let mut response = Vec::new();
    let _ = upstream.read_to_end(&mut response);
    let _ = client.write_all(&response);
    let _ = client.flush();
    let _ = client.shutdown(Shutdown::Both);
}

// ─── Fixture ──────────────────────────────────────────────────────────────────

struct ServerGuard {
    child: Child,
    addr: String,
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct TailscaleFixture {
    server: ServerGuard,
    admin: PersonaProxy,
    agent: PersonaProxy,
    ci: PersonaProxy,
    unknown: PersonaProxy,
    _mock: MockTailscale,
    home: PathBuf,
    tmp: tempfile::TempDir,
}

impl TailscaleFixture {
    fn start() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let home = common::isolated_home(tmp.path());
        let bucket = tmp.path().join("bucket");
        let cache = tmp.path().join("forge-cache");
        std::fs::create_dir_all(&bucket).unwrap();
        std::fs::create_dir_all(&cache).unwrap();
        let mock = MockTailscale::start();
        let addr = common::free_addr();
        let bucket_text = bucket.to_string_lossy().into_owned();
        let socket = mock.socket_string();
        let mut child = common::spawn_forge_server(
            &cache,
            &addr,
            &[
                "--auth",
                "tailscale",
                "--tailscale-socket",
                &socket,
                "--cap-key",
                CAP_KEY,
                "--bucket",
                &bucket_text,
            ],
            &[],
            &home,
        );
        common::wait_for_forge_server(&addr, &mut child);
        let server = ServerGuard { child, addr };
        let admin = PersonaProxy::start(&server.addr, ADMIN_IP);
        let agent = PersonaProxy::start(&server.addr, AGENT_IP);
        let ci = PersonaProxy::start(&server.addr, CI_IP);
        let unknown = PersonaProxy::start(&server.addr, UNKNOWN_IP);
        Self {
            server,
            admin,
            agent,
            ci,
            unknown,
            _mock: mock,
            home,
            tmp,
        }
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        common::run_tandem_in(self.tmp.path(), args, &self.home)
    }

    fn run_with_env(&self, args: &[&str], env: &[(&str, &str)]) -> std::process::Output {
        common::run_tandem_in_with_env(self.tmp.path(), args, env, &self.home)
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

// ─── Raw HTTP helpers with persona selection ──────────────────────────────────

fn raw_get(addr: &str, path: &str, forwarded_for: &str) -> reqwest::blocking::Response {
    raw_get_with_headers(addr, path, &[("X-Forwarded-For", forwarded_for)])
}

fn raw_get_with_headers(
    addr: &str,
    path: &str,
    headers: &[(&str, &str)],
) -> reqwest::blocking::Response {
    let mut request = common::http_client()
        .get(common::api_url(addr, path))
        .timeout(Duration::from_secs(10));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    request
        .send()
        .unwrap_or_else(|err| panic!("GET {path}: {err}"))
}

fn post_json_with_headers(
    addr: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: serde_json::Value,
) -> (u16, serde_json::Value) {
    let mut request = common::http_client()
        .post(common::api_url(addr, path))
        .timeout(Duration::from_secs(10));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = request
        .json(&body)
        .send()
        .unwrap_or_else(|err| panic!("POST {path}: {err}"));
    let status = response.status().as_u16();
    let text = response.text().expect("read the body");
    let json = serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text));
    (status, json)
}

fn post_bytes(
    addr: &str,
    forwarded_for: &str,
    path: &str,
    body: Vec<u8>,
    id_header: &str,
) -> (u16, Option<String>) {
    let response = common::http_client()
        .post(common::api_url(addr, path))
        .header("X-Forwarded-For", forwarded_for)
        .body(body)
        .send()
        .unwrap_or_else(|err| panic!("POST {path}: {err}"));
    let status = response.status().as_u16();
    let id = response
        .headers()
        .get(id_header)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    (status, id)
}

fn head_view(addr: &str, repo: &str, forwarded_for: &str) -> (u64, String, View) {
    let heads_response = raw_get(addr, &format!("/repos/{repo}/api/heads"), forwarded_for);
    assert_eq!(heads_response.status().as_u16(), 200, "GET heads");
    let heads: serde_json::Value = heads_response.json().expect("decode heads");
    let version = heads["version"].as_u64().expect("version");
    let head_id = heads["heads"][0].as_str().expect("a head").to_string();

    let op_response = raw_get(
        addr,
        &format!("/repos/{repo}/api/ops/{head_id}"),
        forwarded_for,
    );
    assert_eq!(op_response.status().as_u16(), 200, "GET operation");
    let op_bytes = op_response.bytes().expect("read operation");
    let op = jj_tandem_jj::protos::simple_op_store::Operation::decode(&*op_bytes)
        .expect("decode operation");
    let view_hex = jj_tandem_protocol::hex::to_hex(&op.view_id);

    let view_response = raw_get(
        addr,
        &format!("/repos/{repo}/api/views/{view_hex}"),
        forwarded_for,
    );
    assert_eq!(view_response.status().as_u16(), 200, "GET view");
    let view_bytes = view_response.bytes().expect("read view");
    let view = jj_tandem_jj::proto_convert::view_from_proto(
        jj_tandem_jj::protos::simple_op_store::View::decode(&*view_bytes)
            .expect("decode view proto"),
    )
    .expect("convert view");
    (version, head_id, view)
}

fn fabricate(
    addr: &str,
    repo: &str,
    forwarded_for: &str,
    view: &View,
    parents: Vec<String>,
    description: &str,
) -> String {
    let view_proto = jj_tandem_jj::proto_convert::view_to_proto(view);
    let (status, view_id) = post_bytes(
        addr,
        forwarded_for,
        &format!("/repos/{repo}/api/views"),
        view_proto.encode_to_vec(),
        jj_tandem_protocol::wire::HEADER_VIEW_ID,
    );
    assert_eq!(status, 200, "write view for fabricated operation");
    let view_id = view_id.expect("view id header");

    let mut metadata = jj_tandem_jj::protos::simple_op_store::OperationMetadata {
        description: description.to_string(),
        ..Default::default()
    };
    metadata
        .attributes
        .insert("test".to_string(), "forged".to_string());

    let op_proto = jj_tandem_jj::protos::simple_op_store::Operation {
        view_id: jj_tandem_protocol::hex::from_hex(&view_id).expect("view id is hex"),
        parents: parents
            .iter()
            .map(|hex| jj_tandem_protocol::hex::from_hex(hex).expect("parent id is hex"))
            .collect(),
        metadata: Some(metadata),
        commit_predecessors: vec![],
        stores_commit_predecessors: false,
    };
    let (status, op_id) = post_bytes(
        addr,
        forwarded_for,
        &format!("/repos/{repo}/api/ops"),
        op_proto.encode_to_vec(),
        jj_tandem_protocol::wire::HEADER_OPERATION_ID,
    );
    assert_eq!(status, 200, "write operation for fabricated publish");
    op_id.expect("operation id header")
}

fn publish(
    addr: &str,
    repo: &str,
    forwarded_for: &str,
    version: u64,
    old_id: &str,
    new_id: &str,
    workspace: &str,
) -> (u16, String) {
    let response = common::http_client()
        .post(common::api_url(addr, &format!("/repos/{repo}/api/heads")))
        .header("X-Forwarded-For", forwarded_for)
        .header(reqwest::header::IF_MATCH, format!("\"{version}\""))
        .json(&serde_json::json!({
            "oldIds": [old_id],
            "newId": new_id,
            "workspaceId": workspace,
        }))
        .send()
        .expect("POST heads");
    let status = response.status().as_u16();
    (status, response.text().unwrap_or_default())
}

fn create_project_repo(fx: &TailscaleFixture) {
    let output = fx.run(&["repo", "create", "--server", &fx.admin.addr, "project"]);
    common::assert_ok(&output, "td repo create project as admin");
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[test]
fn tailscale_forge_enforces_human_agent_ci_unknown_and_ignores_x_tandem_as() {
    let fx = TailscaleFixture::start();
    let server_addr = fx.server.addr.clone();

    // ── 1. Human peer: admin identity, create repo, clone, publish, main ──
    let who = parse_json(
        &fx.run(&["whoami", "--server", &fx.admin.addr, "--json"]),
        "human whoami",
    );
    assert_eq!(who["identity"], "admin@example.com");
    assert_eq!(who["nodeName"], "admin-laptop");
    assert_eq!(who["authMode"], "tailscale");
    assert_eq!(who["role"], "admin");
    assert_eq!(who["workspace"], serde_json::Value::Null);
    assert_eq!(who["repos"], serde_json::json!(["*"]));

    let human_who = fx.run(&["whoami", "--server", &fx.admin.addr]);
    common::assert_ok(&human_who, "human render whoami");
    assert!(
        common::stdout_str(&human_who).contains("admin@example.com"),
        "human whoami output: {}",
        common::stdout_str(&human_who)
    );

    create_project_repo(&fx);
    let human_dir = fx.tmp.path().join("mainline");
    let human_repo_url = format!("http://{}/repos/project", fx.admin.addr);
    let human_clone = fx.run(&[
        "clone",
        &human_repo_url,
        human_dir.to_str().unwrap(),
        "--workspace",
        "mainline",
    ]);
    common::assert_ok(&human_clone, "human clone");

    let human_bytes = b"human admin publish\n".to_vec();
    std::fs::write(human_dir.join("human.txt"), &human_bytes).unwrap();
    common::assert_ok(
        &fx.run_in(&human_dir, &["new", "-m", "human publish"]),
        "human publish",
    );
    let human_show = fx.run_in(
        &human_dir,
        &[
            "file",
            "show",
            "--ignore-working-copy",
            "-r",
            "@-",
            "human.txt",
        ],
    );
    common::assert_ok(&human_show, "human file show");
    assert_eq!(human_show.stdout, human_bytes);

    let main = fx.run_in(&human_dir, &["bookmark", "create", "main", "-r", "@-"]);
    common::assert_ok(&main, "human moves main");
    let bookmarks = fx.run_in(&human_dir, &["bookmark", "list"]);
    common::assert_ok(&bookmarks, "human bookmark list");
    assert!(
        common::stdout_str(&bookmarks).contains("main"),
        "human bookmark list:\n{}",
        common::stdout_str(&bookmarks)
    );
    let commit_out = fx.run_in(
        &human_dir,
        &["log", "--no-graph", "-r", "@-", "-T", "commit_id"],
    );
    common::assert_ok(&commit_out, "human commit id");
    let human_commit = common::stdout_str(&commit_out).trim().to_string();

    // ── 2. Agent peer: node workspace, own namespace, no main/foreign/forge ──
    let agent_who = parse_json(
        &fx.run(&["whoami", "--server", &fx.agent.addr, "--json"]),
        "agent whoami",
    );
    assert_eq!(agent_who["identity"], "agent-7");
    assert_eq!(agent_who["nodeName"], "agent-7");
    assert_eq!(agent_who["authMode"], "tailscale");
    assert_eq!(agent_who["role"], "workspace");
    assert_eq!(agent_who["workspace"], "agent-7");
    assert_eq!(agent_who["repos"], serde_json::json!(["*"]));

    let agent_dir = fx.tmp.path().join("agent-7");
    let agent_repo_url = format!("http://{}/repos/project", fx.agent.addr);
    let agent_clone = fx.run(&[
        "clone",
        &agent_repo_url,
        agent_dir.to_str().unwrap(),
        "--workspace",
        "agent-7",
    ]);
    common::assert_ok(&agent_clone, "agent clone");

    let agent_bytes = b"agent workspace publish\x00\xff\n".to_vec();
    std::fs::write(agent_dir.join("agent.txt"), &agent_bytes).unwrap();
    common::assert_ok(
        &fx.run_in(&agent_dir, &["new", "-m", "agent publish"]),
        "agent publishes its workspace",
    );
    let agent_show = fx.run_in(
        &agent_dir,
        &[
            "file",
            "show",
            "--ignore-working-copy",
            "-r",
            "agent-7@",
            "agent.txt",
        ],
    );
    common::assert_ok(&agent_show, "agent reads agent-7@");
    assert_eq!(agent_show.stdout, agent_bytes);

    let agent_bookmark = fx.run_in(
        &agent_dir,
        &["bookmark", "create", "agent-7/task-1", "-r", "@-"],
    );
    common::assert_ok(&agent_bookmark, "agent publishes in its own namespace");

    let agent_main = fx.run_in(&agent_dir, &["bookmark", "set", "main", "-r", "@-"]);
    assert!(
        !agent_main.status.success(),
        "agent moved main\nstdout:\n{}\nstderr:\n{}",
        common::stdout_str(&agent_main),
        common::stderr_str(&agent_main)
    );
    let agent_main_err = common::stderr_str(&agent_main);
    assert!(
        agent_main_err.contains("403") && agent_main_err.contains("main"),
        "agent main refusal should name 403 and main:\n{agent_main_err}"
    );

    // Moving another workspace's pointer through a hand-built operation is
    // also refused, and nothing of it sticks.
    let (version, head_id, view) = head_view(&server_addr, "project", AGENT_IP);
    let agent_pointer = view
        .wc_commit_ids
        .get(&WorkspaceNameBuf::from("agent-7"))
        .expect("agent-7 has a working-copy pointer")
        .clone();
    let mut steals_mainline = view.clone();
    steals_mainline
        .wc_commit_ids
        .insert(WorkspaceNameBuf::from("mainline"), agent_pointer.clone());
    let forged = fabricate(
        &server_addr,
        "project",
        AGENT_IP,
        &steals_mainline,
        vec![head_id.clone()],
        "agent tries to move mainline",
    );
    let (status, body) = publish(
        &server_addr,
        "project",
        AGENT_IP,
        version,
        &head_id,
        &forged,
        "agent-7",
    );
    assert_eq!(
        status, 403,
        "agent moved another workspace's pointer: {body}"
    );
    assert!(
        body.contains("mainline"),
        "refusal should name the workspace pointer: {body}"
    );
    let (_, _, served) = head_view(&server_addr, "project", ADMIN_IP);
    assert_ne!(
        served
            .wc_commit_ids
            .get(&WorkspaceNameBuf::from("mainline")),
        Some(&agent_pointer),
        "mainline moved despite the refused publish"
    );

    for args in [
        vec![
            "repo",
            "create",
            "--server",
            fx.agent.addr.as_str(),
            "agent-repo",
        ],
        vec![
            "repo",
            "delete",
            "--server",
            fx.agent.addr.as_str(),
            "project",
        ],
    ] {
        let out = fx.run(&args);
        assert!(
            !out.status.success(),
            "agent forge admin command succeeded: {args:?}"
        );
        let stderr = common::stderr_str(&out);
        assert!(
            stderr.contains("403"),
            "agent forge admin refusal should be 403:\n{stderr}"
        );
    }

    // ── 3. CI peer: read-only everywhere, 403 on any mutation ────────────
    let ci_who = parse_json(
        &fx.run(&["whoami", "--server", &fx.ci.addr, "--json"]),
        "ci whoami",
    );
    assert_eq!(ci_who["identity"], "ci-runner");
    assert_eq!(ci_who["nodeName"], "ci-runner");
    assert_eq!(ci_who["authMode"], "tailscale");
    assert_eq!(ci_who["role"], "readonly");
    assert_eq!(ci_who["workspace"], serde_json::Value::Null);
    assert_eq!(ci_who["repos"], serde_json::json!(["*"]));
    assert_eq!(ci_who["canWriteChecks"], true);

    let ci_repos = parse_json(
        &fx.run(&["repo", "list", "--server", &fx.ci.addr, "--json"]),
        "ci repo list",
    );
    assert!(
        ci_repos["repos"]
            .as_array()
            .unwrap()
            .iter()
            .any(|repo| repo["name"] == "project"),
        "ci repo list: {ci_repos}"
    );

    for path in [
        "/api/whoami",
        "/api/repos",
        "/repos/project/api/info",
        "/repos/project/api/heads",
    ] {
        let response = raw_get(&server_addr, path, CI_IP);
        assert_eq!(
            response.status().as_u16(),
            200,
            "CI read of {path} was refused"
        );
    }
    let commit_response = raw_get(
        &server_addr,
        &format!("/repos/project/api/objects/commit/{human_commit}"),
        CI_IP,
    );
    assert_eq!(commit_response.status().as_u16(), 200, "CI commit read");
    let commit_bytes = commit_response.bytes().expect("read commit object");
    let commit =
        jj_tandem_jj::protos::simple_store::Commit::decode(&*commit_bytes).expect("decode commit");
    let tree_id = commit.root_tree[0].clone();
    let tree_response = raw_get(
        &server_addr,
        &format!(
            "/repos/project/api/objects/tree/{}",
            jj_tandem_protocol::hex::to_hex(&tree_id)
        ),
        CI_IP,
    );
    assert_eq!(tree_response.status().as_u16(), 200, "CI tree read");
    let tree_bytes = tree_response.bytes().expect("read tree object");
    let tree = jj_tandem_jj::proto_convert::tree_from_proto(
        jj_tandem_jj::protos::simple_store::Tree::decode(&*tree_bytes).expect("decode tree proto"),
    );
    let file_id = tree
        .entries()
        .find(|entry| entry.name().as_internal_str() == "human.txt")
        .expect("human.txt in tree")
        .value();
    let file_id = match file_id {
        jj_lib::backend::TreeValue::File { id, .. } => id.to_bytes(),
        other => panic!("human.txt is not a file: {other:?}"),
    };
    let file_response = raw_get(
        &server_addr,
        &format!(
            "/repos/project/api/objects/file/{}",
            jj_tandem_protocol::hex::to_hex(&file_id)
        ),
        CI_IP,
    );
    assert_eq!(file_response.status().as_u16(), 200, "CI file read");
    assert_eq!(
        file_response.bytes().expect("read file object").to_vec(),
        human_bytes,
        "CI must read exact repository file bytes"
    );

    let writer_status = post_json_with_headers(
        &server_addr,
        "/repos/project/api/workspaces/agent-7/writer",
        &[("X-Forwarded-For", CI_IP)],
        serde_json::json!({ "holder": "ci-writer" }),
    );
    assert_eq!(
        writer_status.0, 403,
        "CI claimed writer role: {}",
        writer_status.1
    );
    for (path, body, headers) in [
        (
            "/repos/project/api/heads",
            serde_json::json!({ "oldIds": [], "newId": "00".repeat(64), "workspaceId": "" }),
            vec![("X-Forwarded-For", CI_IP), ("If-Match", "\"0\"")],
        ),
        (
            "/repos/project/api/views",
            serde_json::json!({}),
            vec![("X-Forwarded-For", CI_IP)],
        ),
    ] {
        let (status, response) = post_json_with_headers(&server_addr, path, &headers, body);
        assert_eq!(status, 403, "CI mutated {path}: {response}");
    }
    let publish_response = common::http_client()
        .post(common::api_url(&server_addr, "/repos/project/api/publish"))
        .header("X-Forwarded-For", CI_IP)
        .header("If-Match", "\"0\"")
        .body(b"bad".to_vec())
        .send()
        .expect("CI publish attempt");
    assert_eq!(
        publish_response.status().as_u16(),
        403,
        "CI publish attempt must be forbidden before decoding"
    );
    for args in [
        vec!["repo", "create", "--server", fx.ci.addr.as_str(), "ci-repo"],
        vec!["repo", "delete", "--server", fx.ci.addr.as_str(), "project"],
    ] {
        let out = fx.run(&args);
        assert!(
            !out.status.success(),
            "CI forge admin command succeeded: {args:?}"
        );
        assert!(
            common::stderr_str(&out).contains("403"),
            "CI forge admin refusal should be 403:\n{}",
            common::stderr_str(&out)
        );
    }

    // ── 4. Unknown tagged peer: refused with 403 ─────────────────────────
    for path in ["/api/whoami", "/api/repos", "/repos/project/api/info"] {
        // An explicitly empty capability fails WhoIs before role resolution.
        assert_eq!(
            raw_get(&server_addr, path, EMPTY_CAP_IP).status().as_u16(),
            401,
            "empty capability accepted for {path}"
        );
        let response = raw_get(&server_addr, path, UNKNOWN_IP);
        assert_eq!(response.status().as_u16(), 403, "unknown peer read {path}");
    }
    let unknown_cli = fx.run(&["whoami", "--server", &fx.unknown.addr, "--json"]);
    assert!(!unknown_cli.status.success());
    assert!(
        common::stderr_str(&unknown_cli).contains("403"),
        "unknown peer CLI refusal:\n{}",
        common::stderr_str(&unknown_cli)
    );

    // ── 5. X-Tandem-As is ignored in Tailscale mode ──────────────────────
    let spoofed = raw_get_with_headers(
        &server_addr,
        "/api/whoami",
        &[("X-Forwarded-For", CI_IP), ("X-Tandem-As", "admin")],
    );
    assert_eq!(spoofed.status().as_u16(), 200);
    let spoofed: serde_json::Value = spoofed.json().expect("decode spoofed whoami");
    assert_eq!(spoofed["identity"], "ci-runner");
    assert_eq!(spoofed["role"], "readonly");
    assert_eq!(spoofed["workspace"], serde_json::Value::Null);

    let spoofed_agent = raw_get_with_headers(
        &server_addr,
        "/api/whoami",
        &[("X-Forwarded-For", AGENT_IP), ("X-Tandem-As", "admin")],
    );
    assert_eq!(spoofed_agent.status().as_u16(), 200);
    let spoofed_agent: serde_json::Value = spoofed_agent.json().expect("decode agent whoami");
    assert_eq!(spoofed_agent["role"], "workspace");
    assert_eq!(spoofed_agent["workspace"], "agent-7");

    let spoofed_publish = common::http_client()
        .post(common::api_url(
            &server_addr,
            "/repos/project/api/workspaces/agent-7/writer",
        ))
        .header("X-Forwarded-For", CI_IP)
        .header("X-Tandem-As", "admin")
        .json(&serde_json::json!({ "holder": "spoofed" }))
        .send()
        .expect("spoofed writer claim");
    assert_eq!(
        spoofed_publish.status().as_u16(),
        403,
        "X-Tandem-As admin bypassed read-only Tailscale authority"
    );

    let env_spoof = parse_json(
        &fx.run_with_env(
            &["whoami", "--server", &fx.ci.addr, "--json"],
            &[("TANDEM_AS", "admin")],
        ),
        "ci whoami with TANDEM_AS=admin",
    );
    assert_eq!(
        env_spoof["role"], "readonly",
        "TANDEM_AS changed Tailscale identity: {env_spoof}"
    );
    assert_eq!(env_spoof["identity"], "ci-runner");
}

impl TailscaleFixture {
    fn run_in(&self, dir: &std::path::Path, args: &[&str]) -> std::process::Output {
        common::run_tandem_in(dir, args, &self.home)
    }
}

// ─── Help, argument errors, and vocabulary ───────────────────────────────────

#[test]
fn help_and_argument_errors_work_without_a_server() {
    let tmp = tempfile::tempdir().unwrap();
    let home = common::isolated_home(tmp.path());

    let help = common::run_tandem_in(tmp.path(), &["--help"], &home);
    common::assert_ok(&help, "td --help");
    let help_text = common::stdout_str(&help);
    for expected in [
        "--auth",
        "whoami",
        "repo",
        "td file show",
        "TANDEM_TAILSCALE_SOCKET",
        "TANDEM_TAILSCALE_CAP_KEY",
    ] {
        assert!(
            help_text.contains(expected),
            "td --help missing {expected:?}:\n{help_text}"
        );
    }
    for retired in [
        "TANDEM_TOKEN",
        "TANDEM_ADMIN_TOKEN",
        "TANDEM_RETAINED_SIGNING_KEYS",
        "admin token",
        "hosted repository",
    ] {
        assert!(
            !help_text.contains(retired),
            "td --help still mentions retired {retired:?}:\n{help_text}"
        );
    }

    let serve_help = common::run_tandem_in(tmp.path(), &["serve", "--help"], &home);
    common::assert_ok(&serve_help, "td serve --help");
    let serve_help_text = common::stdout_str(&serve_help);
    for expected in ["--auth", "--single-repo", "--tailscale-socket", "--cap-key"] {
        assert!(
            serve_help_text.contains(expected),
            "td serve --help missing {expected:?}:\n{serve_help_text}"
        );
    }
    for retired in ["--admin-token", "--hosted", "TANDEM_ADMIN_TOKEN"] {
        assert!(
            !serve_help_text.contains(retired),
            "td serve --help still mentions {retired:?}:\n{serve_help_text}"
        );
    }

    let clone_help = common::run_tandem_in(tmp.path(), &["clone", "--help"], &home);
    common::assert_ok(&clone_help, "td clone --help");
    let clone_help_text = common::stdout_str(&clone_help);
    assert!(clone_help_text.contains("--create"), "{clone_help_text}");
    assert!(!clone_help_text.contains("--token"), "{clone_help_text}");

    for help_args in [
        vec!["whoami", "--help"],
        vec!["repo", "--help"],
        vec!["repo", "import", "--help"],
        vec!["checks", "--help"],
        vec!["checks", "list", "--help"],
        vec!["checks", "report", "--help"],
        vec!["init", "--help"],
        vec!["watch", "--help"],
        vec!["up", "--help"],
    ] {
        let out = common::run_tandem_in(tmp.path(), &help_args, &home);
        common::assert_ok(&out, &format!("td {:?} --help", help_args));
    }

    for flag in ["--version", "-V"] {
        let version = common::run_tandem_in(tmp.path(), &[flag], &home);
        common::assert_ok(&version, "offline td version");
        assert_eq!(
            common::stdout_str(&version),
            format!("td {}\n", env!("CARGO_PKG_VERSION"))
        );
    }

    // Missing required server input names the flag without contacting anything.
    let missing = common::run_tandem_in(tmp.path(), &["whoami"], &home);
    assert!(!missing.status.success());
    let missing_err = common::stderr_str(&missing);
    assert!(
        missing_err.contains("--server") && missing_err.to_lowercase().contains("required"),
        "missing server diagnostic:\n{missing_err}"
    );

    let missing_check_ids = common::run_tandem_in(
        tmp.path(),
        &["checks", "report", "--name", "unit", "--status", "passed"],
        &home,
    );
    assert!(!missing_check_ids.status.success());
    let missing_check_err = common::stderr_str(&missing_check_ids);
    assert!(
        missing_check_err.contains("--rev")
            && missing_check_err.contains("--change-id")
            && missing_check_err.contains("--commit-id"),
        "missing check ids diagnostic:\n{missing_check_err}"
    );

    let missing_check_server = common::run_tandem_in(tmp.path(), &["checks", "list"], &home);
    assert!(!missing_check_server.status.success());
    let missing_check_server_err = common::stderr_str(&missing_check_server);
    assert!(
        missing_check_server_err.contains("--server")
            && missing_check_server_err.contains("TANDEM_SERVER"),
        "missing check server diagnostic:\n{missing_check_server_err}"
    );

    // Invalid addresses name the input they refused.
    for (args, needle) in [
        (
            vec!["clone", "ftp://example.test/project", "."],
            "ftp://example.test/project",
        ),
        (vec!["clone", "example.test/a/b", "."], "example.test/a/b"),
        (vec!["clone", "", "."], "address"),
    ] {
        let out = common::run_tandem_in(tmp.path(), &args, &home);
        assert!(!out.status.success(), "td {args:?} unexpectedly succeeded");
        let stderr = common::stderr_str(&out);
        assert!(
            stderr.contains(needle),
            "argument error for {args:?} should name {needle:?}:\n{stderr}"
        );
    }

    // A failed connection names the server address that could not be reached.
    let unreachable_addr = "127.0.0.1:1";
    let unreachable =
        common::run_tandem_in(tmp.path(), &["whoami", "--server", unreachable_addr], &home);
    assert!(!unreachable.status.success());
    let unreachable_err = common::stderr_str(&unreachable);
    assert!(
        unreachable_err.contains(unreachable_addr),
        "connection error should name {unreachable_addr}:\n{unreachable_err}"
    );
}

#[test]
fn tailscale_ci_peer_checkout_is_readonly_zero_write_and_exact() {
    let fx = TailscaleFixture::start();

    // Seed project main through the admin peer using a local Git import.
    let source = fx.tmp.path().join("ci-source-git");
    std::fs::create_dir_all(source.join("services/api")).unwrap();
    std::fs::write(
        source.join("services/api/main.rs"),
        b"fn main() { println!(\"ci exact bytes\"); }\n",
    )
    .unwrap();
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
    common::assert_ok(&common::run_git_in(&source, &["add", "--all"]), "git add");
    common::assert_ok(
        &common::run_git_in(&source, &["commit", "-q", "-m", "initial ci project"]),
        "git commit",
    );
    let import = fx.run(&[
        "repo",
        "import",
        "--server",
        &fx.admin.addr,
        source.to_str().unwrap(),
        "project",
        "--branch",
        "main",
    ]);
    common::assert_ok(&import, "admin import project");

    let heads_before = raw_get(&fx.server.addr, "/repos/project/api/heads", CI_IP);
    assert_eq!(heads_before.status().as_u16(), 200);
    let heads_before: serde_json::Value = heads_before.json().expect("heads before");
    let workspaces_before = raw_get(&fx.server.addr, "/repos/project/api/workspaces", CI_IP);
    assert_eq!(workspaces_before.status().as_u16(), 200);
    let workspaces_before: serde_json::Value = workspaces_before.json().expect("workspaces before");

    let ci_dir = fx.tmp.path().join("ci-checkout");
    let repo_url = format!("http://{}/repos/project", fx.ci.addr);
    let checkout = fx.run(&[
        "checkout",
        &repo_url,
        ci_dir.to_str().unwrap(),
        "--rev",
        "main",
        "--sparse",
        "services/api",
    ]);
    common::assert_ok(&checkout, "tag:ci checkout");
    assert_eq!(
        std::fs::read(ci_dir.join("services/api/main.rs")).expect("ci main.rs"),
        b"fn main() { println!(\"ci exact bytes\"); }\n",
        "tag:ci checkout must write exact bytes"
    );
    assert!(!ci_dir.join(".jj").exists(), "checkout must not create .jj");

    let heads_after = raw_get(&fx.server.addr, "/repos/project/api/heads", CI_IP);
    assert_eq!(heads_after.status().as_u16(), 200);
    let heads_after: serde_json::Value = heads_after.json().expect("heads after");
    assert_eq!(
        heads_after["version"], heads_before["version"],
        "tag:ci checkout must not version heads"
    );
    let workspaces_after = raw_get(&fx.server.addr, "/repos/project/api/workspaces", CI_IP);
    assert_eq!(workspaces_after.status().as_u16(), 200);
    let workspaces_after: serde_json::Value = workspaces_after.json().expect("workspaces after");
    assert_eq!(
        workspaces_after, workspaces_before,
        "tag:ci checkout must not register a workspace"
    );

    // A read-only CI peer cannot land.
    let denied = fx.run(&[
        "land",
        "workspace:agent-7",
        "--into",
        "main",
        "--server",
        &repo_url,
    ]);
    assert!(!denied.status.success(), "tag:ci peer landed onto main");
    let denied_stderr = common::stderr_str(&denied);
    assert!(
        denied_stderr.contains("403"),
        "text tag:ci land refusal should name 403:\n{denied_stderr}"
    );
}

#[test]
fn tailscale_tag_ci_reports_and_lists_checks_as_peer_identity() {
    let fx = TailscaleFixture::start();
    let who = parse_json(
        &fx.run(&["whoami", "--server", &fx.ci.addr, "--json"]),
        "tag:ci whoami",
    );
    assert_eq!(who["identity"], "ci-runner");
    assert_eq!(who["role"], "readonly");
    assert_eq!(who["canWriteChecks"], true);

    let source = fx.tmp.path().join("checks-source-git");
    std::fs::create_dir_all(source.join("services/api")).unwrap();
    std::fs::write(
        source.join("services/api/main.rs"),
        b"fn main() { println!(\"checks fixture\"); }\n",
    )
    .unwrap();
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
    common::assert_ok(&common::run_git_in(&source, &["add", "--all"]), "git add");
    common::assert_ok(
        &common::run_git_in(&source, &["commit", "-q", "-m", "initial checks monorepo"]),
        "git commit",
    );
    let import = fx.run(&[
        "repo",
        "import",
        "--server",
        &fx.admin.addr,
        source.to_str().unwrap(),
        "monorepo",
        "--branch",
        "main",
    ]);
    common::assert_ok(&import, "admin import monorepo");

    let tree_response = raw_get(&fx.server.addr, "/repos/monorepo/api/tree?rev=main", CI_IP);
    assert_eq!(tree_response.status().as_u16(), 200, "tag:ci tree read");
    let tree: serde_json::Value = tree_response.json().expect("decode tree");
    let change_id = tree["changeId"]
        .as_str()
        .expect("main change id")
        .to_string();
    let commit_id = tree["commitId"]
        .as_str()
        .expect("main commit id")
        .to_string();

    let (status, run) = post_json_with_headers(
        &fx.server.addr,
        "/repos/monorepo/api/checks",
        &[("X-Forwarded-For", CI_IP)],
        serde_json::json!({
            "name": "unit",
            "changeId": change_id,
            "commitId": commit_id,
            "status": "passed",
            "summary": "all green"
        }),
    );
    assert_eq!(status, 200, "tag:ci report check: {run}");
    assert_eq!(run["name"], "unit");
    assert_eq!(run["status"], "passed");
    assert_eq!(run["reporter"], "ci-runner");
    assert_eq!(run["changeId"], change_id);
    assert_eq!(run["commitId"], commit_id);
    assert_eq!(run["summary"], "all green");

    let repo_url = format!("http://{}/repos/monorepo", fx.ci.addr);
    let listed = parse_json(
        &fx.run(&[
            "checks", "list", "--server", &repo_url, "--rev", "main", "--json",
        ]),
        "tag:ci checks list",
    );
    let checks = listed["checks"].as_array().expect("checks array");
    assert_eq!(checks.len(), 1, "listed checks: {listed}");
    assert_eq!(checks[0]["name"], "unit");
    assert_eq!(checks[0]["status"], "passed");
    assert_eq!(checks[0]["reporter"], "ci-runner");
    assert_eq!(checks[0]["summary"], "all green");
    assert_eq!(checks[0]["changeId"], change_id);
    assert_eq!(checks[0]["commitId"], commit_id);
}

#[test]
fn nothing_user_facing_says_lease() {
    let fx = TailscaleFixture::start();
    create_project_repo(&fx);

    let mut seen = String::new();
    for args in [
        vec!["--help"],
        vec!["serve", "--help"],
        vec!["init", "--help"],
        vec!["watch", "--help"],
        vec!["up", "--help"],
        vec!["whoami", "--help"],
        vec!["repo", "--help"],
    ] {
        let out = fx.run(&args);
        seen.push_str(&common::stdout_str(&out));
        seen.push_str(&common::stderr_str(&out));
    }

    // The writer-role endpoint, in both the granted and refused answers.
    let (_, held) = post_json_with_headers(
        &fx.server.addr,
        "/repos/project/api/workspaces/mainline/writer",
        &[("X-Forwarded-For", ADMIN_IP)],
        serde_json::json!({ "holder": "daemon-1" }),
    );
    seen.push_str(&held.to_string());
    let (_, refused) = post_json_with_headers(
        &fx.server.addr,
        "/repos/project/api/workspaces/mainline/writer",
        &[("X-Forwarded-For", ADMIN_IP)],
        serde_json::json!({ "holder": "daemon-2" }),
    );
    seen.push_str(&refused.to_string());

    let says_lease = seen
        .to_lowercase()
        .split(|c: char| !c.is_ascii_alphabetic())
        .any(|word| matches!(word, "lease" | "leases" | "leased" | "leasing"));
    assert!(!says_lease, "something user-facing says \"lease\":\n{seen}");
}

#[test]
fn loopback_forwarded_for_enforces_capmap_over_tailscale_user_login() {
    let fx = TailscaleFixture::start();
    for repo in ["allowed", "denied"] {
        let out = fx.run(&["repo", "create", "--server", &fx.admin.addr, repo]);
        common::assert_ok(&out, &format!("create repo {repo}"));
    }

    let client = reqwest::blocking::Client::new();
    let get = |path: &str| {
        client
            .get(format!("http://{}{}", fx.server.addr, path))
            .header("X-Forwarded-For", SCOPED_HUMAN_IP)
            .header("Tailscale-User-Login", "scoped@example.com")
            .send()
            .unwrap()
    };

    let who = get("/api/whoami");
    assert_eq!(who.status(), 200);
    let who_json: serde_json::Value = who.json().unwrap();
    assert_eq!(who_json["role"], "workspace");
    assert_eq!(who_json["workspace"], "laptop");

    assert_eq!(get("/repos/allowed/api/info").status(), 200);
    assert_eq!(get("/repos/denied/api/info").status(), 403);
}

#[test]
fn live_tailscale_end_to_end_self_hosting_smoke() {
    if std::env::var_os("TANDEM_TEST_LIVE_TAILSCALE").is_none() {
        return;
    }

    let ip_output = std::process::Command::new("tailscale")
        .args(["ip", "-4"])
        .output()
        .expect("run tailscale ip -4");
    assert!(
        ip_output.status.success(),
        "tailscale ip -4 failed: {}",
        String::from_utf8_lossy(&ip_output.stderr)
    );
    let ts_ip = String::from_utf8_lossy(&ip_output.stdout)
        .lines()
        .next()
        .expect("tailscale IPv4")
        .trim()
        .to_string();

    let free_port_on = |host: &str| -> u16 {
        let listener = TcpListener::bind(format!("{host}:0")).expect("bind free port");
        listener.local_addr().unwrap().port()
    };

    let tmp = tempfile::tempdir().unwrap();
    let home = common::isolated_home(tmp.path());
    let bucket = tmp.path().join("bucket");
    let cache1 = tmp.path().join("cache-1");
    let cache2 = tmp.path().join("cache-2");
    let client_cache = tmp.path().join("client-cache");
    std::fs::create_dir_all(&bucket).unwrap();
    std::fs::create_dir_all(&cache1).unwrap();
    std::fs::create_dir_all(&cache2).unwrap();
    std::fs::create_dir_all(&client_cache).unwrap();

    let port1 = free_port_on(&ts_ip);
    let addr1 = format!("{ts_ip}:{port1}");
    let bucket_text = bucket.to_string_lossy().into_owned();
    let mut server1 = ServerGuard {
        child: common::spawn_forge_server(
            &cache1,
            &addr1,
            &["--auth", "tailscale", "--bucket", &bucket_text],
            &[],
            &home,
        ),
        addr: addr1.clone(),
    };
    common::wait_for_forge_server(&addr1, &mut server1.child);

    let who_out = common::run_tandem_in(
        tmp.path(),
        &["whoami", "--server", &format!("http://{addr1}"), "--json"],
        &home,
    );
    common::assert_ok(&who_out, "live td whoami");
    let who = parse_json(&who_out, "live whoami");
    assert_eq!(who["authMode"], "tailscale");
    assert!(!who["identity"].as_str().unwrap_or_default().is_empty());

    let source = tmp.path().join("live-src");
    std::fs::create_dir_all(&source).unwrap();
    common::assert_ok(
        &common::run_git_in(&source, &["init", "-q", "-b", "main"]),
        "git init",
    );
    common::assert_ok(
        &common::run_git_in(&source, &["config", "user.name", "Live Smoke"]),
        "git config name",
    );
    common::assert_ok(
        &common::run_git_in(&source, &["config", "user.email", "live@example.com"]),
        "git config email",
    );
    common::assert_ok(
        &common::run_git_in(&source, &["config", "commit.gpgsign", "false"]),
        "git config gpgsign",
    );
    let live_bytes = b"live tailscale bundle bytes\n".to_vec();
    std::fs::write(source.join("live.txt"), &live_bytes).unwrap();
    common::assert_ok(&common::run_git_in(&source, &["add", "--all"]), "git add");
    common::assert_ok(
        &common::run_git_in(&source, &["commit", "-q", "-m", "initial live commit"]),
        "git commit",
    );

    common::assert_ok(
        &common::run_tandem_in(
            tmp.path(),
            &[
                "repo",
                "import",
                "--server",
                &format!("http://{addr1}"),
                source.to_str().unwrap(),
                "live-smoke",
                "--json",
            ],
            &home,
        ),
        "live td repo import",
    );

    let clone_dir = tmp.path().join("live-clone");
    let env = [("TANDEM_CACHE_DIR", client_cache.to_str().unwrap())];
    common::assert_ok(
        &common::run_tandem_in_with_env(
            tmp.path(),
            &[
                "clone",
                &format!("http://{addr1}/live-smoke"),
                clone_dir.to_str().unwrap(),
                "--workspace",
                "live-agent",
            ],
            &env,
            &home,
        ),
        "live td clone",
    );
    let updated_bytes = b"updated over real tailscale\n".to_vec();
    std::fs::write(clone_dir.join("updated.txt"), &updated_bytes).unwrap();
    common::assert_ok(
        &common::run_tandem_in_with_env(
            &clone_dir,
            &["describe", "-m", "live update"],
            &env,
            &home,
        ),
        "live td describe",
    );
    common::assert_ok(
        &common::run_tandem_in_with_env(
            &clone_dir,
            &["bookmark", "set", "main", "-r", "@"],
            &env,
            &home,
        ),
        "live bookmark set main",
    );
    common::assert_ok(
        &common::run_tandem_in(
            tmp.path(),
            &[
                "repo",
                "compact",
                "--server",
                &format!("http://{addr1}"),
                "live-smoke",
                "--gc",
                "--json",
            ],
            &home,
        ),
        "live td repo compact --gc",
    );
    drop(server1);

    let port2 = free_port_on(&ts_ip);
    let addr2 = format!("{ts_ip}:{port2}");
    let mut server2 = ServerGuard {
        child: common::spawn_forge_server(
            &cache2,
            &addr2,
            &["--auth", "tailscale", "--bucket", &bucket_text],
            &[],
            &home,
        ),
        addr: addr2.clone(),
    };
    common::wait_for_forge_server(&addr2, &mut server2.child);

    let export_dir = tmp.path().join("live-export");
    common::assert_ok(
        &common::run_tandem_in(
            tmp.path(),
            &[
                "repo",
                "export",
                "--server",
                &format!("http://{addr2}/live-smoke"),
                export_dir.to_str().unwrap(),
                "--json",
            ],
            &home,
        ),
        "live td repo export",
    );
    assert_eq!(
        std::fs::read(export_dir.join("live.txt")).unwrap(),
        live_bytes
    );
    assert_eq!(
        std::fs::read(export_dir.join("updated.txt")).unwrap(),
        updated_bytes
    );

    // Confirm loopback X-Forwarded-For queries real tailscaled and ignores spoofed login header.
    let loopback_addr = common::free_addr();
    let loopback_cache = tmp.path().join("cache-loopback");
    std::fs::create_dir_all(&loopback_cache).unwrap();
    let mut loopback_server = ServerGuard {
        child: common::spawn_forge_server(
            &loopback_cache,
            &loopback_addr,
            &["--auth", "tailscale", "--bucket", &bucket_text],
            &[],
            &home,
        ),
        addr: loopback_addr.clone(),
    };
    common::wait_for_forge_server(&loopback_addr, &mut loopback_server.child);
    let resp = reqwest::blocking::Client::new()
        .get(format!("http://{loopback_addr}/api/whoami"))
        .header("X-Forwarded-For", &ts_ip)
        .header("Tailscale-User-Login", "fake-ignored@example.com")
        .send()
        .unwrap();
    assert_eq!(resp.status(), 200);
    let forwarded_who: serde_json::Value = resp.json().unwrap();
    assert_eq!(forwarded_who["authMode"], "tailscale");
    assert_ne!(forwarded_who["identity"], "fake-ignored@example.com");
    drop(loopback_server);

    common::assert_ok(
        &common::run_tandem_in(
            tmp.path(),
            &[
                "repo",
                "delete",
                "--server",
                &format!("http://{addr2}"),
                "live-smoke",
                "--purge",
            ],
            &home,
        ),
        "live td repo delete --purge",
    );
    fn remaining_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir(dir) else {
            return out;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                out.extend(remaining_files(&path));
            } else if path.file_name().and_then(|name| name.to_str()) != Some(".tandem-bucket-lock")
            {
                out.push(path);
            }
        }
        out
    }
    let remaining = remaining_files(&bucket.join("repos/live-smoke"));
    assert!(
        remaining.is_empty(),
        "live purge left files behind: {remaining:?}"
    );
}
