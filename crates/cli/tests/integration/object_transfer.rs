//! Clone, checkout and update over the batch transfer, as whole commands.
//!
//! Each test asserts the exact bytes on disk first. The request counts, from
//! the server's own log, then show that the bytes came in batches and not one
//! object at a time.

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::common::client_cache::cache_scopes;
use crate::common::{self, ServerFixture};

type Files = BTreeMap<String, Vec<u8>>;

const BATCH: &str = "streamObjects";
const SINGLE: &str = "getObject";

/// `count` files over a few directories, each with content of its own.
fn small_files(count: usize) -> Files {
    (0..count)
        .map(|n| {
            (
                format!("dir{}/sub{}/file{n}.txt", n % 3, n % 7),
                format!("content of file {n}\n").into_bytes(),
            )
        })
        .collect()
}

fn write_files(dir: &Path, files: &Files) {
    for (path, data) in files {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, data).unwrap();
    }
}

fn read_files(dir: &Path) -> Files {
    let mut files = Files::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(current) = pending.pop() {
        for child in std::fs::read_dir(current).unwrap() {
            let child = child.unwrap();
            let path = child.path();
            if child.file_name() == ".jj" {
                continue;
            } else if child.file_type().unwrap().is_dir() {
                pending.push(path);
            } else {
                let name = path.strip_prefix(dir).unwrap().to_str().unwrap();
                files.insert(name.to_string(), std::fs::read(&path).unwrap());
            }
        }
    }
    files
}

/// Commit files in the server's default workspace, which is where a new clone
/// starts.
fn seed(fx: &ServerFixture, files: &Files) {
    write_files(&fx.repo, files);
    common::assert_ok(&fx.run(&fx.repo, &["new", "-m", "next"]), "seed the server");
}

fn at(cache: &Path) -> [(&str, &str); 1] {
    [("TANDEM_CACHE_DIR", cache.to_str().unwrap())]
}

fn run(fx: &ServerFixture, dir: &Path, args: &[&str], cache: &Path) -> std::process::Output {
    common::run_tandem_in_with_env(dir, args, &at(cache), &fx.home)
}

fn clone(fx: &ServerFixture, name: &str, more: &[&str], cache: &Path) -> PathBuf {
    let dir = fx.dir(name);
    let mut args = vec!["clone", fx.addr.as_str(), ".", "--workspace", name];
    args.extend(more);
    common::assert_ok(&run(fx, &dir, &args, cache), "clone");
    dir
}

/// How many batches and single reads `command` cost.
fn cost<T>(fx: &ServerFixture, command: impl FnOnce() -> T) -> (T, usize, usize) {
    let count = || (fx.rpc_request_count(BATCH), fx.rpc_request_count(SINGLE));
    let before = count();
    let result = command();
    let after = count();
    (result, after.0 - before.0, after.1 - before.1)
}

#[test]
fn a_full_clone_takes_a_batch_per_level_and_a_second_agent_takes_none() {
    let fx = ServerFixture::builder().log_to_file().start();
    let files = small_files(200);
    seed(&fx, &files);
    let cache = fx.path().join("machine-cache");

    let (dir, batches, singles) = cost(&fx, || clone(&fx, "agent-a", &[], &cache));
    assert_eq!(read_files(&dir), files);
    // The root, dirN, dirN/subN, and the files.
    assert_eq!(batches, 4);
    assert!(
        singles < 15,
        "{singles} single reads; only commits need them"
    );

    let (dir, batches, _) = cost(&fx, || clone(&fx, "agent-b", &[], &cache));
    assert_eq!(read_files(&dir), files);
    assert_eq!(batches, 0, "the first agent left everything on the machine");
}

#[test]
fn a_failed_prefetch_is_logged_and_the_clone_is_still_complete() {
    let fx = ServerFixture::builder().start();
    let files = small_files(20);
    seed(&fx, &files);
    let not_a_directory = fx.path().join("file");
    std::fs::write(&not_a_directory, b"no cache can go here").unwrap();
    let dir = fx.dir("agent-a");
    let env = [("TANDEM_CACHE_DIR", not_a_directory.to_str().unwrap())];
    let args = ["clone", fx.addr.as_str(), ".", "--workspace", "agent-a"];
    let output = common::run_tandem_in_with_env(&dir, &args, &env, &fx.home);
    common::assert_ok(&output, "clone without a usable cache");
    assert_eq!(read_files(&dir), files);
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(log.contains("batch transfer failed"), "{log}");
}

