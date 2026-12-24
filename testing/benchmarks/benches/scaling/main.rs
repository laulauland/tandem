//! Scaling benchmark: what one host costs as a repository and its audience grow.
//!
//! ```sh
//! cargo bench -p jj-tandem-benchmarks --bench scaling            # everything
//! cargo bench -p jj-tandem-benchmarks --bench scaling -- land    # one scenario
//! ```
//!
//! | Variable | Meaning |
//! | --- | --- |
//! | `TANDEM_BENCH_BIN` | binary under test (default: a release build) |
//! | `TANDEM_BENCH_BACKENDS` | list of `directory`, `latency`, `s3` |
//! | `TANDEM_BENCH_BUCKET_RTT_MS` | delay per bucket request for `latency` (default 20) |
//! | `TANDEM_BENCH_FLEET_AGENTS` | writers (100) |
//! | `TANDEM_BENCH_FLEET_DAEMONS` | writers that are `tandem daemon` processes (4); the others use HTTP |
//! | `TANDEM_BENCH_FLEET_DAEMON_DIR` | place for the files of the daemons, on another disk than the server (beside the server) |
//! | `TANDEM_BENCH_FLEET_IDLE_SECS` | time to measure connected daemons without work (20) |
//! | `TANDEM_BENCH_FLEET_REPOS` | repositories sharing the host (1) |
//! | `TANDEM_BENCH_FLEET_SECS` | measurement time (60) after one warm-up save per writer |
//! | `TANDEM_BENCH_FLEET_RATE` | operations/s across all writers (0 = closed loop) |
//! | `TANDEM_BENCH_FLEET_SEED` | workload seed (42) |
//! | `TANDEM_BENCH_PUBLISH_SECS` | time per publisher count (default 10) |
//! | `TANDEM_BENCH_COMPACTION_LANDS` | history sizes (`100,400,1200`) |
//! | `TANDEM_TEST_S3_BUCKET` | real bucket for the `s3` backend; a run writes only below a new prefix in it |
//! | `TANDEM_BENCH_OUTPUT_DIR` | absolute output directory |
//!
//! Each scenario and backend writes one JSON file. The fixture is built with no
//! injected delay, so only the measured phase pays for distance.

#[path = "../bench_support.rs"]
mod bench_support;
mod doubles;
mod fleet;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Barrier, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use bench_support::{
    ensure_ok, free_addr, isolate_env, isolated_home, now_epoch_secs, percentile, run_tandem,
    tandem_bin_path, wait_for_server, write_json_artifact,
};
use doubles::{ClientProxy, S3Double, Traffic};
use jj_tandem_client::TandemClient;
use jj_tandem_protocol::forge::{
    CompactResponse, FileChange, FileChangeAction, LandRequest, SnapshotRequest, SnapshotResponse,
};
use jj_tandem_protocol::{http::etag_for_version, wire};
use jj_tandem_test_support::prepared::LocalPreparation;
use reqwest::blocking::Client;
use reqwest::StatusCode;
use serde::Serialize;
use serde_json::{json, Value};
use tempfile::TempDir;

const FILE_BYTES: usize = 1024;
const SEED_CHUNK: usize = 1000;
use doubles::RETRY_PAUSE;
/// A host that refuses one change for this long is broken, not busy.
const RETRY_LIMIT: Duration = Duration::from_secs(300);
/// A new server waits up to about 10 s for the lease of one that was killed.
const READY_LIMIT: Duration = Duration::from_secs(60);

fn main() -> Result<()> {
    // Cargo passes `--bench`; anything that is not a flag selects a scenario.
    let wanted: Vec<String> = std::env::args()
        .skip(1)
        .filter(|argument| !argument.starts_with('-'))
        .collect();
    let backends = std::env::var("TANDEM_BENCH_BACKENDS").unwrap_or_else(|_| {
        if std::env::var_os("TANDEM_TEST_S3_BUCKET").is_some() {
            "directory,latency,s3".into()
        } else {
            "directory,latency".into()
        }
    });
    type Scenario = fn(&mut Host) -> Result<Value>;
    let scenarios: [(&str, Scenario); 5] = [
        ("land", |host| land(host)),
        ("publishers", |host| publishers(host)),
        ("compaction", |host| compaction(host)),
        ("clone", |host| clone(host)),
        ("fleet", fleet::run),
    ];
    for name in &wanted {
        ensure!(
            scenarios.iter().any(|(known, _)| known == name),
            "unknown scenario {name}"
        );
    }
    for backend in backends.split(',').map(str::trim) {
        for (name, run) in &scenarios {
            if !wanted.is_empty() && !wanted.iter().any(|wanted| wanted == name) {
                continue;
            }
            eprintln!("── {name} / {backend}");
            // A process per scenario: no scenario inherits a warm cache or a
            // resident engine from the one before it.
            let mut host = Host::start(backend, *name == "fleet")?;
            let started = Instant::now();
            let result = run(&mut host).with_context(|| format!("{name} on {backend}"))?;
            let report = json!({
                "scenario": name,
                "backend": backend,
                "bucket_rtt_ms": host.bucket_rtt().as_millis() as u64,
                "tandem_version": host.version()?,
                "cpus": thread::available_parallelism()?.get(),
                "load_average": fs::read_to_string("/proc/loadavg").ok(),
                "finished_at": now_epoch_secs(),
                "elapsed_s": started.elapsed().as_secs_f64(),
                "result": result,
            });
            let path = write_json_artifact(&format!("scaling-{name}-{backend}.json"), &report)?;
            println!("{}", path.display());
        }
    }
    Ok(())
}

