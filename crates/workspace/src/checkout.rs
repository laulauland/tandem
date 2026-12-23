//! Ephemeral, read-only checkouts materialized straight from a Tandem server.
//!
//! This is for CI and one-shot inspection: no `.jj` repository is created, and
//! files are written from the server's tree query plus a batch transfer of their content.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use jj_lib::repo_path::RepoPathBuf;
use jj_tandem_client::TandemClient;
use jj_tandem_protocol::forge::{TreeEntry, TreeEntryKind};
use jj_tandem_protocol::hex::from_hex;
use jj_tandem_protocol::object_stream::{ObjectKey, ObjectKind};

use crate::prefetch::log_transfer;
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

    fs::create_dir_all(dest_dir)
        .with_context(|| format!("cannot create checkout directory {}", dest_dir.display()))?;

    let mut summary = CheckoutSummary {
        change_id: tree.change_id,
        commit_id: tree.commit_id.clone(),
        files_written: 0,
        symlinks_written: 0,
        objects_fetched: 0,
    };

    // Symlinks come last, so that none of them is ever part of the path of a
    // file that is still to be written.
    let (files, others): (Vec<_>, Vec<_>) = tree
        .entries
        .iter()
        .partition(|entry| matches!(entry.kind, TreeEntryKind::File));
    let (symlinks, conflicts): (Vec<_>, Vec<_>) = others
        .into_iter()
        .partition(|entry| matches!(entry.kind, TreeEntryKind::Symlink));

    summary.objects_fetched +=
        for_each_content(client, ObjectKind::File, &files, |entry, data| {
            let path = prepare_destination(dest_dir, &entry.path)?;
            write_file(&path, data, entry.executable)?;
            summary.files_written += 1;
            Ok(())
        })?;
    for entry in conflicts {
        let path = prepare_destination(dest_dir, &entry.path)?;
        match client.forge_read_file(&tree.commit_id, &entry.path) {
            Ok((_commit_id, _file_id, executable, bytes)) => {
                write_file(&path, &bytes, executable)?;
            }
            Err(_) => {
                let marker = format!("<<<<<<< conflict\n{}\n>>>>>>> conflict\n", entry.path);
                write_file(&path, marker.as_bytes(), false)?;
            }
        }
        summary.files_written += 1;
    }
    summary.objects_fetched +=
        for_each_content(client, ObjectKind::Symlink, &symlinks, |entry, data| {
            let target = std::str::from_utf8(data).with_context(|| {
                format!("symlink entry `{}` target is not valid UTF-8", entry.path)
            })?;
            let path = prepare_destination(dest_dir, &entry.path)?;
            write_symlink(target, &path)
                .with_context(|| format!("cannot create symlink {}", path.display()))?;
            summary.symlinks_written += 1;
            Ok(())
        })?;

    Ok(summary)
}

/// Pass the content of each entry to `write`, and return how many objects came
/// from the server. Only one object is in memory at a time.
///
/// `write` runs as content arrives, not in the order of `entries`.
fn for_each_content(
    client: &TandemClient,
    kind: ObjectKind,
    entries: &[&TreeEntry],
    mut write: impl FnMut(&TreeEntry, &[u8]) -> Result<()>,
) -> Result<usize> {
    // One object can be the content of many paths.
    let mut wanted: BTreeMap<ObjectKey, Vec<&TreeEntry>> = BTreeMap::new();
    for entry in entries {
        let id = entry
            .id
            .as_deref()
            .ok_or_else(|| anyhow!("tree entry `{}` has no object id", entry.path))?;
        let id = from_hex(id)
            .with_context(|| format!("decode object id `{id}`"))?
            .try_into()
            .map_err(|_| anyhow!("object id `{id}` is not a SHA-1 id"))?;
        wanted
            .entry(ObjectKey { kind, id })
            .or_default()
            .push(entry);
    }
    let mut write_all = |entries: Vec<&TreeEntry>, data: &[u8]| -> Result<()> {
        entries.into_iter().try_for_each(|entry| write(entry, data))
    };

    let mut missing = BTreeMap::new();
    for (key, entries) in wanted {
        match client.get_cached_object(kind.wire_kind(), &key.id) {
            Some(data) => write_all(entries, &data)?,
            None => {
                missing.insert(key, entries);
            }
        }
    }
    if missing.is_empty() {
        return Ok(0);
    }

    let mut fetched = 0;
    let mut write_error = None;
    let keys: Vec<ObjectKey> = missing.keys().copied().collect();
    let transfer = client.fetch_leaves(keys, |key, data| {
        let entries = missing.remove(&key).unwrap_or_default();
        fetched += 1;
        write_all(entries, &data).map_err(|error| {
            write_error = Some(error);
            anyhow!("cannot write the checkout")
        })
    });
    if let Some(error) = write_error {
        return Err(error);
    }
    log_transfer(transfer);
    for (key, entries) in missing {
        let data = client.get_object(kind.wire_kind(), &key.id)?;
        fetched += 1;
        write_all(entries, &data)?;
    }
    Ok(fetched)
}

