use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use base64::Engine as _;
use jj_tandem_protocol::forge::SnapshotResponse;
use jj_tandem_storage::CACHE_MARK;
use proptest::prelude::*;
use tower::ServiceExt as _;

use super::*;
use crate::forge::{self, ForgeServer};
use crate::{AuthMode, Server};

struct Running {
    forge: Arc<ForgeServer>,
    router: Router,
}

/// The storage name of the one repository, see `CatalogRepo::storage`.
fn storage_of(root: &Path) -> String {
    let mut names = entries(&root.join("bucket/repos")).map(|entry| entry.file_name());
    let name = names.next().unwrap().into_string().unwrap();
    assert!(names.next().is_none());
    name
}

fn cache_of(root: &Path) -> PathBuf {
    root.join("host/repos").join(storage_of(root))
}

fn start(root: &Path) -> Running {
    let bucket = root.join("bucket").to_string_lossy().into_owned();
    let forge = ForgeServer::new(root.join("host"), bucket, AuthMode::None).unwrap();
    let forge = Arc::new(forge);
    Running {
        router: forge::router(forge.clone()),
        forge,
    }
}

const API: &str = "/repos/app/api";

impl Running {
    async fn send(&self, method: Method, uri: &str, body: &str) -> (StatusCode, Vec<u8>) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await;
        (status, bytes.unwrap().to_vec())
    }

    async fn create(&self) {
        let (status, _) = self
            .send(Method::POST, "/api/repos", r#"{"name":"app"}"#)
            .await;
        assert_eq!(status, StatusCode::CREATED);
    }

    /// Save a file, land it, and note what the server said.
    async fn work(&self, serial: usize, told: &mut Told) {
        let bytes = format!("{serial}\0\u{ff}").repeat(serial + 1).into_bytes();
        let path = format!("dir/{serial}");
        let body = serde_json::json!({"changes": [{
            "path": path,
            "action": "upsert",
            "contentBase64": base64::engine::general_purpose::STANDARD.encode(&bytes),
        }]});
        let uri = format!("{}/workspaces/w{serial}/snapshot", API);
        let (status, answer) = self.send(Method::POST, &uri, &body.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{answer:?}");
        let saved: SnapshotResponse = serde_json::from_slice(&answer).unwrap();
        told.files
            .insert((saved.commit_id.clone(), path.clone()), bytes.clone());
        if serial % 3 != 2 {
            self.land(path, bytes, &saved.commit_id, told).await;
        }
        told.state = self.state().await;
    }

    async fn land(&self, path: String, bytes: Vec<u8>, commit: &str, told: &mut Told) {
        let body = serde_json::json!({"source": commit, "targetBookmark": "main"});
        let uri = format!("{}/land", API);
        let (status, answer) = self.send(Method::POST, &uri, &body.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{answer:?}");
        told.landed.insert(path, bytes);
    }

    async fn read(&self, revision: &str, path: &str) -> (StatusCode, Vec<u8>) {
        let uri = format!("{}/files/{path}?rev={revision}", API);
        self.send(Method::GET, &uri, "").await
    }

    /// The first thing that is not as the clients were told.
    async fn wrong(&self, told: &Told) -> Option<String> {
        for ((commit, path), bytes) in &told.files {
            let answer = self.read(commit, path).await;
            if answer != (StatusCode::OK, bytes.clone()) {
                return Some(format!("{path} of {commit}: {answer:?}"));
            }
        }
        for (path, bytes) in &told.landed {
            let answer = self.read("main", path).await;
            if answer != (StatusCode::OK, bytes.clone()) {
                return Some(format!("{path} of main: {answer:?}"));
            }
        }
        let state = self.state().await;
        (state != told.state).then(|| format!("{state:?}, not {:?}", told.state))
    }

    /// The operation heads and the bookmarks.
    async fn state(&self) -> Vec<String> {
        let mut state = Vec::new();
        for what in ["heads", "bookmarks"] {
            let uri = format!("{}/{what}", API);
            let (status, body) = self.send(Method::GET, &uri, "").await;
            assert_eq!(status, StatusCode::OK);
            state.push(String::from_utf8(body).unwrap());
        }
        state
    }

    fn old_caches(&self) -> usize {
        self.forge.sample(true).damaged_caches
    }

    fn untrusted(&self) -> String {
        let page = self.forge.metrics().render(Default::default());
        let line = page
            .lines()
            .find(|line| line.starts_with("tandem_untrusted_caches_total"));
        line.unwrap().to_string()
    }
}

/// What the clients know.
#[derive(Default)]
struct Told {
    files: BTreeMap<(String, String), Vec<u8>>,
    landed: BTreeMap<String, Vec<u8>>,
    state: Vec<String>,
}

fn files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut open = vec![root.to_path_buf()];
    while let Some(directory) = open.pop() {
        for entry in entries(&directory) {
            let path = entry.path();
            if path.is_dir() {
                open.push(path);
            } else {
                let name = path.strip_prefix(root).unwrap().to_path_buf();
                found.insert(name, fs::read(path).unwrap());
            }
        }
    }
    found
}

/// The power fails: each file of the cache, which nobody synced, can be as it
/// is, as it was at an earlier time, cut, zeroed or gone. The bucket and the
/// mark are synced. The next server is a new process on a new boot.
fn lose_power(
    cache: &Path,
    earlier: &BTreeMap<PathBuf, Vec<u8>>,
    chance: &mut dyn FnMut(usize) -> usize,
) {
    // Many bad files are easy to notice, one is not.
    let files_for_a_loss = [8, 40, 200][chance(3)];
    let mut names = files(cache);
    names.extend(
        earlier
            .iter()
            .map(|(name, bytes)| (name.clone(), bytes.clone())),
    );
    for (name, before) in names {
        if name == Path::new(CACHE_MARK) {
            continue;
        }
        let path = cache.join(&name);
        let now = fs::read(&path).ok();
        let left = match (chance(files_for_a_loss), &now) {
            (0, _) => None,
            (1, Some(now)) => Some(now[..chance(now.len() + 1)].to_vec()),
            (2, Some(now)) => Some(vec![0; now.len()]),
            (3, _) => Some(before),
            _ => continue,
        };
        let _ = fs::remove_file(&path);
        if let Some(bytes) = left {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, bytes).unwrap();
        }
    }
}