// ─── Host under test ─────────────────────────────────────────────────────────

enum Bucket {
    Directory(PathBuf),
    Latency(S3Double, Duration),
    S3,
}

struct Host {
    root: TempDir,
    origin: String,
    http: Client,
    server: Mutex<Server>,
    bucket: Bucket,
    bucket_spec: String,
}

/// A `tandem serve` process, which ends with this value.
struct Server {
    command: Command,
    child: Child,
}

impl Server {
    fn start(mut command: Command) -> Result<Self> {
        let child = command.spawn()?;
        Ok(Self { command, child })
    }

    fn start_again(&mut self) -> Result<()> {
        self.child = self.command.spawn()?;
        Ok(())
    }

    fn kill(&mut self) -> Result<()> {
        self.child.kill()?;
        self.child.wait()?;
        Ok(())
    }

    /// Wait until the server can work, and return how long that was. A server
    /// without `/readyz` is ready when it answers.
    fn wait_until_ready(&mut self, http: &Client, origin: &str) -> Result<Duration> {
        let started = Instant::now();
        wait_for_server(origin.trim_start_matches("http://"), &mut self.child)?;
        loop {
            let answer = http
                .get(format!("{origin}/readyz"))
                .timeout(Duration::from_secs(5))
                .send();
            let state = match answer {
                Ok(answer)
                    if answer.status().is_success() || answer.status() == StatusCode::NOT_FOUND =>
                {
                    return Ok(started.elapsed());
                }
                Ok(answer) => answer.text().unwrap_or_default(),
                Err(error) => error.to_string(),
            };
            if let Some(status) = self.child.try_wait()? {
                bail!("the server ended before it was ready ({status})");
            }
            ensure!(
                started.elapsed() < READY_LIMIT,
                "the server was not ready after {READY_LIMIT:?}: {state}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Stop it as a supervisor does, so that the next server of the bucket does
    /// not wait for the end of a lease.
    fn stop(&mut self) -> Result<()> {
        let pid = self.child.id().to_string();
        let sent = Command::new("kill").arg(pid).status()?;
        ensure!(sent.success(), "kill: {sent}");
        let ended = self.child.wait()?;
        ensure!(ended.success(), "the server did not stop well: {ended}");
        Ok(())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.kill();
    }
}

fn serve(addr: &str, disk: &Path, bucket_spec: &str) -> Result<Command> {
    let home = isolated_home(disk)?;
    let mut command = Command::new(tandem_bin_path());
    command
        .args(["serve", "--auth", "none", "--listen", addr, "--repo"])
        .arg(disk.join("cache"))
        .args(["--bucket", bucket_spec])
        .args(["--mirror-interval-secs", "0"]);
    isolate_env(&mut command, &home);
    command.stdout(Stdio::null());
    Ok(command)
}

impl Host {
    fn start(backend: &str, fleet: bool) -> Result<Self> {
        let root = TempDir::new()?;
        let (bucket, spec) = match backend {
            "directory" => {
                let path = root.path().join("bucket");
                fs::create_dir_all(&path)?;
                let spec = path.to_string_lossy().into_owned();
                (Bucket::Directory(path), spec)
            }
            "latency" => {
                let double = S3Double::start()?;
                let spec = double.bucket_spec();
                let rtt = Duration::from_millis(env_number("TANDEM_BENCH_BUCKET_RTT_MS", 20)?);
                (Bucket::Latency(double, rtt), spec)
            }
            "s3" => {
                let spec = std::env::var("TANDEM_TEST_S3_BUCKET")
                    .context("the s3 backend needs TANDEM_TEST_S3_BUCKET")?;
                let spec = unique_prefix(&spec);
                let place = spec.split('?').next().unwrap_or_default();
                eprintln!("   everything goes below {place}");
                (Bucket::S3, spec)
            }
            other => bail!("unknown backend {other}"),
        };
        let disk = root.path().join("disk");
        let addr = free_addr()?;
        let mut command = serve(&addr, &disk, &spec)?;
        if fleet {
            // Compactions run when they are due, as on a real host.
            command
                .env("TANDEM_STATE_DIR", disk.join("state"))
                .args(["--log-level", "debug", "--log-format", "json"])
                .stderr(fs::File::create(root.path().join("server.log"))?);
        } else {
            // The scenario decides when a compaction runs, not the host.
            command
                .args(["--compact-interval-secs", "0", "--log-level", "error"])
                .stderr(Stdio::null());
        }
        let host = Self {
            root,
            origin: format!("http://{addr}"),
            http: Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(600))
                .build()?,
            server: Mutex::new(Server::start(command)?),
            bucket,
            bucket_spec: spec,
        };
        host.server().wait_until_ready(&host.http, &host.origin)?;
        Ok(host)
    }

    fn server(&self) -> MutexGuard<'_, Server> {
        self.server.lock().expect("no lane has the server")
    }

    /// How long a server with an empty disk needs, from its start to its first
    /// answer about `repository`. `None`: more than a minute. A bucket has one
    /// active server, so that of this host stops in the meantime.
    fn cold_open_ms(&self, repository: &str) -> Result<Option<f64>> {
        let disk = TempDir::new()?;
        let addr = free_addr()?;
        let origin = format!("http://{addr}");
        let mut command = serve(&addr, disk.path(), &self.bucket_spec)?;
        command
            .args(["--compact-interval-secs", "0", "--log-level", "error"])
            .stderr(Stdio::null());
        let open = |server: &mut Server| -> Result<bool> {
            server.wait_until_ready(&self.http, &origin)?;
            let answer = self
                .http
                .get(format!("{origin}/repos/{repository}/api/bookmarks"))
                .timeout(Duration::from_secs(60))
                .send();
            let answer = match answer {
                Err(error) if error.is_timeout() => return Ok(false),
                answer => answer?.error_for_status()?,
            };
            let bookmarks = answer.text()?;
            ensure!(bookmarks.contains("\"main\""), "no `main`: {bookmarks}");
            Ok(true)
        };
        let mut own = self.server();
        own.stop()?;
        let started = Instant::now();
        let mut cold = Server::start(command)?;
        let in_time = open(&mut cold)?;
        let elapsed = started.elapsed().as_secs_f64() * 1e3;
        cold.stop()?;
        own.start_again()?;
        own.wait_until_ready(&self.http, &self.origin)?;
        Ok(in_time.then_some(elapsed))
    }

    fn version(&self) -> Result<String> {
        let output = Command::new(tandem_bin_path()).arg("--version").output()?;
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    fn bucket_rtt(&self) -> Duration {
        match &self.bucket {
            Bucket::Latency(_, rtt) => *rtt,
            _ => Duration::ZERO,
        }
    }

    /// Charge for distance from here on (`true`), or stop doing so.
    fn set_distance(&self, on: bool) {
        if let Bucket::Latency(double, rtt) = &self.bucket {
            double.set_delay(if on { *rtt } else { Duration::ZERO });
        }
    }

    /// Bytes put in the bucket so far, and the way they were counted.
    ///
    /// The S3 double counts at the wire. Otherwise the host's own metric is the
    /// count when it has one. A directory bucket behind a host without metrics
    /// is measured by its growth, which misses in-place rewrites of the small
    /// index object.
    fn bucket_written(&self) -> Result<(Option<u64>, &'static str)> {
        if let Bucket::Latency(double, _) = &self.bucket {
            return Ok((Some(double.traffic().bytes_in), "wire"));
        }
        if let Some(bytes) = self.metric_sum("tandem_bucket_bytes_total", "direction=\"write\"")? {
            return Ok((Some(bytes as u64), "metric"));
        }
        match &self.bucket {
            Bucket::Directory(path) => Ok((Some(directory_bytes(path)?), "directory growth")),
            _ => Ok((None, "not available")),
        }
    }

    fn bucket_requests(&self) -> Option<Traffic> {
        match &self.bucket {
            Bucket::Latency(double, _) => Some(double.traffic()),
            _ => None,
        }
    }

    /// The page of `/metrics`; empty when the binary under test has none.
    fn metrics_page(&self) -> Result<String> {
        let response = self.http.get(format!("{}/metrics", self.origin)).send()?;
        Ok(if response.status().is_success() {
            response.text()?
        } else {
            String::new()
        })
    }

    /// Delete a repository and its objects.
    fn purge(&self, name: &str) -> Result<()> {
        self.http
            .delete(format!("{}/api/repos/{name}?purge=true", self.origin))
            .send()?
            .error_for_status()?;
        Ok(())
    }

    /// Sum of the matching samples in `/metrics`, without the periodic bucket
    /// probe; `None` when the binary under test has no such endpoint.
    fn metric_sum(&self, name: &str, label: &str) -> Result<Option<f64>> {
        let page = self.metrics_page()?;
        if page.is_empty() {
            return Ok(None);
        }
        Ok(Some(
            page.lines()
                .filter(|line| {
                    line.starts_with(name)
                        && line.contains(label)
                        && !line.contains("key_class=\"_tandem\"")
                })
                .filter_map(|line| line.rsplit(' ').next()?.parse::<f64>().ok())
                .sum(),
        ))
    }

    fn create_repository(&self, name: &str) -> Result<Repo<'_>> {
        self.http
            .post(format!("{}/api/repos", self.origin))
            .json(&json!({ "name": name }))
            .send()?
            .error_for_status()?;
        Ok(Repo {
            host: self,
            name: name.to_string(),
            url: format!("{}/repos/{name}", self.origin),
        })
    }
}

fn unique_prefix(spec: &str) -> String {
    let run = format!("tandem-bench-{}", now_epoch_secs());
    match spec.split_once('?') {
        Some((base, query)) => format!("{}/{run}?{query}", base.trim_end_matches('/')),
        None => format!("{}/{run}", spec.trim_end_matches('/')),
    }
}

fn directory_bytes(path: &Path) -> Result<u64> {
    let mut total = 0;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        total += match entry.metadata() {
            Ok(metadata) if metadata.is_dir() => directory_bytes(&entry.path())?,
            Ok(metadata) => metadata.len(),
            Err(_) => 0,
        };
    }
    Ok(total)
}