/// Where an entry goes, with its directory in place.
fn prepare_destination(dest_dir: &Path, entry_path: &str) -> Result<PathBuf> {
    let path = entry_destination(dest_dir, entry_path)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create directory {}", parent.display()))?;
    }
    Ok(path)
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

    use std::sync::{Arc, Mutex};

    use jj_lib::object_id::ObjectId as _;
    use jj_tandem_client::cache::DiskCache;
    use jj_tandem_protocol::forge::{TreeEntry, TreeEntryKind, TreeListResponse};
    use jj_tandem_protocol::hex::to_hex;
    use jj_tandem_protocol::object_stream::{self, Answer};

    use crate::mock_server::{repo_info, MockServer, Reply};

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

    const HELLO: &[u8] = b"hello\n";
    const LINK_TARGET: &[u8] = b"src/hello.txt";

    fn blob_key(kind: ObjectKind, data: &[u8]) -> ObjectKey {
        let id = jj_tandem_jj::ids::git_file(data).unwrap();
        ObjectKey {
            kind,
            id: id.as_bytes().try_into().unwrap(),
        }
    }

    fn entry(path: &str, key: ObjectKey, executable: bool) -> TreeEntry {
        TreeEntry {
            path: path.to_string(),
            kind: match key.kind {
                ObjectKind::Symlink => TreeEntryKind::Symlink,
                _ => TreeEntryKind::File,
            },
            id: Some(to_hex(&key.id)),
            executable,
            conflict: false,
        }
    }

    /// Two paths with one content, and a symlink.
    fn small_tree() -> TreeListResponse {
        let hello = blob_key(ObjectKind::File, HELLO);
        TreeListResponse {
            commit_id: "11".repeat(20),
            change_id: "22".repeat(16),
            tree_id: "33".repeat(20),
            entries: vec![
                entry("src/hello.txt", hello, false),
                entry("link", blob_key(ObjectKind::Symlink, LINK_TARGET), false),
                entry("bin/run.sh", hello, true),
            ],
        }
    }

    struct TreeServer {
        http: MockServer,
        paths: Arc<Mutex<Vec<String>>>,
    }

    /// Serves `tree`. `transfer` answers a batch request.
    fn serve(
        tree: TreeListResponse,
        transfer: impl Fn(&[ObjectKey]) -> (u16, Vec<u8>) + Send + Sync + 'static,
    ) -> TreeServer {
        let paths = Arc::new(Mutex::new(Vec::new()));
        let seen = paths.clone();
        let http = MockServer::start(move |request| {
            seen.lock().unwrap().push(request.path.clone());
            let blob =
                |key: ObjectKey| format!("/api/objects/{}/{}", key.kind.name(), to_hex(&key.id));
            match (request.method.as_str(), request.path.as_str()) {
                ("GET", "/api/info") => Reply::json(&repo_info(&["objectStream"])),
                ("GET", path) if path.starts_with("/api/tree?") => Reply::json(&tree),
                ("POST", "/api/objects:stream") => {
                    let keys =
                        object_stream::decode_request(&request.body).expect("decode the request");
                    let (status, body) = transfer(&keys);
                    Reply::new(status, body)
                }
                ("GET", path) if path == blob(blob_key(ObjectKind::File, HELLO)) => {
                    Reply::new(200, HELLO.to_vec())
                }
                ("GET", path) if path == blob(blob_key(ObjectKind::Symlink, LINK_TARGET)) => {
                    Reply::new(200, LINK_TARGET.to_vec())
                }
                _ => Reply::new(404, br#"{"error":"not found"}"#.to_vec()),
            }
        });
        TreeServer { http, paths }
    }

    fn answer_all(keys: &[ObjectKey]) -> (u16, Vec<u8>) {
        let mut out = Vec::new();
        object_stream::push_header(&mut out);
        for key in keys {
            let data = match key.kind {
                ObjectKind::File => HELLO,
                _ => LINK_TARGET,
            };
            assert_eq!(*key, blob_key(key.kind, data));
            object_stream::push_answer(&mut out, &Answer::Found(data.to_vec()));
        }
        object_stream::push_end(&mut out, keys.len());
        (200, out)
    }

    fn count(server: &TreeServer, prefix: &str) -> usize {
        let paths = server.paths.lock().unwrap();
        paths.iter().filter(|path| path.starts_with(prefix)).count()
    }

    fn assert_small_tree(dest: &Path) {
        assert_eq!(fs::read(dest.join("src/hello.txt")).unwrap(), HELLO);
        assert_eq!(fs::read(dest.join("bin/run.sh")).unwrap(), HELLO);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let executable =
                |path: &str| dest.join(path).metadata().unwrap().permissions().mode() & 0o111 != 0;
            assert!(executable("bin/run.sh"));
            assert!(!executable("src/hello.txt"));
            assert_eq!(
                fs::read_link(dest.join("link")).unwrap(),
                PathBuf::from("src/hello.txt")
            );
        }
        assert!(
            !dest.join(".jj").exists(),
            "ephemeral checkout must not create .jj"
        );
    }

    #[test]
    fn checkout_ephemeral_writes_files_symlinks_and_reuses_the_cache() {
        let server = serve(small_tree(), answer_all);
        let tmp = tempfile::tempdir().expect("temp dir");
        let cache = Arc::new(DiskCache::open(tmp.path().join("cache")));
        let client = TandemClient::connect_with_cache(&server.http.addr, &[], Some(cache), None)
            .expect("connect");

        let first_dest = tmp.path().join("first");
        let first = checkout_ephemeral_with_client(&client, &first_dest, "main", &[], false)
            .expect("first checkout");
        assert_eq!(
            first,
            CheckoutSummary {
                change_id: "22".repeat(16),
                commit_id: "11".repeat(20),
                files_written: 2,
                symlinks_written: 1,
                objects_fetched: 2,
            }
        );
        assert_small_tree(&first_dest);
        assert_eq!(count(&server, "/api/objects:stream"), 2);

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
        assert_eq!(
            second,
            CheckoutSummary {
                objects_fetched: 0,
                ..first
            }
        );
        assert_small_tree(&second_dest);
        assert_eq!(
            count(&server, "/api/objects"),
            2,
            "the second checkout must ask for no object"
        );
    }

    #[test]
    fn checkout_ephemeral_works_without_a_cache() {
        let server = serve(small_tree(), answer_all);
        let tmp = tempfile::tempdir().unwrap();
        let client = TandemClient::connect_with_cache(&server.http.addr, &[], None, None).unwrap();
        let dest = tmp.path().join("dest");
        let summary = checkout_ephemeral_with_client(&client, &dest, "main", &[], false).unwrap();
        assert_eq!(summary.objects_fetched, 2);
        assert_small_tree(&dest);
        assert_eq!(count(&server, "/api/objects/"), 0);
    }

    #[test]
    fn checkout_ephemeral_reads_single_objects_when_the_transfer_fails() {
        let server = serve(small_tree(), |_| (400, Vec::new()));
        let tmp = tempfile::tempdir().unwrap();
        let client = TandemClient::connect_with_cache(&server.http.addr, &[], None, None).unwrap();
        let dest = tmp.path().join("dest");
        let summary = checkout_ephemeral_with_client(&client, &dest, "main", &[], false).unwrap();
        assert_eq!(summary.objects_fetched, 2);
        assert_small_tree(&dest);
        assert_eq!(count(&server, "/api/objects/"), 2);
    }

    #[test]
    fn a_checkout_that_cannot_write_fails_and_asks_for_nothing_more() {
        let server = serve(small_tree(), answer_all);
        let tmp = tempfile::tempdir().unwrap();
        let client = TandemClient::connect_with_cache(&server.http.addr, &[], None, None).unwrap();
        let dest = tmp.path().join("dest");
        fs::create_dir(&dest).unwrap();
        fs::write(dest.join("src"), b"a file where a directory must go").unwrap();
        let error = checkout_ephemeral_with_client(&client, &dest, "main", &[], false).unwrap_err();
        assert!(format!("{error:#}").contains("src"), "{error:#}");
        assert_eq!(count(&server, "/api/objects"), 1);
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
                conflict: false,
            }],
        };
        let server = serve(tree, answer_all);
        let client = TandemClient::connect_with_cache(&server.http.addr, &[], None, None).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("dest");
        let error = checkout_ephemeral_with_client(&client, &dest, "main", &[], false)
            .expect_err("conflict must fail");
        let message = format!("{error:#}");
        assert!(message.contains("conflicted"), "{message}");
        assert!(message.contains("src/conflicted.rs"), "{message}");
        assert!(!dest.exists(), "refused checkout must not create files");

        let summary = checkout_ephemeral_with_client(&client, &dest, "main", &[], true).unwrap();
        assert_eq!(summary.files_written, 1);
        assert_eq!(
            fs::read(dest.join("src/conflicted.rs")).unwrap(),
            b"<<<<<<< conflict\nsrc/conflicted.rs\n>>>>>>> conflict\n"
        );
    }
}
