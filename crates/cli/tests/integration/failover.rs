//! Two server processes with one bucket: one is active, the other one waits.
//!
//! The simulation (`late_calls.rs`) has the schedules. These tests have what it
//! cannot have: real processes, signals, clocks, and the restart after a loss.

use crate::common;

use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::{Duration, Instant};

use tempfile::TempDir;

struct Pair {
    dir: TempDir,
}

struct Process {
    child: Child,
    addr: String,
}

impl Pair {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("bucket")).unwrap();
        Self { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Start a server with the data directory `name`. It is not yet ready.
    fn start(&self, name: &str) -> Process {
        let addr = common::free_addr();
        let bucket = self.path("bucket");
        let args = ["--auth", "none", "--bucket", bucket.to_str().unwrap()];
        let child =
            common::spawn_forge_server(&self.path(name), &addr, &args, &[], self.dir.path());
        Process { child, addr }
    }

    fn tandem(&self, dir: &Path, args: &[&str]) {
        let output = common::run_tandem_in(dir, args, self.dir.path());
        common::assert_ok(&output, &format!("tandem {args:?}"));
    }

    fn clone(&self, server: &Process, name: &str) -> PathBuf {
        let url = common::api_url(&server.addr, "/repos/project");
        let dir = self.path(name);
        self.tandem(
            self.dir.path(),
            &["clone", &url, dir.to_str().unwrap(), "--workspace", name],
        );
        dir
    }

    /// Save `file` in the workspace `name` of `server`, on top of `parent`.
    fn save(&self, server: &Process, name: &str, parent: &str, file: &str, bytes: &[u8]) {
        let dir = self.clone(server, name);
        self.tandem(&dir, &["new", parent, "-m", name]);
        std::fs::write(dir.join(file), bytes).unwrap();
        self.tandem(&dir, &["describe", "-m", name]);
    }

    fn read(&self, dir: &Path, workspace: &str, file: &str) -> Vec<u8> {
        let revision = format!("{workspace}@");
        let args = ["file", "show", "--ignore-working-copy", "-r"];
        let output = common::run_tandem_in(
            dir,
            &[&args[..], &[&revision, file]].concat(),
            self.dir.path(),
        );
        common::assert_ok(&output, "read a saved file");
        output.stdout
    }
}

impl Process {
    fn signal(&self, signal: i32) {
        let pid = i32::try_from(self.child.id()).unwrap();
        // SAFETY: a signal to a child that this test did not wait for yet.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
    }

    fn get(&self, path: &str) -> (u16, String) {
        let url = common::api_url(&self.addr, path);
        let answer = common::http_client().get(url).send().unwrap();
        (answer.status().as_u16(), answer.text().unwrap())
    }

    /// Wait until the server is ready. Gives the time that it took.
    fn ready(&mut self) -> Duration {
        let start = Instant::now();
        common::wait_for_forge_server(&self.addr, &mut self.child);
        start.elapsed()
    }

