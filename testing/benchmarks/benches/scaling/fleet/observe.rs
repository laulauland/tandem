use std::io::{BufRead, BufReader, Seek, SeekFrom};

use jj_tandem_benchmarks::sum_by;

use super::usage::{size, sizes, Cores, Pids, Size};
use super::*;

type Metrics = BTreeMap<String, f64>;

fn metrics(host: &Host) -> Result<(Metrics, String)> {
    let page = host.metrics_page()?;
    Ok((totals(&page)?, page))
}

fn totals(page: &str) -> Result<Metrics> {
    let mut totals = Metrics::new();
    for line in page.lines() {
        if line.contains("key_class=\"_tandem\"") {
            continue;
        }
        let Some((series, value)) = line.rsplit_once(' ') else {
            continue;
        };
        let name = series.split('{').next().unwrap();
        if name.starts_with("tandem_")
            && ["_count", "_sum", "_total"]
                .iter()
                .any(|end| name.ends_with(end))
        {
            *totals.entry(name.to_string()).or_default() += value.parse::<f64>()?;
        }
    }
    Ok(totals)
}

type Counts = BTreeMap<String, u64>;

fn since(after: Counts, before: &Counts) -> Counts {
    let left = |(key, n): (String, u64)| {
        let n = n - before.get(&key).copied().unwrap_or_default();
        (n > 0).then_some((key, n))
    };
    after.into_iter().filter_map(left).collect()
}

/// Requests that the server answered, by one label, without the operator's.
fn answered(page: &str, label: &str) -> Counts {
    let ours = |line: &&str| {
        !["metrics", "readyz", "healthz"]
            .iter()
            .any(|r| line.contains(&format!("route=\"/{r}\"")))
    };
    let page: Vec<_> = page.lines().filter(ours).collect();
    sum_by(&page.join("\n"), "tandem_http_requests_total", label)
}

/// Everything that a run asked of its bucket, as its servers counted it. It is
/// empty for a server without metrics.
#[derive(Default, Serialize)]
pub(super) struct BucketUse {
    requests: Counts,
    bytes: Counts,
}

impl BucketUse {
    /// Add the last page of a server.
    pub fn add(&mut self, page: &str) {
        for (sums, name, label) in [
            (
                &mut self.requests,
                "tandem_bucket_operation_duration_seconds_count",
                "operation",
            ),
            (&mut self.bytes, "tandem_bucket_bytes_total", "direction"),
        ] {
            for (key, n) in sum_by(page, name, label) {
                *sums.entry(key).or_default() += n;
            }
        }
    }
}

impl std::fmt::Display for BucketUse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let all: u64 = self.requests.values().sum();
        write!(
            f,
            "{all} requests {:?}, bytes {:?}",
            self.requests, self.bytes
        )
    }
}

/// What connected daemons cost while nobody works.
pub(super) fn idle(host: &Host, cfg: Config, pids: &Pids) -> Result<Value> {
    if cfg.idle_seconds == 0 || cfg.daemons == 0 {
        return Ok(Value::Null);
    }
    // The last heads of the start still arrive at each daemon.
    thread::sleep(Duration::from_secs(3));
    let (before, ticks) = (host.metrics_page()?, pids.ticks());
    thread::sleep(Duration::from_secs(cfg.idle_seconds));
    let cores = pids.ticks().cores_since(ticks);
    let requests = since(
        answered(&host.metrics_page()?, "route"),
        &answered(&before, "route"),
    );
    let all: u64 = requests.values().sum();
    let per_daemon = all as f64 / cfg.idle_seconds as f64 / cfg.daemons as f64;
    let daemon = sizes(&pids.daemons);
    eprintln!("   idle: {per_daemon:.2} requests/s per daemon, {requests:?}");
    eprintln!("   idle: {}", show_cores(cores));
    show_sizes("idle", daemon, size(pids.server));
    Ok(json!({
        "seconds": cfg.idle_seconds, "requests": requests, "requests_per_s_and_daemon": per_daemon,
        "cores": cores, "daemon_median_and_largest": daemon, "server": size(pids.server),
    }))
}

fn show_cores(cores: Cores) -> String {
    format!(
        "cores used: server {:.2}, daemons {:.2}, harness {:.2}, others {:.2}",
        cores.server, cores.daemons, cores.harness, cores.others
    )
}

fn show_sizes(when: &str, daemon: Option<[Size; 2]>, server: Option<Size>) {
    let show = |size: Size| {
        format!(
            "{:.1} MiB, {} threads, {} files",
            size.memory_kib as f64 / 1024.,
            size.threads,
            size.files
        )
    };
    if let Some([median, largest]) = daemon {
        eprintln!(
            "   {when}: median daemon {}; largest {}",
            show(median),
            show(largest)
        );
    }
    if let Some(server) = server {
        eprintln!("   {when}: server {}", show(server));
    }
}

