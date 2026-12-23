use std::io::{BufRead, BufReader, Seek, SeekFrom};

use super::*;

type Metrics = BTreeMap<String, f64>;

fn metrics(host: &Host) -> Result<Metrics> {
    let response = host.http.get(format!("{}/metrics", host.origin)).send()?;
    let mut totals = Metrics::new();
    if response.status().is_success() {
        for line in response.text()?.lines() {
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
    }
    Ok(totals)
}

pub(super) struct Observation {
    log_start: u64,
    metrics: Metrics,
    wire: Option<Traffic>,
    growth: Option<u64>,
    peak_kib: Option<u64>,
    heads: Vec<Value>,
    pub refused: BTreeMap<u16, u64>,
}

impl Observation {
    pub fn start(host: &Host) -> Result<Self> {
        let metrics = metrics(host)?;
        let growth = match &host.bucket {
            Bucket::Directory(path) if metrics.is_empty() => Some(directory_bytes(path)?),
            _ => None,
        };
        Ok(Self {
            log_start: fs::metadata(host.root.path().join("server.log"))?.len(),
            metrics,
            wire: host.bucket_requests(),
            growth,
            peak_kib: None,
            heads: Vec::new(),
            refused: BTreeMap::new(),
        })
    }

    pub fn measure(&mut self, host: &Host, cfg: Config, start: Instant) -> Result<()> {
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
        let status =
            fs::read_to_string(format!("/proc/{}/status", host.child.id())).unwrap_or_default();
        self.peak_kib = status
            .lines()
            .find(|s| s.starts_with("VmHWM:"))
            .and_then(|s| s.split_whitespace().nth(1)?.parse().ok());
        self.wire = self
            .wire
            .zip(host.bucket_requests())
            .map(|(a, b)| b.since(a));
        let mut after = metrics(host)?;
        for (key, value) in &mut after {
            *value -= self.metrics.get(key).copied().unwrap_or_default();
        }
        self.metrics = after;
        Ok(())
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
        let first_daemon_saves: Vec<_> = agents
            .iter()
            .filter(|agent| has_daemon(agent))
            .map(|agent| agent.samples.first().map(|(_, ms)| ms.round()))
            .collect();
        eprintln!("   first save of each daemon, ms {first_daemon_saves:?}");
        let completed: Vec<_> = agents.iter().map(|a| a.samples.len()).collect();
        let unfinished: u64 = agents.iter().map(|a| a.unfinished).sum();
        let per_save = |v: Option<f64>| v.filter(|_| saves > 0).map(|n| n / saves as f64);
        let slowest = completed.iter().min().unwrap();
        let fastest = completed.iter().max().unwrap();
        let peak = self.peak_kib.map_or("n/a".into(), |n| format!("{n} KiB"));
        let cost = |v| per_save(v).map_or("n/a".into(), |n| format!("{n:.2}"));
        eprintln!(
            "   unfinished {unfinished}, refused {:?}, completed {slowest}..{fastest}, peak {peak}",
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
            "binary":tandem_bin_path(), "config":cfg, "daemons":DAEMONS, "cold_verified":true,
            "operations":stats, "first_daemon_save_ms":first_daemon_saves, "unfinished":unfinished, "refusals":self.refused,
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
fn has_daemon(agent: &Agent) -> bool {
    agent.edit.agent < DAEMONS
}

fn operations(cfg: Config, agents: &[Agent]) -> BTreeMap<&'static str, Outcomes> {
    let all = |_: &Agent| true;
    [
        ("save", Kind::Save, all as fn(&Agent) -> bool),
        ("save http", Kind::Save, |agent| !has_daemon(agent)),
        ("save daemon", Kind::Save, has_daemon),
        ("land", Kind::Land, all),
        ("read", Kind::Read, all),
    ]
    .map(|(name, kind, among)| {
        let times: Vec<_> = agents
            .iter()
            .filter(|agent| among(agent))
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