#[test]
fn a_sparse_clone_transfers_only_its_paths() {
    let fx = ServerFixture::builder().log_to_file().start();
    let files = small_files(200);
    seed(&fx, &files);
    let cache = fx.path().join("sparse-cache");

    let sparse = ["--sparse", "dir1", "--sparse", "dir2/sub0"];
    let (dir, batches, singles) = cost(&fx, || clone(&fx, "agent-a", &sparse, &cache));
    let wanted: Files = files
        .into_iter()
        .filter(|(path, _)| path.starts_with("dir1/") || path.starts_with("dir2/sub0/"))
        .collect();
    assert_eq!(read_files(&dir), wanted);
    assert_eq!(batches, 4);
    assert!(singles < 15, "{singles} single reads");

    let scope = &cache_scopes(&cache)[0];
    assert_eq!(read_files(&scope.join("file")).len(), wanted.len());
}

#[test]
fn a_ci_checkout_uses_the_same_transfer_and_the_same_cache() {
    let fx = ServerFixture::builder().log_to_file().start();
    let files = small_files(150);
    seed(&fx, &files);
    let args = ["log", "--no-graph", "-r", "@-", "-T", "commit_id"];
    let commit = common::stdout_str(&fx.run(&fx.repo, &args));
    let cache = fx.path().join("ci-cache");
    let checkout = |name: &str, env: &[(&str, &str)]| {
        let dir = fx.dir(name);
        let args = ["checkout", &fx.addr, ".", "--rev", &commit];
        common::assert_ok(
            &common::run_tandem_in_with_env(&dir, &args, env, &fx.home),
            "checkout",
        );
        read_files(&dir)
    };
    for (name, env, expected_batches) in [
        ("no-cache", [("TANDEM_DISABLE_CACHE", "1")], 1),
        ("cold", at(&cache), 1),
        ("warm", at(&cache), 0),
    ] {
        let (written, batches, singles) = cost(&fx, || checkout(name, &env));
        assert_eq!(written, files, "{name}");
        assert_eq!((batches, singles), (expected_batches, 0), "{name}");
    }
}

#[test]
fn update_stale_fetches_a_large_update_in_batches() {
    let fx = ServerFixture::builder().log_to_file().start();
    seed(&fx, &small_files(3));
    let (here, there) = (fx.path().join("cache-here"), fx.path().join("cache-there"));
    let everything = clone(&fx, "agent-a", &[], &here);
    let sparse = fx.dir("sparse");
    let args = [
        "clone",
        &fx.addr,
        ".",
        "--workspace",
        "agent-a",
        "--sparse",
        "dir1",
    ];
    let sparse_cache = fx.path().join("cache-sparse");
    common::assert_ok(&run(&fx, &sparse, &args, &sparse_cache), "sparse clone");

    // The same workspace on another machine publishes many files.
    let elsewhere = fx.dir("elsewhere");
    let args = ["clone", &fx.addr, ".", "--workspace", "agent-a"];
    common::assert_ok(&run(&fx, &elsewhere, &args, &there), "clone elsewhere");
    let files = small_files(200);
    write_files(&elsewhere, &files);
    common::assert_ok(
        &run(&fx, &elsewhere, &["describe", "-m", "big"], &there),
        "publish",
    );

    let update = ["workspace", "update-stale"];
    let (output, batches, singles) = cost(&fx, || run(&fx, &everything, &update, &here));
    common::assert_ok(&output, "update-stale");
    assert_eq!(read_files(&everything), files);
    assert!((1..=4).contains(&batches), "{batches} batches");
    assert!(singles < 15, "{singles} single reads");

    let output = run(&fx, &sparse, &update, &sparse_cache);
    common::assert_ok(&output, "sparse update-stale");
    let wanted: Files = files
        .into_iter()
        .filter(|(path, _)| path.starts_with("dir1/"))
        .collect();
    assert_eq!(read_files(&sparse), wanted);
    let cached = read_files(&cache_scopes(&sparse_cache)[0].join("file"));
    assert_eq!(cached.len(), wanted.len());

    // Nothing to update is nothing to fetch.
    let (output, batches, _) = cost(&fx, || run(&fx, &everything, &update, &here));
    common::assert_ok(&output, "second update-stale");
    assert_eq!(batches, 0);
}