fn env_number(name: &str, default: u64) -> Result<u64> {
    std::env::var(name).map_or(Ok(default), |value| {
        value
            .parse()
            .with_context(|| format!("{name} is not a number"))
    })
}

// ─── One repository ──────────────────────────────────────────────────────────

struct Repo<'a> {
    host: &'a Host,
    name: String,
    url: String,
}

impl Drop for Repo<'_> {
    fn drop(&mut self) {
        // Only a real bucket outlives the run.
        if matches!(self.host.bucket, Bucket::S3) {
            let _ = self.host.purge(&self.name);
        }
    }
}

fn upsert(path: String, bytes: &[u8]) -> FileChange {
    use base64::Engine as _;
    FileChange {
        path,
        action: FileChangeAction::Upsert,
        content_base64: Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
        file_id: None,
        executable: None,
        symlink_target: None,
    }
}

/// Small text files that do not deduplicate and compress like source code.
fn seed_file(index: usize) -> FileChange {
    let mut text = String::with_capacity(FILE_BYTES + 64);
    let mut state = index as u64 + 1;
    while text.len() < FILE_BYTES {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        text.push_str(&format!("let value_{:x} = {};\n", state >> 48, state >> 32));
    }
    text.truncate(FILE_BYTES);
    upsert(
        format!("src/m{:03}/f{index:05}.rs", index / 100),
        text.as_bytes(),
    )
}