    /// Wait until the server runs and stands by.
    fn stands_by(&self) {
        let deadline = Instant::now() + common::START_LIMIT;
        let url = common::api_url(&self.addr, "/readyz");
        // It does not answer for a moment while it starts again.
        while !common::http_client()
            .get(&url)
            .send()
            .and_then(|answer| answer.text())
            .is_ok_and(|body| body.contains("role_standby"))
        {
            assert!(Instant::now() < deadline, "never a standby");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(self.get("/healthz").0, 200);
        assert_eq!(self.get("/api/repos").0, 503);
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn a_standby_takes_over_from_a_frozen_server_and_gives_the_lease_back() {
    let pair = Pair::new();
    let mut first = pair.start("first");
    first.ready();
    let mut second = pair.start("second");
    second.stands_by();
    pair.tandem(
        pair.dir.path(),
        &["repo", "create", "--server", &first.addr, "project"],
    );
    pair.save(
        &first,
        "one",
        "root()",
        "one.txt",
        b"saved by the first \x00\xff\n",
    );

    first.signal(libc::SIGSTOP);
    second.ready();
    pair.save(
        &second,
        "two",
        "one@",
        "two.txt",
        b"saved by the second \x00\xff\n",
    );
    first.signal(libc::SIGCONT);
    // The old server refuses, or it is already starting itself again.
    let url = common::api_url(&first.addr, "/api/repos");
    if let Ok(answer) = common::http_client().get(url).send() {
        assert_eq!(answer.status(), 503);
    }
    first.stands_by();

    second.signal(libc::SIGTERM);
    assert!(second.child.wait().unwrap().success());
    let gap = first.ready();
    // Without the release it takes 10 seconds.
    assert!(gap < Duration::from_secs(8), "{gap:?}");
    let dir = pair.clone(&first, "three");
    let one = b"saved by the first \x00\xff\n";
    assert_eq!(pair.read(&dir, "one", "one.txt"), one);
    assert_eq!(pair.read(&dir, "two", "one.txt"), one);
    assert_eq!(
        pair.read(&dir, "two", "two.txt"),
        b"saved by the second \x00\xff\n"
    );
}

#[test]
fn a_server_that_lost_its_bucket_waits_for_it_after_the_restart() {
    use std::os::unix::fs::PermissionsExt as _;
    let pair = Pair::new();
    let mut server = pair.start("first");
    server.ready();
    let bucket_mode = |mode| {
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(pair.path("bucket"), mode).unwrap();
    };
    bucket_mode(0o000);
    server.stands_by();
    std::thread::sleep(Duration::from_secs(2));
    assert!(server.child.try_wait().unwrap().is_none());
    server.stands_by();
    bucket_mode(0o755);
    server.ready();
}

/// As when the disk of the bucket is not mounted: with a new bucket, the server
/// would lose what it saves there when the old one is back.
#[test]
fn a_server_never_makes_a_new_bucket_for_the_one_that_it_lost() {
    let pair = Pair::new();
    let (bucket, away) = (pair.path("bucket"), pair.path("away"));
    let mut server = pair.start("first");
    server.ready();
    let create = ["repo", "create", "--server", &server.addr, "project"];
    pair.tandem(pair.dir.path(), &create);
    let bytes = b"saved before the loss \x00\xff\n";
    pair.save(&server, "one", "root()", "one.txt", bytes);

    std::fs::rename(&bucket, &away).unwrap();
    server.stands_by();
    let still_waits = || {
        let end = Instant::now() + Duration::from_secs(3);
        while Instant::now() < end {
            assert_eq!(server.get("/readyz").0, 503);
            std::thread::sleep(Duration::from_millis(100));
        }
        server.stands_by();
    };
    still_waits();
    assert!(!bucket.exists());
    // The empty directory where the disk was mounted.
    std::fs::create_dir(&bucket).unwrap();
    still_waits();
    std::fs::remove_dir(&bucket).expect("the server wrote to it");

    std::fs::rename(&away, &bucket).unwrap();
    server.ready();
    let dir = pair.clone(&server, "two");
    assert_eq!(pair.read(&dir, "one", "one.txt"), bytes);
    pair.save(&server, "three", "one@", "three.txt", bytes);
    assert_eq!(pair.read(&pair.path("three"), "three", "three.txt"), bytes);
}

#[test]
fn a_data_directory_has_one_server_and_a_restart_on_it_does_not_wait() {
    let pair = Pair::new();
    let mut first = pair.start("first");
    first.ready();

    let bucket = pair.path("bucket");
    let output = common::run_tandem_in(
        pair.dir.path(),
        &[
            "serve",
            "--repo",
            pair.path("first").to_str().unwrap(),
            "--bucket",
            bucket.to_str().unwrap(),
            "--auth",
            "none",
            "--listen",
            &common::free_addr(),
        ],
        pair.dir.path(),
    );
    assert!(!output.status.success());
    let error = common::stderr_str(&output);
    assert!(error.contains("another tandem server uses"), "{error}");

    first.signal(libc::SIGKILL);
    first.child.wait().unwrap();
    let gap = pair.start("first").ready();
    assert!(gap < Duration::from_secs(8), "{gap:?}");
}