#[test]
fn a_clone_into_a_directory_with_a_file_in_the_way_fails() {
    let fx = ServerFixture::builder().start();
    let files = small_files(20);
    seed(&fx, &files);
    let cache = fx.path().join("cache");
    let (path, data) = files.iter().next().unwrap();
    for (name, sparse) in [("whole", &[][..]), ("sparse", &["--sparse", "dir0"])] {
        let dir = fx.dir(name);
        let mine = Files::from([(path.clone(), b"mine\n".to_vec())]);
        write_files(&dir, &mine);
        let mut args = vec!["clone", fx.addr.as_str(), ".", "--workspace", name];
        args.extend(sparse);
        let output = run(&fx, &dir, &args, &cache);
        assert!(
            !output.status.success(),
            "{name}: the clone is not complete"
        );
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("1 files of the checkout"), "{error}");
        assert_ne!(data, b"mine\n");
        assert_eq!(std::fs::read(dir.join(path)).unwrap(), b"mine\n");
    }

    // A file that is not in the way does no harm.
    let dir = fx.dir("beside");
    let extra = Files::from([("notes".to_string(), b"mine\n".to_vec())]);
    write_files(&dir, &extra);
    let args = ["clone", fx.addr.as_str(), ".", "--workspace", "beside"];
    common::assert_ok(&run(&fx, &dir, &args, &cache), "clone beside a file");
    let expected: Files = files.into_iter().chain(extra).collect();
    assert_eq!(read_files(&dir), expected);
}

#[test]
fn servers_that_share_a_cache_directory_do_not_share_entries() {
    let files = small_files(20);
    let first = ServerFixture::builder().log_to_file().start();
    let second = ServerFixture::builder().log_to_file().start();
    seed(&first, &files);
    seed(&second, &files);
    let cache = first.path().join("shared");
    clone(&first, "agent-a", &[], &cache);
    let (dir, batches, _) = cost(&second, || clone(&second, "agent-a", &[], &cache));
    assert_eq!(read_files(&dir), files);
    assert!(
        batches > 0,
        "the same content on another server must come from that server"
    );
    assert_eq!(cache_scopes(&cache).len(), 2);
}

// ─── Interruption ────────────────────────────────────────────────────────────

/// Forwards to a server, and cuts the connection each time `budget` bytes
/// have gone to the client, `cuts` times. After that it is healthy, or, with
/// `dies`, refuses everything until `revive`.
struct Flaky {
    addr: String,
    link: Arc<Link>,
}

struct Link {
    server: String,
    budget: u64,
    cuts: u64,
    dies: bool,
    revived: AtomicBool,
    sent: AtomicU64,
}

impl Flaky {
    fn start(server: &str, budget: u64, cuts: u64, dies: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let link = Arc::new(Link {
            server: server.to_string(),
            budget,
            cuts,
            dies,
            revived: AtomicBool::new(false),
            sent: AtomicU64::new(0),
        });
        let shared = link.clone();
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let client = client.unwrap();
                if !shared.is_dead() {
                    let link = shared.clone();
                    std::thread::spawn(move || link.forward(client));
                }
            }
        });
        Self { addr, link }
    }

    fn sent(&self) -> u64 {
        self.link.sent.load(Ordering::SeqCst)
    }

    fn revive(&self) {
        self.link.revived.store(true, Ordering::SeqCst);
    }
}

impl Link {
    fn is_dead(&self) -> bool {
        self.dies
            && !self.revived.load(Ordering::SeqCst)
            && self.sent.load(Ordering::SeqCst) >= self.budget * self.cuts
    }

    /// Account for `len` bytes, and say whether the connection breaks here.
    fn breaks_after(&self, len: u64) -> bool {
        let before = self.sent.fetch_add(len, Ordering::SeqCst);
        let crossed = (before + len) / self.budget;
        before / self.budget < crossed
            && crossed <= self.cuts
            && !self.revived.load(Ordering::SeqCst)
    }

    fn forward(&self, mut client: TcpStream) {
        let mut server = TcpStream::connect(&self.server).unwrap();
        let (mut requests, mut to_server) =
            (client.try_clone().unwrap(), server.try_clone().unwrap());
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut requests, &mut to_server);
            let _ = to_server.shutdown(Shutdown::Write);
        });
        let mut buffer = [0; 4096];
        while let Ok(len @ 1..) = server.read(&mut buffer) {
            if client.write_all(&buffer[..len]).is_err() || self.breaks_after(len as u64) {
                break;
            }
        }
        let _ = client.shutdown(Shutdown::Both);
        let _ = server.shutdown(Shutdown::Both);
    }
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "never: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