impl Repo<'_> {
    fn snapshot(
        &self,
        workspace: &str,
        base: Option<&str>,
        changes: Vec<FileChange>,
    ) -> Result<String> {
        let response: SnapshotResponse = self
            .host
            .http
            .post(format!("{}/api/workspaces/{workspace}/snapshot", self.url))
            .json(&SnapshotRequest {
                expected_version: None,
                base_rev: base.map(str::to_string),
                description: Some(format!("bench {workspace}")),
                sparse_paths: None,
                changes,
            })
            .send()?
            .error_for_status()?
            .json()?;
        Ok(response.commit_id)
    }

    fn try_land(&self, source: &str) -> Result<(StatusCode, String)> {
        let response = self
            .host
            .http
            .post(format!("{}/api/land", self.url))
            .json(&LandRequest {
                source: source.to_string(),
                target_bookmark: Some("main".into()),
                allow_conflicts: None,
                message: None,
            })
            .send()?;
        Ok((response.status(), response.text()?))
    }

    fn land(&self, source: &str) -> Result<()> {
        let (status, body) = self.try_land(source)?;
        ensure!(status.is_success(), "land failed: {status} {body}");
        Ok(())
    }

    /// Put `files` files on `main` in one landed commit.
    fn seed(&self, files: usize) -> Result<()> {
        let mut commit = String::new();
        for start in (0..files).step_by(SEED_CHUNK) {
            let end = (start + SEED_CHUNK).min(files);
            commit = self.snapshot("seed", None, (start..end).map(seed_file).collect())?;
        }
        self.land(&commit)
    }

    /// Snapshot a one-byte file on top of `main`, without landing it.
    fn one_byte_change(&self, index: usize) -> Result<String> {
        let byte = b'a' + (index % 26) as u8;
        self.snapshot(
            &format!("edit-{index}"),
            Some("main"),
            vec![upsert(format!("edits/e{index:05}"), &[byte])],
        )
    }

    fn compact(&self) -> Result<CompactResponse> {
        let response = self
            .host
            .http
            .post(format!("{}/api/compact", self.url))
            .json(&json!({ "gc": true }))
            .send()?;
        let status = response.status();
        let body = response.text()?;
        ensure!(status.is_success(), "compaction: {status}: {body}");
        Ok(serde_json::from_str(&body)?)
    }
}

