//! Ephemeral, read-only checkouts materialized straight from a Tandem server.
//!
//! This is for CI and one-shot inspection: no `.jj` repository is created, and
//! files are written from the server's tree query plus a batched prefetch.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use jj_lib::repo_path::RepoPathBuf;
use jj_tandem_client::TandemClient;
use jj_tandem_jj::protos::simple_store;
use jj_tandem_protocol::forge::{TreeEntryKind, TreeListResponse};
use jj_tandem_protocol::hex::{from_hex, to_hex};
use jj_tandem_protocol::wire;
use prost::Message as _;

use crate::workspace_init::parse_sparse_paths;

/// What an ephemeral checkout wrote.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutSummary {
    pub change_id: String,
    pub commit_id: String,
    pub files_written: usize,
    pub symlinks_written: usize,
    pub objects_fetched: usize,
}

/// Materialize `rev` into `dest_dir` without creating a jj workspace.
///
/// `sparse_paths` limits the materialized entries. When `allow_conflicts` is
/// false, any conflicted tree entry is an error; when true, conflicted entries
/// are materialized with conflict markers if the server cannot return a
/// resolved file.
pub fn checkout_ephemeral(
    server_addr: &str,
    dest_dir: &Path,
    rev: &str,
    sparse_paths: &[String],
    allow_conflicts: bool,
) -> Result<CheckoutSummary> {
    parse_sparse_paths(sparse_paths)?;
    let client = TandemClient::connect(server_addr)
        .with_context(|| format!("cannot connect to tandem server at {server_addr}"))?;
    checkout_ephemeral_with_client(&client, dest_dir, rev, sparse_paths, allow_conflicts)
}

pub(crate) fn checkout_ephemeral_with_client(
    client: &TandemClient,
    dest_dir: &Path,
    rev: &str,
    sparse_paths: &[String],
    allow_conflicts: bool,
) -> Result<CheckoutSummary> {
    let tree = client.forge_tree(rev, None, sparse_paths)?;
    let conflicted: Vec<&str> = tree
        .entries
        .iter()
        .filter(|entry| entry.conflict || matches!(entry.kind, TreeEntryKind::Conflict))
        .map(|entry| entry.path.as_str())
        .collect();
    if !allow_conflicts && !conflicted.is_empty() {
        bail!(
            "cannot check out {}: conflicted paths: {}",
            tree.commit_id,
            conflicted.join(", ")
        );
    }

    let have_ids = collect_have_ids(client, &tree);
    let mut fetched: HashMap<(u16, Vec<u8>), Vec<u8>> = HashMap::new();
    let mut objects_fetched = 0usize;
    if !tree.entries.is_empty() {
        let prefetched = client.prefetch_tree(&tree.commit_id, sparse_paths, &have_ids)?;
        for item in prefetched.items {
            if let Some(data) = item.data {
                fetched.insert((item.kind, item.id), data);
                objects_fetched += 1;
            }
        }
    }

    fs::create_dir_all(dest_dir)
        .with_context(|| format!("cannot create checkout directory {}", dest_dir.display()))?;

    let mut summary = CheckoutSummary {
        change_id: tree.change_id,
        commit_id: tree.commit_id.clone(),
        files_written: 0,
        symlinks_written: 0,
        objects_fetched,
    };

    for entry in &tree.entries {
        let full_path = entry_destination(dest_dir, &entry.path)?;
        if let Some(parent) = full_path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("cannot create directory {}", parent.display()))?;
        }
        match entry.kind {
            TreeEntryKind::File => {
                let id_hex = entry
                    .id
                    .as_deref()
                    .ok_or_else(|| anyhow!("tree entry `{}` has no object id", entry.path))?;
                let bytes = object_bytes(
                    client,
                    &fetched,
                    wire::KIND_FILE,
                    id_hex,
                    &mut summary.objects_fetched,
                )?;
                write_file(&full_path, &bytes, entry.executable)?;
                summary.files_written += 1;
            }
            TreeEntryKind::Symlink => {
                let id_hex = entry
                    .id
                    .as_deref()
                    .ok_or_else(|| anyhow!("symlink entry `{}` has no object id", entry.path))?;
                let target_bytes = object_bytes(
                    client,
                    &fetched,
                    wire::KIND_SYMLINK,
                    id_hex,
                    &mut summary.objects_fetched,
                )?;
                let target = String::from_utf8(target_bytes).with_context(|| {
                    format!("symlink entry `{}` target is not valid UTF-8", entry.path)
                })?;
                write_symlink(&target, &full_path)
                    .with_context(|| format!("cannot create symlink {}", full_path.display()))?;
                summary.symlinks_written += 1;
            }
            TreeEntryKind::Conflict => {
                if !allow_conflicts {
                    bail!(
                        "cannot check out {}: conflicted path: {}",
                        tree.commit_id,
                        entry.path
                    );
                }
                match client.forge_read_file(&tree.commit_id, &entry.path) {
                    Ok((_commit_id, _file_id, executable, bytes)) => {
                        write_file(&full_path, &bytes, executable)?;
                    }
                    Err(_) => {
                        let marker =
                            format!("<<<<<<< conflict\n{}\n>>>>>>> conflict\n", entry.path);
                        write_file(&full_path, marker.as_bytes(), false)?;
                    }
                }
                summary.files_written += 1;
            }
        }
    }

    Ok(summary)
}