/// The mark, as a process of an earlier boot left it.
fn restart_system(cache: &Path) {
    let path = cache.join(CACHE_MARK);
    let mut mark: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    if !mark["writer"].is_null() {
        mark["writer"]["session"] = "earlier".into();
        mark["writer"]["boot"] = "earlier".into();
    }
    fs::write(&path, mark.to_string()).unwrap();
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

fn chance(mut state: u64) -> impl FnMut(usize) -> usize {
    move |n| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) as usize % n
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn a_power_loss_changes_nothing_that_a_client_was_told(
        rounds in prop::collection::vec((1_usize..4, 0_usize..4, any::<u64>()), 1..3),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let mut told = Told::default();
        let mut serial = 0;
        for (crashes, (before, after, seed)) in rounds.into_iter().enumerate() {
            let runtime = runtime();
            let earlier = runtime.block_on(async {
                let server = start(dir.path());
                if crashes == 0 {
                    server.create().await;
                } else {
                    assert_eq!(server.wrong(&told).await, None);
                    assert!(server.untrusted().ends_with(" 1"), "{}", server.untrusted());
                }
                for _ in 0..before {
                    server.work(serial, &mut told).await;
                    serial += 1;
                }
                let earlier = files(&cache_of(dir.path()));
                for _ in 0..after {
                    server.work(serial, &mut told).await;
                    serial += 1;
                }
                earlier
            });
            drop(runtime);
            let cache = cache_of(dir.path());
            lose_power(&cache, &earlier, &mut chance(seed));
            restart_system(&cache);
        }
        runtime().block_on(async {
            let server = start(dir.path());
            assert_eq!(server.wrong(&told).await, None);
            assert!(server.untrusted().ends_with(" 1"), "{}", server.untrusted());
            // It takes new work, and the old caches use no space.
            server.work(serial, &mut told).await;
            assert_eq!(server.wrong(&told).await, None);
            assert_eq!(start(dir.path()).old_caches(), 0);
        });
    }
}

/// Shows that the test above can fail: without the mark, a server takes some of
/// the same damage for a good cache, and its clients get errors.
#[test]
fn the_simulated_damage_is_real() {
    let hurts = |seed| {
        let dir = tempfile::tempdir().unwrap();
        let mut told = Told::default();
        runtime().block_on(async {
            let server = start(dir.path());
            server.create().await;
            let cache = cache_of(dir.path());
            server.work(0, &mut told).await;
            let earlier = files(&cache);
            server.work(1, &mut told).await;
            drop(server);
            lose_power(&cache, &earlier, &mut chance(seed));
            let server = start(dir.path());
            server.wrong(&told).await.is_some()
        })
    };
    // Approximately one of 25 does.
    assert!((0..500).any(hurts));
}