// ─── Statistics ──────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct Latency {
    count: usize,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    max_ms: f64,
}

fn latency(samples: &[f64]) -> Option<Latency> {
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    Some(Latency {
        count: sorted.len(),
        max_ms: *sorted.last()?,
        p50_ms: percentile(&sorted, 0.50),
        p95_ms: percentile(&sorted, 0.95),
        p99_ms: percentile(&sorted, 0.99),
    })
}

fn timed<T>(work: impl FnOnce() -> Result<T>) -> Result<(T, f64)> {
    let started = Instant::now();
    let value = work()?;
    Ok((value, started.elapsed().as_secs_f64() * 1000.0))
}

// ─── (a) Land one byte ───────────────────────────────────────────────────────

fn land(host: &Host) -> Result<Value> {
    const LANDS: usize = 20;
    let mut rows = Vec::new();
    for files in [100, 1_000, 5_000] {
        host.set_distance(false);
        let repo = host.create_repository(&format!("land-{files}"))?;
        repo.seed(files)?;
        host.set_distance(true);
        let mut samples = Vec::new();
        let mut written = Some(0);
        let mut requests = Some(0);
        let mut counted_by = "";
        for index in 0..LANDS {
            let commit = repo.one_byte_change(index)?;
            let (before, _) = host.bucket_written()?;
            let traffic = host.bucket_requests();
            let ((), elapsed) = timed(|| repo.land(&commit))?;
            let (after, how) = host.bucket_written()?;
            samples.push(elapsed);
            counted_by = how;
            written = sum(written, before.zip(after).map(|(a, b)| b.saturating_sub(a)));
            requests = sum(
                requests,
                traffic
                    .zip(host.bucket_requests())
                    .map(|(a, b)| b.since(a).requests),
            );
        }
        rows.push(json!({
            "files": files,
            "seed_bytes": files * FILE_BYTES,
            "land": latency(&samples),
            "bucket_bytes_per_land": written.map(|bytes| bytes / LANDS as u64),
            "bucket_bytes_counted_by": counted_by,
            "bucket_requests_per_land": requests.map(|count| count as f64 / LANDS as f64),
            "samples_ms": samples,
        }));
        eprintln!(
            "   {files} files: p50 {:.1} ms",
            latency(&samples).unwrap().p50_ms
        );
    }
    Ok(Value::Array(rows))
}

fn sum(total: Option<u64>, next: Option<u64>) -> Option<u64> {
    Some(total? + next?)
}

// ─── (b) Concurrent publishers ───────────────────────────────────────────────

/// One jj client: its own local repository and its own workspace.
struct Publisher {
    http: Client,
    url: String,
    local: LocalPreparation,
    version: u64,
    round: usize,
}

#[derive(Default, Serialize)]
struct Outcomes {
    acknowledged: usize,
    busy_503: usize,
    lost_race_412: usize,
    unfinished: usize,
    #[serde(skip)]
    latencies_ms: Vec<f64>,
}

impl Outcomes {
    fn absorb(&mut self, other: Self) {
        self.acknowledged += other.acknowledged;
        self.busy_503 += other.busy_503;
        self.lost_race_412 += other.lost_race_412;
        self.unfinished += other.unfinished;
        self.latencies_ms.extend(other.latencies_ms);
    }
}

