mod daemon;
mod observe;
mod recover;
mod usage;

use std::collections::BTreeMap;
use std::mem::ManuallyDrop;
use std::sync::OnceLock;

use jj_tandem_benchmarks::{due, offered, Edit, Kind};
use jj_tandem_protocol::forge::LandResponse;

use super::*;
use daemon::Daemon;

/// How many agents start at a time. More would measure their start, not load.
const START_TOGETHER: usize = 8;

#[derive(Clone, Copy, Serialize)]
struct Config {
    agents: u64,
    /// The first ones of the agents; the others use HTTP.
    daemons: u64,
    repos: u64,
    seconds: u64,
    idle_seconds: u64,
    rate: u64,
    seed: u64,
}

struct Agent {
    edit: Edit,
    url: String,
    daemon: Option<Daemon>,
    commit: String,
    lands: Vec<(Edit, String)>,
    samples: Vec<(Kind, f64)>,
    unfinished: u64,
    /// Why it stopped before the end.
    failure: Option<String>,
    warnings: Vec<String>,
}

impl Agent {
    fn perform(&mut self, http: &Client, kind: Kind, end: Instant) -> Result<()> {
        let edit = self.edit;
        match kind {
            Kind::Save => {
                let next = Edit {
                    round: edit.round + 1,
                    ..edit
                };
                let commit = if let Some(daemon) = &self.daemon {
                    daemon.save(next, end)?
                } else {
                    let request = SnapshotRequest {
                        expected_version: Some(edit.round),
                        base_rev: Some("main".into()),
                        description: Some(next.name()),
                        sparse_paths: None,
                        changes: next
                            .files()
                            .map(|f| upsert(next.path(f), &next.bytes(f)))
                            .collect(),
                    };
                    let snapshot: SnapshotResponse = http
                        .post(format!(
                            "{}/api/workspaces/agent-{}/snapshot",
                            self.url, edit.agent
                        ))
                        .json(&request)
                        .send()?
                        .error_for_status()?
                        .json()?;
                    ensure!(
                        snapshot.shard_version == next.round,
                        "unexpected version for {}",
                        next.name()
                    );
                    snapshot.commit_id
                };
                ensure!(commit != self.commit, "duplicated save {}", next.name());
                self.commit = commit;
                self.edit = next;
            }
            Kind::Land => {
                let response: LandResponse = http
                    .post(format!("{}/api/land", self.url))
                    .json(&LandRequest {
                        source: self.commit.clone(),
                        target_bookmark: Some("main".into()),
                        message: Some(edit.name()),
                        allow_conflicts: None,
                    })
                    .send()?
                    .error_for_status()?
                    .json()?;
                self.lands.push((edit, response.landed_commit_id));
            }
            Kind::Read => {
                let bytes = http
                    .get(format!(
                        "{}/api/files/{}?rev={}",
                        self.url,
                        edit.path(0),
                        self.commit
                    ))
                    .send()?
                    .error_for_status()?
                    .bytes()?;
                ensure!(bytes == edit.bytes(0), "wrong read for {}", edit.name());
            }
        }
        Ok(())
    }

    fn start(host: &Host, cfg: Config, proxy: &str, places: &Path, agent: u64) -> Result<Self> {
        let repo = format!("fleet-{}", agent % cfg.repos);
        let name = format!("agent-{agent}");
        // Daemons repeat a refused request on their own. The proxy does it for
        // the HTTP agents.
        let daemon = if agent < cfg.daemons {
            let url = format!("{}/{repo}", host.origin);
            Some(Daemon::start(&places.join(&name), &url, &name)?)
        } else {
            None
        };
        let mut worker = Self {
            edit: Edit::new(cfg.seed, agent, 0),
            url: format!("{proxy}/repos/{repo}"),
            daemon,
            commit: String::new(),
            lands: Vec::new(),
            samples: Vec::new(),
            unfinished: 0,
            failure: None,
            warnings: Vec::new(),
        };
        let deadline = Instant::now() + Duration::from_secs(60);
        worker.perform(&host.http, Kind::Save, deadline)?;
        Ok(worker)
    }

    /// Work until the end or the first error.
    fn run(&mut self, cfg: Config, http: &Client, start: Instant) {
        self.failure = self
            .drive(cfg, http, start)
            .err()
            .map(|error| format!("agent-{}: {error:#}", self.edit.agent));
        if let Some(daemon) = &self.daemon {
            self.warnings = daemon.warnings(start + Duration::from_secs(cfg.seconds));
        }
    }