/// After a clean stop, or a hard one on the same boot, the cache stays.
#[cfg(target_os = "linux")]
#[test]
fn a_restart_without_a_power_loss_keeps_the_cache() {
    let dir = tempfile::tempdir().unwrap();
    let mut told = Told::default();
    let mut run = |serial| {
        runtime().block_on(async {
            let server = start(dir.path());
            match serial {
                0 => server.create().await,
                _ => assert_eq!(server.wrong(&told).await, None),
            }
            server.work(serial, &mut told).await;
            assert!(server.untrusted().ends_with(" 0"));
        });
    };
    run(0);
    let cache = cache_of(dir.path());
    let witness = cache.join(".jj/witness");
    let repair = Arc::<tokio::sync::Mutex<String>>::default();
    let stop = || {
        let stopped = crate::StoppedServer {
            cache_root: dir.path().join("host"),
            repair: repair.clone(),
        };
        stopped.note_clean_stop();
        !fs::read_to_string(cache.join(CACHE_MARK))
            .unwrap()
            .contains("session")
    };
    fs::write(&witness, b"").unwrap();
    // A repair can still write.
    let running = repair.try_lock().unwrap();
    assert!(!stop());
    drop(running);
    assert!(stop());
    restart_system(&cache);
    run(1);
    assert!(witness.exists());

    // Killed: only the process is another one.
    let mark = fs::read_to_string(cache.join(CACHE_MARK)).unwrap();
    let session = mark.split('"').nth(5).unwrap();
    assert!(
        session.starts_with(&std::process::id().to_string()),
        "{mark}"
    );
    fs::write(cache.join(CACHE_MARK), mark.replace(session, "killed")).unwrap();
    run(2);
    assert!(witness.exists());
}

/// The bucket cannot answer when the server finds an untrusted cache: the cache
/// moves once, and the server deletes it only when it has a new one.
#[tokio::test]
async fn an_untrusted_cache_waits_for_the_bucket() {
    let dir = tempfile::tempdir().unwrap();
    let mut told = Told::default();
    let server = start(dir.path());
    server.create().await;
    server.work(0, &mut told).await;
    let cache = cache_of(dir.path());
    let replaced = dir
        .path()
        .join("host/replaced")
        .join(storage_of(dir.path()));
    assert_eq!(server.forge.evict_idle(), 1);
    fs::write(cache.join(".jj/witness"), b"").unwrap();
    restart_system(&cache);

    break_bucket(dir.path());
    for _ in 0..3 {
        let (status, _) = server.send(Method::GET, &format!("{API}/heads"), "").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(replaced.join(".jj/witness").exists());
        assert_eq!(server.old_caches(), 0);
        assert!(server.untrusted().ends_with(" 1"), "{}", server.untrusted());
    }
    mend_bucket(dir.path());
    assert_eq!(server.wrong(&told).await, None);
    assert!(!cache.join(".jj/witness").exists());
    assert!(!replaced.exists());
    assert!(server.untrusted().ends_with(" 1"), "{}", server.untrusted());
}

fn index_of(root: &Path) -> PathBuf {
    let storage = storage_of(root);
    root.join("bucket/repos")
        .join(storage)
        .join("index/heads.json")
}

/// The bucket gives an error for the index until [`mend_bucket`].
fn break_bucket(root: &Path) {
    let index = index_of(root);
    fs::rename(&index, root.join("index")).unwrap();
    fs::create_dir(&index).unwrap();
}

fn mend_bucket(root: &Path) {
    let index = index_of(root);
    fs::remove_dir(&index).unwrap();
    fs::rename(root.join("index"), &index).unwrap();
}

thread_local! {
    /// The changes of directories until this thread is killed.
    static REMAINING: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// Called before each change. A kill in a deletion leaves a part of the
/// directory, without the mark.
pub(super) fn step(deleted: Option<&Path>) {
    match REMAINING.get() {
        Some(0) => {
            REMAINING.set(None);
            for file in [CACHE_MARK, ".jj/repo/store/type"] {
                let _ = deleted.map(|directory| fs::remove_file(directory.join(file)));
            }
            // No message, because this is no failure.
            std::panic::resume_unwind(Box::new("killed"));
        }
        remaining => REMAINING.set(remaining.map(|steps| steps - 1)),
    }
}

fn killed_after<T>(steps: usize, work: impl FnOnce() -> T) -> Option<T> {
    REMAINING.set(Some(steps));
    let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
    REMAINING.set(None);
    done.ok()
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in entries(from) {
        let to = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_dir(&entry.path(), &to);
        } else {
            fs::copy(entry.path(), to).unwrap();
        }
    }
}