impl Publisher {
    fn join(repo: &Repo, name: &str) -> Result<Self> {
        let client = TandemClient::connect_with_cache(&repo.url, &[], None, None)?;
        Ok(Self {
            http: Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(600))
                .build()?,
            url: repo.url.clone(),
            local: LocalPreparation::import(&client, name)?,
            version: client.get_heads_state()?.version,
            round: 0,
        })
    }

    /// Publish one new commit, and retry until it is acknowledged or `give_up`.
    ///
    /// The latency is what the caller waits for: it includes every refusal and
    /// lost race, because an agent cannot go on before the acknowledgement.
    fn publish(&mut self, outcomes: &mut Outcomes, give_up: impl Fn() -> bool) -> Result<()> {
        self.round += 1;
        let change = self
            .local
            .prepare(format!("round {}\n", self.round).as_bytes())?;
        let body = wire::encode_prepared_publish(&change.request);
        let started = Instant::now();
        loop {
            let response = self
                .http
                .post(format!("{}/api/publish", self.url))
                .header("If-Match", etag_for_version(self.version))
                .body(body.clone())
                .send()?;
            let status = response.status();
            if status.is_success() {
                self.version = response.json::<wire::HeadsBody>()?.version;
                outcomes.acknowledged += 1;
                outcomes
                    .latencies_ms
                    .push(started.elapsed().as_secs_f64() * 1000.0);
                return self.local.accept(change);
            }
            match status {
                StatusCode::PRECONDITION_FAILED => {
                    outcomes.lost_race_412 += 1;
                    self.version = self
                        .http
                        .get(format!("{}/api/heads", self.url))
                        .send()?
                        .error_for_status()?
                        .json::<wire::HeadsBody>()?
                        .version;
                }
                StatusCode::SERVICE_UNAVAILABLE => {
                    outcomes.busy_503 += 1;
                    thread::sleep(RETRY_PAUSE);
                }
                _ => bail!("publish failed: {status} {}", response.text()?),
            }
            ensure!(started.elapsed() < RETRY_LIMIT, "publish still {status}");
            if give_up() {
                outcomes.unfinished += 1;
                return Ok(());
            }
        }
    }
}

fn publishers(host: &Host) -> Result<Value> {
    const FILES: usize = 100;
    let window = Duration::from_secs(env_number("TANDEM_BENCH_PUBLISH_SECS", 10)?);
    let mut rows = Vec::new();
    for count in [1usize, 8, 32, 100] {
        host.set_distance(false);
        let repo = host.create_repository(&format!("publish-{count}"))?;
        repo.seed(FILES)?;
        let mut lanes = (0..count)
            .map(|index| Publisher::join(&repo, &format!("agent-{index}")))
            .collect::<Result<Vec<_>>>()?;
        host.set_distance(true);
        // One lander for each ten publishers: work arrives on main while the
        // agents publish.
        let landers = count.div_ceil(10);
        let barrier = Barrier::new(count + landers);
        let started = Instant::now();
        let expired = || started.elapsed() >= window;
        let (published, landed) = thread::scope(|scope| -> Result<(Outcomes, Outcomes)> {
            let publishing: Vec<_> = lanes
                .iter_mut()
                .map(|lane| {
                    let barrier = &barrier;
                    scope.spawn(move || -> Result<Outcomes> {
                        let mut outcomes = Outcomes::default();
                        barrier.wait();
                        while !expired() {
                            lane.publish(&mut outcomes, expired)?;
                        }
                        Ok(outcomes)
                    })
                })
                .collect();
            let landing: Vec<_> = (0..landers)
                .map(|lander| {
                    let (barrier, repo) = (&barrier, &repo);
                    scope.spawn(move || -> Result<Outcomes> {
                        let mut outcomes = Outcomes::default();
                        barrier.wait();
                        for round in 0.. {
                            if expired() {
                                break;
                            }
                            let commit = repo.one_byte_change(lander * 10_000 + round)?;
                            land_until(repo, &commit, &mut outcomes, expired)?;
                        }
                        Ok(outcomes)
                    })
                })
                .collect();
            Ok((collect(publishing)?, collect(landing)?))
        })?;
        let elapsed = started.elapsed().as_secs_f64();
        eprintln!(
            "   {count} publishers: {:.1}/s, {} busy",
            published.acknowledged as f64 / elapsed,
            published.busy_503
        );
        rows.push(json!({
            "publishers": count,
            "landers": landers,
            "elapsed_s": elapsed,
            "publishes_per_s": published.acknowledged as f64 / elapsed,
            "publish": latency(&published.latencies_ms),
            "publish_outcomes": published,
            "lands_per_s": landed.acknowledged as f64 / elapsed,
            "land": latency(&landed.latencies_ms),
            "land_outcomes": landed,
        }));
    }
    Ok(Value::Array(rows))
}