pub(super) struct Observation {
    log_start: u64,
    metrics: Metrics,
    page: String,
    statuses: Counts,
    cores: Option<Cores>,
    daemon: Option<[Size; 2]>,
    server: Option<Size>,
    wire: Option<Traffic>,
    growth: Option<u64>,
    peak_kib: Option<u64>,
    heads: Vec<Value>,
    pub refused: BTreeMap<u16, u64>,
}

impl Observation {
    pub fn start(host: &Host) -> Result<Self> {
        let (metrics, page) = metrics(host)?;
        let growth = match &host.bucket {
            Bucket::Directory(path) if metrics.is_empty() => Some(directory_bytes(path)?),
            _ => None,
        };
        Ok(Self {
            log_start: fs::metadata(host.root.path().join("server.log"))?.len(),
            metrics,
            page,
            statuses: Counts::new(),
            cores: None,
            daemon: None,
            server: None,
            wire: host.bucket_requests(),
            growth,
            peak_kib: None,
            heads: Vec::new(),
            refused: BTreeMap::new(),
        })
    }

    pub fn measure(&mut self, host: &Host, cfg: Config, pids: &Pids, start: Instant) -> Result<()> {
        let ticks = pids.ticks();
        let end = start + Duration::from_secs(cfg.seconds);
        while Instant::now() < end {
            let at = Instant::now();
            let mut counts = Vec::new();
            for repo in 0..cfg.repos {
                let heads: wire::HeadsBody = host
                    .http
                    .get(format!("{}/repos/fleet-{repo}/api/heads", host.origin))
                    .send()?
                    .error_for_status()?
                    .json()?;
                counts.push(heads.heads.len());
            }
            self.heads
                .push(json!({"at_s": (at-start).as_secs_f64(), "by_repo": counts}));
            thread::sleep(
                (at + Duration::from_secs(2))
                    .min(end)
                    .saturating_duration_since(Instant::now()),
            );
        }
        self.cores = Some(pids.ticks().cores_since(ticks));
        (self.daemon, self.server) = (sizes(&pids.daemons), size(pids.server));
        let status = fs::read_to_string(format!("/proc/{}/status", host.server().child.id()))
            .unwrap_or_default();
        self.peak_kib = status
            .lines()
            .find(|s| s.starts_with("VmHWM:"))
            .and_then(|s| s.split_whitespace().nth(1)?.parse().ok());
        self.wire = self
            .wire
            .zip(host.bucket_requests())
            .map(|(a, b)| b.since(a));
        let (mut after, page) = metrics(host)?;
        self.statuses = since(answered(&page, "status"), &answered(&self.page, "status"));
        self.page = page;
        for (key, value) in &mut after {
            *value -= self.metrics.get(key).copied().unwrap_or_default();
        }
        self.metrics = after;
        Ok(())
    }

    pub fn bucket_used(&self) -> BucketUse {
        let mut used = BucketUse::default();
        used.add(&self.page);
        used
    }