    fn drive(&mut self, cfg: Config, http: &Client, start: Instant) -> Result<()> {
        let mut kind = Kind::Save;
        let end = start + Duration::from_secs(cfg.seconds);
        let id = self.edit.agent;
        for slot in 0.. {
            let intended = if cfg.rate == 0 {
                Instant::now()
            } else {
                start + due(id, cfg.agents, slot, cfg.rate)
            };
            if intended >= end {
                break;
            }
            if let Some(wait) = intended.checked_duration_since(Instant::now()) {
                thread::sleep(wait);
            }
            if Instant::now() >= end {
                break;
            }
            self.unfinished = 1;
            let response = self.perform(http, kind, end);
            let now = Instant::now();
            // The host is killed at the deadline, including outstanding calls.
            // A late success is still in the recovery ledger.
            if now >= end {
                break;
            }
            response.with_context(|| format!("{kind:?} after {}", self.edit.name()))?;
            self.samples
                .push((kind, (now - intended).as_secs_f64() * 1000.));
            self.unfinished = 0;
            kind = if kind == Kind::Save {
                self.edit.after_save()
            } else {
                Kind::Save
            };
        }
        if cfg.rate > 0 {
            self.unfinished =
                offered(id, cfg.agents, cfg.seconds, cfg.rate) - self.samples.len() as u64;
        }
        Ok(())
    }
}

pub(super) fn run(host: &mut Host) -> Result<Value> {
    let agents = env_number("TANDEM_BENCH_FLEET_AGENTS", 100)?;
    let cfg = Config {
        agents,
        daemons: env_number("TANDEM_BENCH_FLEET_DAEMONS", agents.min(4))?,
        repos: env_number("TANDEM_BENCH_FLEET_REPOS", 1)?,
        seconds: env_number("TANDEM_BENCH_FLEET_SECS", 60)?,
        idle_seconds: env_number("TANDEM_BENCH_FLEET_IDLE_SECS", 20)?,
        rate: env_number("TANDEM_BENCH_FLEET_RATE", 0)?,
        seed: env_number("TANDEM_BENCH_FLEET_SEED", 42)?,
    };
    ensure!(
        cfg.daemons <= cfg.agents && (1..=cfg.agents).contains(&cfg.repos) && cfg.seconds > 0,
        "fleet requires at most as many daemons as agents, 1..=agents repositories and positive seconds"
    );
    run_seed(host, cfg).with_context(|| format!("fleet seed {}", cfg.seed))
}

fn run_seed(host: &mut Host, cfg: Config) -> Result<Value> {
    let proxy = ClientProxy::fleet(&host.origin)?;
    for repo in 0..cfg.repos {
        // Dropping it would delete it from a real bucket.
        ManuallyDrop::new(host.create_repository(&format!("fleet-{repo}"))?).seed(1)?;
    }
    // On a real fleet, the daemons do not write to the disk of the server.
    let places = match std::env::var_os("TANDEM_BENCH_FLEET_DAEMON_DIR") {
        Some(dir) => TempDir::new_in(dir)?,
        None => TempDir::new_in(host.root.path())?,
    };
    let mut agents = start_agents(host, cfg, &proxy.origin, places.path())?;
    eprintln!("   {} agents, {} daemons", cfg.agents, cfg.daemons);

    host.set_distance(true);
    let pids = usage::Pids {
        server: host.child.id(),
        daemons: agents
            .iter()
            .filter_map(|agent| Some(agent.daemon.as_ref()?.pid()))
            .collect(),
    };
    let idle = observe::idle(host, cfg, &pids)?;
    let mut observation = observe::Observation::start(host)?;
    proxy.take_refusals();
    let barrier = Barrier::new(agents.len() + 1);
    let clock = OnceLock::new();
    let client = host.http.clone();
    let measured = thread::scope(|scope| -> Result<()> {
        for agent in &mut agents {
            scope.spawn(|| {
                barrier.wait();
                agent.run(cfg, &client, *clock.get_or_init(Instant::now));
            });
        }
        barrier.wait();
        let start = *clock.get_or_init(Instant::now);
        let measured = observation.measure(host, cfg, &pids, start);
        observation.refused = proxy.take_refusals();
        host.child.kill()?;
        host.child.wait()?;
        measured
    });
    for agent in &mut agents {
        agent.daemon.take();
    }
    drop(proxy);
    host.set_distance(false);
    let mut used = observation.bucket_used();
    let mut report = observation.report(host, cfg, &agents)?;
    report["idle"] = idle;
    report["recovery"] = recover::check(host, cfg, &agents)?;
    if matches!(host.bucket, Bucket::S3) {
        for repo in 0..cfg.repos {
            host.purge(&format!("fleet-{repo}"))?;
        }
    }
    used.add(&host.metrics_page()?);
    eprintln!("   bucket in the whole run: {used}");
    report["bucket_total"] = json!(used);
    measured?;
    let failed = agents.iter().filter(|a| a.failure.is_some()).count();
    ensure!(failed == 0, "{failed} agents stopped with an error");
    Ok(report)
}

fn start_agents(host: &Host, cfg: Config, proxy: &str, places: &Path) -> Result<Vec<Agent>> {
    let ids: Vec<_> = (0..cfg.agents).collect();
    let mut agents = Vec::new();
    for ids in ids.chunks(START_TOGETHER) {
        agents.extend(thread::scope(|scope| {
            let starts: Vec<_> = ids
                .iter()
                .map(|id| scope.spawn(move || Agent::start(host, cfg, proxy, places, *id)))
                .collect();
            starts
                .into_iter()
                .zip(ids)
                .map(|(start, id)| {
                    let agent = start.join().expect("an agent panicked");
                    agent.with_context(|| format!("start agent-{id}"))
                })
                .collect::<Result<Vec<_>>>()
        })?);
    }
    Ok(agents)
}