fn collect(lanes: Vec<thread::ScopedJoinHandle<'_, Result<Outcomes>>>) -> Result<Outcomes> {
    let mut total = Outcomes::default();
    for lane in lanes {
        total.absorb(lane.join().expect("benchmark lane panicked")?);
    }
    Ok(total)
}

fn land_until(
    repo: &Repo,
    commit: &str,
    outcomes: &mut Outcomes,
    give_up: impl Fn() -> bool,
) -> Result<()> {
    let started = Instant::now();
    loop {
        let (status, body) = repo.try_land(commit)?;
        match status {
            _ if status.is_success() => {
                outcomes.acknowledged += 1;
                outcomes
                    .latencies_ms
                    .push(started.elapsed().as_secs_f64() * 1000.0);
                return Ok(());
            }
            StatusCode::SERVICE_UNAVAILABLE => outcomes.busy_503 += 1,
            StatusCode::PRECONDITION_FAILED => outcomes.lost_race_412 += 1,
            _ => bail!("land failed: {status} {body}"),
        }
        ensure!(started.elapsed() < RETRY_LIMIT, "land still {status}");
        if give_up() {
            outcomes.unfinished += 1;
            return Ok(());
        }
        thread::sleep(RETRY_PAUSE);
    }
}

// ─── (c) Compaction ──────────────────────────────────────────────────────────

fn compaction(host: &Host) -> Result<Value> {
    const FILES: usize = 100;
    const PUBLISHES: usize = 30;
    const PUBLISH_TIME: Duration = Duration::from_secs(30);
    // With a distant bucket the first compaction takes many seconds.
    let repeats = if host.bucket_rtt().is_zero() { 5 } else { 2 };
    let enough = |started: Instant, published: &Outcomes| {
        let count = published.latencies_ms.len();
        count >= PUBLISHES || (count >= 3 && started.elapsed() >= PUBLISH_TIME)
    };
    let sizes = std::env::var("TANDEM_BENCH_COMPACTION_LANDS")
        .unwrap_or_else(|_| "100,400,1200".into())
        .split(',')
        .map(|size| Ok(size.trim().parse()?))
        .collect::<Result<Vec<usize>>>()
        .context("TANDEM_BENCH_COMPACTION_LANDS")?;
    // How long a compaction held the lock that publishes need.
    let locked = || host.metric_sum("tandem_repository_lock_hold_seconds_sum", "\"compact\"");
    let mut rows = Vec::new();
    for lands in sizes {
        host.set_distance(false);
        let repo = host.create_repository(&format!("compact-{lands}"))?;
        repo.seed(FILES)?;
        // Import before the history exists; the publisher needs only its base.
        let mut publisher = Publisher::join(&repo, "agent")?;
        for index in 0..lands {
            let commit = repo.one_byte_change(index)?;
            repo.land(&commit)?;
        }
        host.set_distance(true);

        let cost = |what: &str| -> Result<(CompactResponse, Value)> {
            let (before, _) = host.bucket_written()?;
            let traffic = host.bucket_requests();
            let locked_before = locked()?;
            let (stats, elapsed) = timed(|| repo.compact()).with_context(|| what.to_string())?;
            let (after, _) = host.bucket_written()?;
            let detail = json!({
                "ms": elapsed,
                "repository_lock_ms": locked_before
                    .zip(locked()?)
                    .map(|(before, after)| (after - before) * 1e3),
                "packed_objects": stats.packed_objects,
                "swept_wal_entries": stats.swept_wal_entries,
                "bucket_bytes": before.zip(after).map(|(a, b)| b.saturating_sub(a)),
                "bucket_requests": traffic
                    .zip(host.bucket_requests())
                    .map(|(a, b)| b.since(a).requests),
            });
            Ok((stats, detail))
        };
        let cold_open_before = host.cold_open_ms(&repo.name)?;
        let (_, first) = cost("first compaction")?;
        let mut idle = Vec::new();
        for _ in 0..repeats {
            let (stats, detail) = cost("no-op compaction")?;
            ensure!(
                stats.packed_objects == 0,
                "a no-op compaction packed objects"
            );
            idle.push(detail);
        }
        let mut small = Vec::new();
        for index in 0..repeats {
            let commit = repo.one_byte_change(lands + index)?;
            repo.land(&commit)?;
            small.push(cost("small compaction")?.1);
        }

        let cold_open_after = host.cold_open_ms(&repo.name)?;

        let mut quiet = Outcomes::default();
        let started = Instant::now();
        while !enough(started, &quiet) {
            publisher.publish(&mut quiet, || false)?;
        }
        // The same publisher again, while compaction runs back to back.
        let stop = AtomicBool::new(false);
        let mut contended = Outcomes::default();
        let compactions = thread::scope(|scope| -> Result<usize> {
            let compactor = scope.spawn(|| -> Result<usize> {
                let mut runs = 0;
                while !stop.load(Ordering::Relaxed) {
                    repo.compact()?;
                    runs += 1;
                }
                Ok(runs)
            });
            let started = Instant::now();
            let mut published = Ok(());
            while published.is_ok() && !compactor.is_finished() && !enough(started, &contended) {
                published = publisher.publish(&mut contended, || compactor.is_finished());
            }
            stop.store(true, Ordering::Relaxed);
            let runs = compactor.join().expect("compactor panicked")?;
            published.map(|()| runs)
        })?;
        eprintln!(
            "   {lands} lands: no-op {:.1} ms",
            idle[0]["ms"].as_f64().unwrap_or(0.0)
        );
        rows.push(json!({
            "lands": lands,
            "first": first,
            "no_op": idle,
            "small": small,
            "cold_open_ms": { "nothing_compacted": cold_open_before, "compacted": cold_open_after },
            "publish_quiet": latency(&quiet.latencies_ms),
            "publish_during_compaction": latency(&contended.latencies_ms),
            "publish_during_compaction_outcomes": contended,
            "compactions_during_publish": compactions,
        }));
    }
    Ok(Value::Array(rows))
}

