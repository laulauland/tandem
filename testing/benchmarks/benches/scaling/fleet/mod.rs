mod daemon;
mod observe;
mod recover;

use std::collections::BTreeMap;
use std::sync::OnceLock;

use jj_tandem_benchmarks::{due, offered, Edit, Kind};
use jj_tandem_protocol::forge::LandResponse;

use super::*;
use daemon::Daemon;

const DAEMONS: u64 = 4;

#[derive(Clone, Copy, Serialize)]
struct Config {
    agents: u64,
    repos: u64,
    seconds: u64,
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
    let cfg = Config {
        agents: env_number("TANDEM_BENCH_FLEET_AGENTS", 100)?,
        repos: env_number("TANDEM_BENCH_FLEET_REPOS", 1)?,
        seconds: env_number("TANDEM_BENCH_FLEET_SECS", 60)?,
        rate: env_number("TANDEM_BENCH_FLEET_RATE", 0)?,
        seed: env_number("TANDEM_BENCH_FLEET_SEED", 42)?,
    };
    ensure!(
        cfg.agents >= DAEMONS && (1..=cfg.agents).contains(&cfg.repos) && cfg.seconds > 0,
        "fleet requires >=4 agents, 1..=agents repositories and positive seconds"
    );
    run_seed(host, cfg).with_context(|| format!("fleet seed {}", cfg.seed))
}

fn run_seed(host: &mut Host, cfg: Config) -> Result<Value> {
    let proxy = ClientProxy::fleet(&host.origin)?;
    for repo in 0..cfg.repos {
        host.create_repository(&format!("fleet-{repo}"))?.seed(1)?;
    }
    let mut agents = Vec::new();
    for agent in 0..cfg.agents {
        let repo = format!("fleet-{}", agent % cfg.repos);
        let name = format!("agent-{agent}");
        let daemon = if agent < DAEMONS {
            Some(Daemon::start(
                &host.root.path().join(&name),
                &format!("{}/{repo}", proxy.origin),
                &name,
            )?)
        } else {
            None
        };
        let mut worker = Agent {
            edit: Edit::new(cfg.seed, agent, 0),
            daemon,
            url: format!("{}/repos/{repo}", proxy.origin),
            commit: String::new(),
            lands: Vec::new(),
            samples: Vec::new(),
            unfinished: 0,
        };
        worker
            .perform(
                &host.http,
                Kind::Save,
                Instant::now() + Duration::from_secs(30),
            )
            .with_context(|| format!("warm-up {name}"))?;
        agents.push(worker);
    }

    host.set_distance(true);
    let mut observation = observe::Observation::start(host)?;
    proxy.take_refusals();
    let barrier = Barrier::new(agents.len() + 1);
    let clock = OnceLock::new();
    let client = host.http.clone();
    let workload = thread::scope(|scope| -> Result<()> {
        let workers: Vec<_> = agents
            .iter_mut()
            .map(|agent| {
                scope.spawn(|| {
                    barrier.wait();
                    agent.drive(cfg, &client, *clock.get_or_init(Instant::now))
                })
            })
            .collect();
        barrier.wait();
        let start = *clock.get_or_init(Instant::now);
        let measured = observation.measure(host, cfg, start);
        observation.refused = proxy.take_refusals();
        host.child.kill()?;
        host.child.wait()?;
        for worker in workers {
            worker.join().expect("agent panicked")?;
        }
        measured
    });
    for agent in &mut agents {
        agent.daemon.take();
    }
    drop(proxy);
    host.set_distance(false);
    let report = observation.report(host, cfg, &agents);
    recover::check(host, cfg, &agents)?;
    workload?;
    report
}