/// The server is killed before each step of a rebuild, with and without an
/// answer of the bucket. The next one gives each client what it was told, and
/// a cache that can have the only copy of something is still there.
#[test]
fn a_kill_at_any_step_of_a_rebuild_loses_nothing() {
    let origin = tempfile::tempdir().unwrap();
    let mut told = Told::default();
    runtime().block_on(async {
        let server = start(origin.path());
        server.create().await;
        for serial in 0..3 {
            server.work(serial, &mut told).await;
        }
    });
    let cache = cache_of(origin.path());
    fs::write(cache.join(".jj/witness"), b"only here").unwrap();
    let mark = fs::read_to_string(cache.join(CACHE_MARK)).unwrap();

    let mut kills = 0;
    for why in ["untrusted", "untrusted and old", "damaged"] {
        for bucket_works in [true, false] {
            for steps in 0.. {
                let dir = tempfile::tempdir().unwrap();
                copy_dir(origin.path(), dir.path());
                let cache = cache_of(dir.path());
                match why {
                    "damaged" => fs::write(cache.join(".jj/repo/store/type"), b"bad").unwrap(),
                    _ => {
                        let old = format!("\"inherited\":{}", why != "untrusted");
                        let mark = mark.replace("\"inherited\":false", &old);
                        fs::write(cache.join(CACHE_MARK), mark).unwrap();
                        restart_system(&cache);
                    }
                }
                if !bucket_works {
                    break_bucket(dir.path());
                }
                let forge = start(dir.path()).forge;
                let record = forge.catalog.read().unwrap().repos["app"].clone();
                let ended = killed_after(steps, || forge.open_engine(&record, false).is_ok());
                drop(forge);
                if !bucket_works {
                    mend_bucket(dir.path());
                }

                let place = format!("{why}, bucket: {bucket_works}, killed before {steps}");
                runtime().block_on(async {
                    let server = start(dir.path());
                    assert_eq!(server.wrong(&told).await, None, "{place}");
                });
                let host = dir.path().join("host");
                assert!(
                    !host.join("replaced").join(storage_of(dir.path())).exists(),
                    "{place}"
                );
                let mut places: Vec<_> =
                    entries(&host.join("damaged").join(storage_of(dir.path())))
                        .map(|entry| entry.path())
                        .collect();
                places.push(cache.clone());
                let kept = places
                    .iter()
                    .filter(|cache| cache.join(".jj/witness").exists());
                assert_eq!(kept.count(), usize::from(why != "untrusted"), "{place}");
                // What a kill leaves is never taken for a cache of an old release.
                let mark = fs::read_to_string(cache.join(CACHE_MARK)).unwrap();
                assert!(mark.contains("\"inherited\":false"), "{place}: {mark}");
                match ended {
                    Some(ok) => {
                        assert_eq!(ok, bucket_works, "{place}");
                        break;
                    }
                    None => kills += 1,
                }
            }
        }
    }
    assert!(kills > 12, "{kills}");
}

/// The new cache can be half built when the bucket fails. A kill at any step
/// leaves no half of a cache in a place where the next server would use it.
#[test]
fn a_kill_never_leaves_a_half_cache_in_use() {
    let damaged = || anyhow::anyhow!("damaged");
    let old = || {
        anyhow::Error::from(UntrustedCache {
            reason: "a new mount",
            irreplaceable: true,
        })
    };
    let fill = |cache: &Path, witness: &str| {
        fs::create_dir_all(cache.join(".jj/repo/store")).unwrap();
        for file in [CACHE_MARK, ".jj/repo/store/type", witness] {
            fs::write(cache.join(file), b"").unwrap();
        }
    };
    let is_whole = |cache: &Path| {
        !cache.exists()
            || (cache.join(CACHE_MARK).exists() && cache.join(".jj/repo/store/type").exists())
    };
    let check = |work: &dyn Fn(&Caches)| {
        for steps in 0.. {
            let dir = tempfile::tempdir().unwrap();
            let caches = Caches::of("app", dir.path());
            fill(&caches.current, "old");
            let ended = killed_after(steps, || work(&caches)).is_some();
            assert!(is_whole(&caches.current), "killed before {steps}");
            if ended {
                return (dir, caches);
            }
        }
        unreachable!()
    };
    let fail = |caches: &Caches, error| {
        let failed = caches.rebuild::<()>("app", error, || {
            fill(&caches.current, "new");
            anyhow::bail!("the bucket does not answer")
        });
        assert!(failed.is_err());
    };

    let (_dir, caches) = check(&|caches| caches.delete_current().unwrap());
    assert!(!caches.current.exists());
    let (_dir, caches) = check(&|caches| fail(caches, damaged()));
    assert!(caches.current.join("old").exists());

    // An untrusted cache does not come back, and each old one is kept.
    let (_dir, caches) = check(&|caches| {
        fail(caches, old());
        fail(caches, old());
    });
    assert!(caches.current.join("new").exists());
    assert!(caches.damaged.join("1/old").exists());
    assert!(caches.damaged.join("2/new").exists());
}