// ─── (d) Clone ───────────────────────────────────────────────────────────────

const CHECKOUT: &str = "reader";

/// Publish a workspace on top of `main` from the CLI.
///
/// A clone of a new name starts at the empty root commit. A clone of a name the
/// server knows brings that workspace's files, and that is the full clone.
fn publish_checkout(host: &Host, repo: &Repo) -> Result<()> {
    let work = host.root.path().join(format!("publish-{}", repo.name));
    fs::create_dir_all(&work)?;
    let home = isolated_home(&work)?;
    let url = format!("{}/{}", host.origin, repo.name);
    let created = run_tandem(
        &work,
        &["clone", &url, ".", "--workspace", CHECKOUT],
        &home,
        &[],
    );
    ensure_ok(&created?, "create the workspace")?;
    let moved = run_tandem(&work, &["new", "main"], &home, &[]);
    ensure_ok(&moved?, "move the workspace onto main")?;
    fs::remove_dir_all(&work)?;
    Ok(())
}

fn clone(host: &Host) -> Result<Value> {
    let mut rows = Vec::new();
    for files in [1_000, 10_000] {
        host.set_distance(false);
        let repo = host.create_repository(&format!("clone-{files}"))?;
        repo.seed(files)?;
        publish_checkout(host, &repo)?;
        host.set_distance(true);
        for rtt_ms in [0, 50] {
            let proxy = ClientProxy::start(&host.origin, Duration::from_millis(rtt_ms))?;
            // A home per clone, so that no clone reads another one's cache.
            let work = host.root.path().join(format!("clone-{files}-{rtt_ms}"));
            fs::create_dir_all(&work)?;
            let home = isolated_home(&work)?;
            let url = format!("{}/{}", proxy.origin, repo.name);
            let arguments = ["clone", &url, "checkout", "--workspace", CHECKOUT];
            let (output, elapsed) = timed(|| run_tandem(&work, &arguments, &home, &[]))?;
            let traffic = proxy.traffic();
            ensure_ok(&output, "clone")?;
            let checkout = work.join("checkout");
            // The time means nothing if the clone did not deliver the content.
            for index in [0, files / 2, files - 1] {
                let expected = seed_file(index);
                let actual = fs::read(checkout.join(&expected.path)).unwrap_or_default();
                ensure!(
                    upsert(expected.path.clone(), &actual) == expected,
                    "clone delivered other bytes for {}",
                    expected.path
                );
            }
            eprintln!(
                "   {files} files, {rtt_ms} ms: {elapsed:.0} ms, {} requests",
                traffic.requests
            );
            rows.push(json!({
                "files": files,
                "client_rtt_ms": rtt_ms,
                "clone_ms": elapsed,
                "requests": traffic.requests,
                "bytes_up": traffic.bytes_in,
                "bytes_down": traffic.bytes_out,
            }));
            fs::remove_dir_all(&work)?;
        }
    }
    Ok(Value::Array(rows))
}