fn collect_have_ids(client: &TandemClient, tree: &TreeListResponse) -> Vec<String> {
    let mut have_ids = Vec::new();
    let mut seen_ids = HashSet::new();
    let mut tree_queue: Vec<Vec<u8>> = Vec::new();

    let mut record_have = |hex: String| {
        if seen_ids.insert(hex.clone()) {
            have_ids.push(hex);
        }
    };

    if let Ok(commit_bytes) = from_hex(&tree.commit_id) {
        if let Some(raw_commit) = client.get_cached_object(wire::KIND_COMMIT, &commit_bytes) {
            record_have(tree.commit_id.clone());
            if let Ok(commit_proto) = simple_store::Commit::decode(raw_commit.as_slice()) {
                tree_queue.extend(commit_proto.root_tree);
            }
        }
    }
    if let Ok(root_tree_bytes) = from_hex(&tree.tree_id) {
        tree_queue.push(root_tree_bytes);
    }

    let mut seen_trees: HashSet<Vec<u8>> = HashSet::new();
    while let Some(tree_bytes) = tree_queue.pop() {
        if !seen_trees.insert(tree_bytes.clone()) {
            continue;
        }
        let Some(raw_tree) = client.get_cached_object(wire::KIND_TREE, &tree_bytes) else {
            continue;
        };
        record_have(to_hex(&tree_bytes));
        if let Ok(tree_proto) = simple_store::Tree::decode(raw_tree.as_slice()) {
            for entry in tree_proto.entries {
                if let Some(simple_store::TreeValue {
                    value: Some(simple_store::tree_value::Value::TreeId(child_id)),
                }) = entry.value
                {
                    tree_queue.push(child_id);
                }
            }
        }
    }

    for entry in &tree.entries {
        let Some(id_hex) = entry.id.as_deref() else {
            continue;
        };
        let Ok(id_bytes) = from_hex(id_hex) else {
            continue;
        };
        let kind = match entry.kind {
            TreeEntryKind::File => wire::KIND_FILE,
            TreeEntryKind::Symlink => wire::KIND_SYMLINK,
            TreeEntryKind::Conflict => continue,
        };
        if client.has_cached_object(kind, &id_bytes) {
            record_have(id_hex.to_string());
        }
    }
    have_ids
}

fn object_bytes(
    client: &TandemClient,
    fetched: &HashMap<(u16, Vec<u8>), Vec<u8>>,
    kind: u16,
    id_hex: &str,
    objects_fetched: &mut usize,
) -> Result<Vec<u8>> {
    let id_bytes = from_hex(id_hex).with_context(|| format!("decode object id `{id_hex}`"))?;
    if let Some(data) = fetched.get(&(kind, id_bytes.clone())) {
        return Ok(data.clone());
    }
    if let Some(data) = client.get_cached_object(kind, &id_bytes) {
        return Ok(data);
    }
    let data = client.get_object(kind, &id_bytes)?;
    *objects_fetched += 1;
    Ok(data)
}