    pub fn report(self, host: &Host, cfg: Config, agents: &[Agent]) -> Result<Value> {
        let mut log = fs::File::open(host.root.path().join("server.log"))?;
        log.seek(SeekFrom::Start(self.log_start))?;
        let mut statuses = BTreeMap::<u64, usize>::new();
        let mut waits = Vec::new();
        for line in BufReader::new(log).lines() {
            let Ok(event) = serde_json::from_str::<Value>(&line?) else {
                continue;
            };
            let fields = &event["fields"];
            if fields["rpc_method"] == "updateOpHeads" && fields["message"] == "rpc response" {
                if let Some(status) = fields["status"].as_u64() {
                    *statuses.entry(status).or_default() += 1;
                }
                if let Some(wait) = fields["admission_wait_ms"].as_f64() {
                    waits.push(wait);
                }
            }
        }
        let (source, requests, bytes) = if let Some(wire) = self.wire {
            (
                "wire",
                Some(wire.requests as f64),
                Some((wire.bytes_in + wire.bytes_out) as f64),
            )
        } else if let (Bucket::Directory(path), Some(before)) = (&host.bucket, self.growth) {
            (
                "net directory growth",
                None,
                Some(directory_bytes(path)?.saturating_sub(before) as f64),
            )
        } else {
            (
                "metrics",
                self.metrics
                    .get("tandem_bucket_operation_duration_seconds_count")
                    .copied(),
                self.metrics.get("tandem_bucket_bytes_total").copied(),
            )
        };
        let stats = operations(cfg, agents);
        let saves = stats["save"].acknowledged;
        eprintln!("   kind          ack      /s   p50 ms   p95 ms   p99 ms   max ms");
        for name in ["save", "save http", "save daemon", "land", "read"] {
            let row = &stats[name];
            if let Some(s) = &row.latency {
                eprintln!(
                    "   {name:11} {:5} {:7.2} {:8.1} {:8.1} {:8.1} {:8.1}",
                    row.acknowledged, row.per_s, s.p50_ms, s.p95_ms, s.p99_ms, s.max_ms
                );
            } else {
                eprintln!("   {name:11}     0    0.00");
            }
        }
        // A daemon that cannot catch up has few saves, and its next one never ends.
        let first: Vec<_> = agents
            .iter()
            .filter(|agent| has_daemon(cfg, agent))
            .filter_map(|agent| Some(agent.samples.first()?.1))
            .collect();
        let without = cfg.daemons - first.len() as u64;
        let first = latency(&first);
        if let Some(first) = &first {
            eprintln!(
                "   first save of each daemon: p50 {:.1} ms, max {:.1} ms; {without} had none",
                first.p50_ms, first.max_ms
            );
        }
        if let Some(cores) = self.cores {
            eprintln!("   load: {}", show_cores(cores));
        }
        show_sizes("load", self.daemon, self.server);
        let failures: Vec<_> = agents.iter().filter_map(|a| a.failure.as_ref()).collect();
        let warnings: Vec<_> = agents.iter().flat_map(|a| &a.warnings).collect();
        eprintln!(
            "   {} agents stopped with an error, {} daemon warnings, answers by status {:?}",
            failures.len(),
            warnings.len(),
            self.statuses
        );
        for line in failures.iter().take(3).chain(warnings.iter().take(3)) {
            eprintln!("     {line}");
        }
        let completed: Vec<_> = agents.iter().map(|a| a.samples.len()).collect();
        let unfinished: u64 = agents.iter().map(|a| a.unfinished).sum();
        let per_save = |v: Option<f64>| v.filter(|_| saves > 0).map(|n| n / saves as f64);
        let slowest = completed.iter().min().unwrap();
        let fastest = completed.iter().max().unwrap();
        let peak = self.peak_kib.map_or("n/a".into(), |n| format!("{n} KiB"));
        let cost = |v| per_save(v).map_or("n/a".into(), |n| format!("{n:.2}"));
        eprintln!(
            "   unfinished {unfinished}, refused to HTTP agents {:?}, completed {slowest}..{fastest}, peak {peak}",
            self.refused
        );
        eprintln!(
            "   bucket per save ({source}) {} requests, {} bytes",
            cost(requests),
            cost(bytes)
        );
        if let (Some(first), Some(last)) = (self.heads.first(), self.heads.last()) {
            eprintln!(
                "   op heads by repo {} to {}",
                first["by_repo"], last["by_repo"]
            );
        }
        Ok(json!({
            "binary":tandem_bin_path(), "config":cfg, "cold_verified":true,
            "operations":stats, "first_daemon_save":first, "daemons_without_save":without,
            "cores":self.cores, "daemon_median_and_largest":self.daemon, "server":self.server,
            "failures":failures, "daemon_warnings":warnings, "answers_by_status":self.statuses,
            "unfinished":unfinished, "refusals":self.refused,
            "completed_by_agent":completed, "slowest":slowest, "fastest":fastest,
            "bucket_counted_by":source,"bucket_bytes_per_save":per_save(bytes),"bucket_requests_per_save":per_save(requests),
            "peak_rss_kib":self.peak_kib,"op_heads":self.heads,"metrics_delta":self.metrics,
            "log_update_heads_status":statuses,"log_admission_wait":latency(&waits),
        }))
    }
}

#[derive(Serialize)]
struct Outcomes {
    acknowledged: usize,
    per_s: f64,
    latency: Option<Latency>,
}

/// The daemons have stopped before the report.
fn has_daemon(cfg: Config, agent: &Agent) -> bool {
    agent.edit.agent < cfg.daemons
}

fn operations(cfg: Config, agents: &[Agent]) -> BTreeMap<&'static str, Outcomes> {
    let all = |_, _: &Agent| true;
    [
        ("save", Kind::Save, all as fn(Config, &Agent) -> bool),
        ("save http", Kind::Save, |cfg, agent| {
            !has_daemon(cfg, agent)
        }),
        ("save daemon", Kind::Save, has_daemon),
        ("land", Kind::Land, all),
        ("read", Kind::Read, all),
    ]
    .map(|(name, kind, among)| {
        let times: Vec<_> = agents
            .iter()
            .filter(|agent| among(cfg, agent))
            .flat_map(|a| &a.samples)
            .filter_map(|(k, ms)| (*k == kind).then_some(*ms))
            .collect();
        (
            name,
            Outcomes {
                acknowledged: times.len(),
                per_s: times.len() as f64 / cfg.seconds as f64,
                latency: latency(&times),
            },
        )
    })
    .into()
}