const MIB: u64 = 1024 * 1024;

/// 6 MiB, so that a cut after a whole MiB is in the middle of the files.
fn large_files() -> Files {
    (0..60u32)
        .map(|n| {
            let line = format!("line of file {n}\n");
            (
                format!("big{n}"),
                line.repeat((MIB / 10) as usize / line.len()).into_bytes(),
            )
        })
        .collect()
}

#[test]
fn a_clone_survives_connections_that_break_in_the_middle() {
    let fx = ServerFixture::builder().log_to_file().start();
    let files = large_files();
    seed(&fx, &files);
    let proxy = Flaky::start(&fx.addr, MIB, 3, false);
    let dir = fx.dir("work");
    let cache = fx.path().join("cache-flaky");
    let args = ["clone", &proxy.addr, ".", "--workspace", "agent-a"];
    let (output, batches, singles) = cost(&fx, || run(&fx, &dir, &args, &cache));
    common::assert_ok(&output, "clone over a bad connection");
    assert_eq!(read_files(&dir), files);
    assert_eq!(
        batches,
        1 + 1 + 3,
        "the root, the files, and one retry per cut"
    );
    assert!(singles < 15, "{singles} single reads");
    // A cut costs at most what was on its way, not a new start.
    assert!(proxy.sent() < 6 * MIB + 3 * MIB, "{} bytes", proxy.sent());
}

#[test]
fn a_checkout_outlasts_a_server_that_is_away_for_seconds() {
    let fx = ServerFixture::builder().log_to_file().start();
    let files = large_files();
    seed(&fx, &files);
    let proxy = Flaky::start(&fx.addr, 3 * MIB, 1, true);
    let dir = fx.dir("work");
    let link = proxy.link.clone();
    let restart = std::thread::spawn(move || {
        wait_until("the server goes away", || link.is_dead());
        std::thread::sleep(Duration::from_secs(3));
        link.revived.store(true, Ordering::SeqCst);
    });
    let args = ["log", "--no-graph", "-r", "@-", "-T", "commit_id"];
    let commit = common::stdout_str(&fx.run(&fx.repo, &args));
    let args = ["checkout", &proxy.addr, ".", "--rev", &commit];
    let output = run(&fx, &dir, &args, &fx.path().join("cache-restart"));
    restart.join().unwrap();
    common::assert_ok(&output, "checkout over a restart");
    assert_eq!(read_files(&dir), files);
    // The batches went on. Nothing fell back to single reads.
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(!log.contains("batch transfer failed"), "{log}");
}

#[test]
fn a_clone_that_died_leaves_its_objects_for_the_next_one() {
    let fx = ServerFixture::builder().log_to_file().start();
    let files = large_files();
    seed(&fx, &files);
    let cache = fx.path().join("cache-resume");
    let proxy = Flaky::start(&fx.addr, 4 * MIB, 1, true);
    let args = ["clone", &proxy.addr, ".", "--workspace", "agent-a"];
    let mut first = std::process::Command::new(common::tandem_bin());
    common::isolate_env(&mut first, &fx.home);
    let mut first = first
        .args(args)
        .envs(at(&cache))
        .current_dir(fx.dir("first"))
        .spawn()
        .unwrap();
    // The server is away for good, and then the agent is killed.
    let received = || {
        let scope = cache_scopes(&cache).pop()?;
        Some(std::fs::read_dir(scope.join("file")).ok()?.count())
    };
    wait_until("files arrive", || {
        proxy.link.is_dead() && received() >= Some(30)
    });
    first.kill().unwrap();
    first.wait().unwrap();
    let kept = read_files(&cache_scopes(&cache)[0].join("file")).len();
    assert!(
        (30..60).contains(&kept),
        "{kept} files arrived before the end"
    );

    proxy.revive();
    let before = proxy.sent();
    let args = ["clone", &proxy.addr, ".", "--workspace", "agent-b"];
    let second = fx.dir("second");
    common::assert_ok(&run(&fx, &second, &args, &cache), "clone again");
    assert_eq!(read_files(&second), files);
    let again = proxy.sent() - before;
    let rest = (files.len() - kept) as u64 * MIB / 10;
    assert!(
        again < rest + 2 * MIB / 10,
        "{again} bytes for the {rest} that were still missing"
    );
}