fn entry_destination(dest_dir: &Path, entry_path: &str) -> Result<PathBuf> {
    if entry_path.is_empty() {
        bail!("invalid tree entry path: path must not be empty");
    }
    let repo_path = RepoPathBuf::from_relative_path(Path::new(entry_path))
        .map_err(|e| anyhow!("invalid tree entry path `{entry_path}`: {e}"))?;
    if repo_path.is_root() {
        bail!("invalid tree entry path `{entry_path}`: path must name a file");
    }
    let mut path = dest_dir.to_path_buf();
    for component in repo_path.as_internal_file_string().split('/') {
        match path.symlink_metadata() {
            Ok(meta) if meta.is_symlink() => {
                bail!(
                    "cannot check out `{entry_path}` through symlink {}",
                    path.display()
                )
            }
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(error).with_context(|| format!("cannot inspect {}", path.display()));
            }
            _ => {}
        }
        path.push(component);
    }
    Ok(path)
}

// Replace the directory entry, so a previous checkout's symlink is never
// followed and an executable bit cannot leak into a later regular file.
fn write_file(path: &Path, bytes: &[u8], executable: bool) -> Result<()> {
    use std::io::Write as _;

    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if executable { 0o755 } else { 0o666 };
        builder.permissions(fs::Permissions::from_mode(mode));
    }
    let mut file = builder
        .tempfile_in(path.parent().expect("validated file path"))
        .with_context(|| format!("cannot create temporary file for {}", path.display()))?;
    file.write_all(bytes)
        .with_context(|| format!("cannot write {}", path.display()))?;
    file.persist(path)
        .with_context(|| format!("cannot replace {}", path.display()))?;
    Ok(())
}

#[cfg(unix)]
fn write_symlink(target: &str, path: &Path) -> std::io::Result<()> {
    if path.symlink_metadata().is_ok() {
        let _ = fs::remove_file(path);
    }
    std::os::unix::fs::symlink(target, path)
}