/// A container that is killed in each cold open, for example by its liveness
/// check. None of these caches is the only copy of anything.
#[test]
fn a_restart_loop_does_not_fill_the_disk() {
    let dir = tempfile::tempdir().unwrap();
    let caches = Caches::of("app", dir.path());
    for _ in 0..5 {
        fs::create_dir_all(caches.current.join(".jj")).unwrap();
        let error = UntrustedCache {
            reason: "a new mount",
            irreplaceable: false,
        };
        let killed = std::panic::catch_unwind(|| {
            caches.rebuild::<()>("app", error.into(), || {
                std::panic::resume_unwind(Box::new("killed"))
            })
        });
        assert!(killed.is_err());
        assert_eq!(entries(dir.path()).count(), 2);
        assert_eq!(entries(&dir.path().join("replaced")).count(), 1);
    }
}

/// The creation of a cache is cut by a power loss: `.git` is there, `.jj` and
/// the note of the unfinished work (which nobody synced) are not.
#[tokio::test]
async fn a_git_directory_alone_does_not_stop_a_cold_open() {
    let dir = tempfile::tempdir().unwrap();
    let mut told = Told::default();
    let server = start(dir.path());
    server.create().await;
    server.work(0, &mut told).await;
    drop(server);
    let cache = cache_of(dir.path());
    restart_system(&cache);
    fs::remove_dir_all(cache.join(".jj")).unwrap();
    fs::write(cache.join(".git/HEAD"), b"").unwrap();
    fs::write(cache.join(".git/config"), b"").unwrap();
    assert_eq!(start(dir.path()).wrong(&told).await, None);
}

/// A host that did not see the deletion still has the caches of the old
/// repository. A new one with the same name uses none of them.
#[tokio::test]
async fn a_new_repository_never_meets_the_caches_of_an_old_one() {
    let dir = tempfile::tempdir().unwrap();
    let mut told = Told::default();
    let server = start(dir.path());
    server.create().await;
    server.work(0, &mut told).await;
    let (storage, cache) = (storage_of(dir.path()), cache_of(dir.path()));
    let saved = dir.path().join("saved");
    copy_dir(&cache, &saved);
    let (status, _) = server
        .send(Method::DELETE, "/api/repos/app?purge=true", "")
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    drop(server);
    let host = dir.path().join("host");
    let old = [
        cache,
        host.join("replaced").join(&storage),
        host.join("damaged").join(&storage).join("1"),
    ];
    for old in &old {
        copy_dir(&saved, old);
    }

    let server = start(dir.path());
    server.create().await;
    let (commit, path) = told.files.keys().next().unwrap();
    assert_ne!(server.read(commit, path).await.0, StatusCode::OK);
    let mut new = Told::default();
    server.work(1, &mut new).await;
    assert_eq!(server.wrong(&new).await, None);
    // The same after a restart on an untrusted cache.
    let storage = server.forge.catalog.read().unwrap().repos["app"]
        .storage()
        .to_string();
    drop(server);
    restart_system(&host.join("repos").join(storage));
    let server = start(dir.path());
    assert_eq!(server.wrong(&new).await, None);
    assert_ne!(server.read(commit, path).await.0, StatusCode::OK);
    for old in &old {
        assert_eq!(files(old), files(&saved), "{old:?}");
    }
}

/// The directory of a server without a forge is also a workspace of its user.
/// The server puts nothing there, and nothing makes it move the work away.
#[test]
fn a_directory_with_a_workspace_is_no_cache() {
    let dir = tempfile::tempdir().unwrap();
    for _ in 0..2 {
        let server = Server::new(dir.path().to_owned(), None, AuthMode::None).unwrap();
        drop(server);
        crate::StoppedServer {
            cache_root: dir.path().to_owned(),
            repair: Arc::default(),
        }
        .note_clean_stop();
        let mut names: Vec<_> = entries(dir.path()).map(|entry| entry.file_name()).collect();
        names.sort();
        assert_eq!(names, [".git", ".jj"]);
    }
}