#[cfg(not(unix))]
fn write_symlink(_target: &str, _path: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "symlinks are not supported on this platform",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use jj_tandem_client::cache::DiskCache;
    use jj_tandem_protocol::forge::{
        PrefetchTreeRequest, TreeEntry, TreeEntryKind, TreeListResponse,
    };
    use jj_tandem_protocol::hex::to_hex;
    use jj_tandem_protocol::wire::{self, FetchObjectItem};

    #[test]
    #[cfg(unix)]
    fn entry_paths_cannot_traverse_directory_symlinks() {
        let dest = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), dest.path().join("src")).unwrap();
        assert!(entry_destination(dest.path(), "src/lib.rs").is_err());
        assert!(entry_destination(dest.path(), "src/sub/lib.rs").is_err());
    }

    #[test]
    fn entry_paths_cannot_escape_the_destination() {
        let dir = tempfile::tempdir().unwrap();
        for bad in ["", ".", "..", "../escape", "/abs/path"] {
            assert!(
                entry_destination(dir.path(), bad).is_err(),
                "expected path {bad:?} to be rejected"
            );
        }
        assert_eq!(
            entry_destination(dir.path(), "src/lib.rs").unwrap(),
            dir.path().join("src/lib.rs")
        );
    }

    struct RecordedRequest {
        path: String,
        body: Vec<u8>,
    }

    type Handler = dyn Fn(&str, &str, &[u8]) -> (u16, Vec<(String, String)>, Vec<u8>) + Send + Sync;

    struct MockServer {
        addr: String,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
        stop: Arc<AtomicBool>,
        acceptor: Option<std::thread::JoinHandle<()>>,
        connections: Arc<Mutex<Vec<TcpStream>>>,
    }

    impl MockServer {
        fn start(
            handler: impl Fn(&str, &str, &[u8]) -> (u16, Vec<(String, String)>, Vec<u8>)
                + Send
                + Sync
                + 'static,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
            let addr = listener.local_addr().expect("local addr").to_string();
            listener
                .set_nonblocking(true)
                .expect("nonblocking listener");
            let requests = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let connections = Arc::new(Mutex::new(Vec::new()));
            let handler: Arc<Handler> = Arc::new(handler);
            let acceptor = {
                let requests = Arc::clone(&requests);
                let stop = Arc::clone(&stop);
                let connections = Arc::clone(&connections);
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        match listener.accept() {
                            Ok((stream, _)) => {
                                stream.set_nonblocking(false).expect("blocking connection");
                                connections
                                    .lock()
                                    .unwrap()
                                    .push(stream.try_clone().unwrap());
                                let requests = Arc::clone(&requests);
                                let handler = Arc::clone(&handler);
                                std::thread::spawn(move || serve_mock(stream, requests, handler));
                            }
                            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                                std::thread::sleep(Duration::from_millis(2));
                            }
                            Err(_) => break,
                        }
                    }
                })
            };
            Self {
                addr,
                requests,
                stop,
                acceptor: Some(acceptor),
                connections,
            }
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.acceptor.take() {
                let _ = handle.join();
            }
            for connection in self.connections.lock().unwrap().drain(..) {
                let _ = connection.shutdown(std::net::Shutdown::Both);
            }
        }
    }

    fn serve_mock(
        stream: TcpStream,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
        handler: Arc<Handler>,
    ) {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        let mut writer = stream.try_clone().expect("clone stream");
        let mut reader = BufReader::new(stream);
        loop {
            let mut request_line = String::new();
            match reader.read_line(&mut request_line) {
                Ok(0) => return,
                Ok(_) => {}
                Err(_) => return,
            }
            let mut parts = request_line.split_whitespace();
            let method = parts.next().unwrap_or_default().to_string();
            let path = parts.next().unwrap_or_default().to_string();
            if method.is_empty() {
                return;
            }
            let mut content_length = 0usize;
            loop {
                let mut header = String::new();
                match reader.read_line(&mut header) {
                    Ok(0) => return,
                    Ok(_) => {}
                    Err(_) => return,
                }
                let header = header.trim_end();
                if header.is_empty() {
                    break;
                }
                if let Some((name, value)) = header.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        content_length = value.trim().parse().unwrap_or(0);
                    }
                }
            }
            let mut body = vec![0u8; content_length];
            if content_length > 0 && reader.read_exact(&mut body).is_err() {
                return;
            }
            let (status, headers, response_body) = handler(&method, &path, &body);
            requests
                .lock()
                .unwrap()
                .push(RecordedRequest { path, body });
            let mut response = format!("HTTP/1.1 {status} OK\r\n").into_bytes();
            for (name, value) in headers {
                response.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
            }
            response.extend_from_slice(
                format!("Content-Length: {}\r\n\r\n", response_body.len()).as_bytes(),
            );
            response.extend_from_slice(&response_body);
            if writer.write_all(&response).is_err() || writer.flush().is_err() {
                return;
            }
        }
    }

    fn repo_info_body() -> wire::RepoInfoBody {
        wire::RepoInfoBody {
            protocol_major: wire::PROTOCOL_MAJOR,
            protocol_minor: wire::PROTOCOL_MINOR,
            tandem_version: "test".to_string(),
            backend_name: wire::BACKEND_NAME.to_string(),
            op_store_name: wire::OP_STORE_NAME.to_string(),
            commit_id_length: 20,
            change_id_length: 16,
            root_commit_id: to_hex(&[0u8; 20]),
            root_change_id: to_hex(&[0u8; 16]),
            empty_tree_id: to_hex(&[1u8; 20]),
            root_operation_id: to_hex(&[0u8; 64]),
            capabilities: Vec::new(),
        }
    }

    #[test]
    fn checkout_ephemeral_writes_files_symlinks_and_reuses_the_cache() {
        let commit_hex = "11".repeat(20);
        let change_hex = "22".repeat(16);
        let tree_hex = "33".repeat(20);
        let file_bytes = vec![0x11; 20];
        let symlink_bytes = vec![0x22; 20];
        let file_hex = to_hex(&file_bytes);
        let symlink_hex = to_hex(&symlink_bytes);

        let tree = TreeListResponse {
            commit_id: commit_hex.clone(),
            change_id: change_hex.clone(),
            tree_id: tree_hex.clone(),
            entries: vec![
                TreeEntry {
                    path: "src/hello.txt".to_string(),
                    kind: TreeEntryKind::File,
                    id: Some(file_hex.clone()),
                    executable: false,
                    conflict: false,
                },
                TreeEntry {
                    path: "bin/run.sh".to_string(),
                    kind: TreeEntryKind::File,
                    id: Some(file_hex.clone()),
                    executable: true,
                    conflict: false,
                },
                TreeEntry {
                    path: "link".to_string(),
                    kind: TreeEntryKind::Symlink,
                    id: Some(symlink_hex.clone()),
                    executable: false,
                    conflict: false,
                },
            ],
        };

        let handler_commit = commit_hex.clone();
        let handler_tree = tree_hex.clone();
        let handler_file_hex = file_hex.clone();
        let handler_symlink_hex = symlink_hex.clone();
        let handler_file_bytes = file_bytes.clone();
        let handler_symlink_bytes = symlink_bytes.clone();
        let server = MockServer::start(move |method, path, body| {
            if method == "GET" && path == "/api/info" {
                return (
                    200,
                    vec![("Content-Type".to_string(), "application/json".to_string())],
                    serde_json::to_vec(&repo_info_body()).unwrap(),
                );
            }
            if method == "GET" && path.starts_with("/api/tree?") {
                return (
                    200,
                    vec![("Content-Type".to_string(), "application/json".to_string())],
                    serde_json::to_vec(&tree).unwrap(),
                );
            }
            if method == "POST" && path == "/api/trees:prefetch" {
                let request: PrefetchTreeRequest =
                    serde_json::from_slice(body).expect("decode prefetch request");
                let already_have_all = request.have_ids.iter().any(|id| id == &handler_file_hex)
                    && request.have_ids.iter().any(|id| id == &handler_symlink_hex);
                let items = if already_have_all {
                    Vec::new()
                } else {
                    vec![
                        FetchObjectItem {
                            kind: wire::KIND_FILE,
                            id: handler_file_bytes.clone(),
                            data: Some(b"hello\n".to_vec()),
                        },
                        FetchObjectItem {
                            kind: wire::KIND_SYMLINK,
                            id: handler_symlink_bytes.clone(),
                            data: Some(b"src/hello.txt".to_vec()),
                        },
                    ]
                };
                return (
                    200,
                    vec![
                        (wire::HEADER_COMMIT_ID.to_string(), handler_commit.clone()),
                        (wire::HEADER_TREE_ID.to_string(), handler_tree.clone()),
                    ],
                    wire::encode_fetch_response(&items),
                );
            }
            (
                404,
                vec![("Content-Type".to_string(), "application/json".to_string())],
                br#"{"error":"not found"}"#.to_vec(),
            )
        });

        let tmp = tempfile::tempdir().expect("temp dir");
        let cache = Arc::new(DiskCache::open(tmp.path().join("cache")));
        let client = TandemClient::connect_with_cache(&server.addr, &[], Some(cache), None)
            .expect("connect");

        let first_dest = tmp.path().join("first");
        let first = checkout_ephemeral_with_client(&client, &first_dest, "main", &[], false)
            .expect("first checkout");
        assert_eq!(first.change_id, change_hex);
        assert_eq!(first.commit_id, commit_hex);
        assert_eq!(first.files_written, 2);
        assert_eq!(first.symlinks_written, 1);
        assert_eq!(first.objects_fetched, 2);
        assert_eq!(
            fs::read(first_dest.join("src/hello.txt")).unwrap(),
            b"hello\n"
        );
        assert_eq!(fs::read(first_dest.join("bin/run.sh")).unwrap(), b"hello\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert!(
                first_dest
                    .join("bin/run.sh")
                    .metadata()
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o111
                    != 0
            );
            assert_eq!(
                fs::read_link(first_dest.join("link")).unwrap(),
                PathBuf::from("src/hello.txt")
            );
        }
        assert!(
            !first_dest.join(".jj").exists(),
            "ephemeral checkout must not create .jj"
        );

        let second_dest = tmp.path().join("second");
        #[cfg(unix)]
        let outside = tmp.path().join("outside");
        #[cfg(unix)]
        {
            fs::create_dir_all(second_dest.join("src")).unwrap();
            fs::write(&outside, b"preserve me").unwrap();
            std::os::unix::fs::symlink(&outside, second_dest.join("src/hello.txt")).unwrap();
        }
        let second = checkout_ephemeral_with_client(&client, &second_dest, "main", &[], false)
            .expect("second checkout");
        #[cfg(unix)]
        assert_eq!(fs::read(outside).unwrap(), b"preserve me");
        assert_eq!(second.files_written, 2);
        assert_eq!(second.symlinks_written, 1);
        assert_eq!(second.objects_fetched, 0);
        assert_eq!(
            fs::read(second_dest.join("src/hello.txt")).unwrap(),
            b"hello\n"
        );

        let requests = server.requests.lock().unwrap();
        let prefetches: Vec<&RecordedRequest> = requests
            .iter()
            .filter(|request| request.path == "/api/trees:prefetch")
            .collect();
        assert_eq!(prefetches.len(), 2);
        let second_request: PrefetchTreeRequest =
            serde_json::from_slice(&prefetches[1].body).unwrap();
        assert!(second_request.have_ids.contains(&file_hex));
        assert!(second_request.have_ids.contains(&symlink_hex));
    }

    #[test]
    fn checkout_ephemeral_rejects_invalid_sparse_paths_before_connecting() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("dest");
        for bad in ["", "..", "../escape", "/abs/path"] {
            let error = checkout_ephemeral("127.0.0.1:1", &dest, "main", &[bad.to_string()], false)
                .expect_err(bad);
            assert!(
                format!("{error:#}").contains("invalid sparse path"),
                "{error:#}"
            );
            assert!(!dest.exists());
        }
    }

    #[test]
    fn checkout_ephemeral_refuses_conflicts_unless_allowed() {
        let tree = TreeListResponse {
            commit_id: "44".repeat(20),
            change_id: "55".repeat(16),
            tree_id: "66".repeat(20),
            entries: vec![TreeEntry {
                path: "src/conflicted.rs".to_string(),
                kind: TreeEntryKind::Conflict,
                id: None,
                executable: false,
                conflict: true,
            }],
        };
        let server = MockServer::start(move |method, path, _body| {
            if method == "GET" && path == "/api/info" {
                return (
                    200,
                    vec![("Content-Type".to_string(), "application/json".to_string())],
                    serde_json::to_vec(&repo_info_body()).unwrap(),
                );
            }
            if method == "GET" && path.starts_with("/api/tree?") {
                return (
                    200,
                    vec![("Content-Type".to_string(), "application/json".to_string())],
                    serde_json::to_vec(&tree).unwrap(),
                );
            }
            (
                404,
                vec![("Content-Type".to_string(), "application/json".to_string())],
                br#"{"error":"not found"}"#.to_vec(),
            )
        });
        let client = TandemClient::connect_with_cache(&server.addr, &[], None, None).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("dest");
        let error = checkout_ephemeral_with_client(&client, &dest, "main", &[], false)
            .expect_err("conflict must fail");
        let message = format!("{error:#}");
        assert!(message.contains("conflicted"), "{message}");
        assert!(message.contains("src/conflicted.rs"), "{message}");
        assert!(!dest.exists(), "refused checkout must not create files");
    }
}
