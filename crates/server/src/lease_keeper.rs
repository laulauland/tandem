//! The thread that runs the machine of [`lease`](crate::lease): it has the clock,
//! the bucket, and the [`Guard`] that all other bucket calls of this host obey.

use std::fs;
use std::path::Path;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use jj_tandem_repository::HostResources;
use jj_tandem_storage::guard::{now, Guard};
use jj_tandem_storage::metrics::Metrics;
use jj_tandem_storage::{CasError, ObjectStore};
use tokio::sync::watch;

use crate::lease::{step, Effect, Event, Identity, State, Stored, LEASE_KEY};

/// What the rest of the host needs to know of the lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    Standby,
    /// `since`: the last sign of the server before this one, or our first look.
    Active {
        since: Duration,
    },
    Lost,
    Released,
}

pub(crate) struct Keeper {
    phase: watch::Receiver<Phase>,
    stop: mpsc::Sender<()>,
}

impl Keeper {
    /// Try to get the lease of the bucket `spec`, and keep it. `had_lease`: this
    /// server had it before it started itself again.
    pub fn start(
        spec: &str,
        host_dir: &Path,
        host: &HostResources,
        had_lease: bool,
    ) -> Result<Self> {
        let actor = Actor {
            spec: spec.into(),
            bucket: None,
            had_lease,
            limit: Guard::closed(),
            guard: host.guard.clone(),
            metrics: host.metrics.clone(),
            me: Identity {
                server: server_id(host_dir)?,
                process: crate::random_id()?,
            },
        };
        let (phase_tx, phase) = watch::channel(Phase::Standby);
        let (stop, stopped) = mpsc::channel();
        std::thread::Builder::new()
            .name("lease".into())
            .spawn(move || actor.run(&phase_tx, &stopped))
            .context("start the lease thread")?;
        Ok(Self { phase, stop })
    }

    /// For a bucket that is part of the locked data directory.
    pub fn not_needed() -> Self {
        let since = now();
        Self {
            phase: watch::channel(Phase::Active { since }).1,
            stop: mpsc::channel().0,
        }
    }

    /// Wait until this server is active. Gives the start of the wait.
    pub async fn active(&self) -> Duration {
        let mut phase = self.phase.clone();
        loop {
            if let Phase::Active { since } = *phase.borrow_and_update() {
                return since;
            }
            if phase.changed().await.is_err() {
                std::future::pending().await
            }
        }
    }

    pub async fn lost(&self) {
        let mut phase = self.phase.clone();
        if phase.wait_for(|phase| *phase == Phase::Lost).await.is_err() {
            std::future::pending().await
        }
    }

    /// Give the lease back, so that another server need not wait for its end.
    pub async fn release(mut self) {
        let _ = self.stop.send(());
        // An error means that the thread is at its end.
        let _ = self.phase.wait_for(|phase| *phase == Phase::Released).await;
    }
}

struct Actor {
    spec: String,
    /// `None` until the bucket is there.
    bucket: Option<Arc<dyn ObjectStore>>,
    /// Then the bucket has the object of the lease, because nobody deletes it.
    had_lease: bool,
    /// The guard of `bucket`: the time for one call.
    limit: Guard,
    guard: Guard,
    metrics: Metrics,
    me: Identity,
}

impl Actor {
    fn run(mut self, phase: &watch::Sender<Phase>, stopped: &mpsc::Receiver<()>) {
        let mut state = State::START;
        let mut effect = Effect::Read { at: now() };
        let mut since = now();
        // The last answer of the bucket, for the log.
        let mut seen: Option<Stored> = None;
        let mut is_stopping = false;
        loop {
            let at = match &effect {
                Effect::Read { at } | Effect::Write { at, .. } => *at,
                Effect::Done => return,
            };
            let wait = at.saturating_sub(now());
            let event = if is_stopping {
                std::thread::sleep(wait);
                self.call(&state, &effect)
            } else if stopped.recv_timeout(wait) == Err(mpsc::RecvTimeoutError::Timeout) {
                self.call(&state, &effect)
            } else {
                is_stopping = true;
                Event::Stop
            };
            if let Event::Read { stored, .. } = &event {
                let epoch = |stored: &Option<Stored>| stored.as_ref().map(|s| s.record.epoch);
                if let (State::Waiting { .. }, Some(Stored { record, .. })) = (&state, stored) {
                    if record.held && epoch(&seen) != epoch(stored) {
                        tracing::info!(
                            epoch = record.epoch,
                            server = %record.server,
                            "lease: another server had it last; standing by"
                        );
                    }
                }
                seen.clone_from(stored);
            }
            if let Event::Unclear { .. } = event {
                if state.deadline().is_some() {
                    self.metrics.lease_renewal_failed();
                }
                tracing::warn!(time_left = ?self.guard.time_left(), "lease: a call failed");
            }

            let is_answer = matches!(event, Event::Written { .. });
            let (next, next_effect) = step(&self.me, state.clone(), now(), event);
            if is_answer && matches!(next, State::Waiting { .. }) {
                tracing::warn!("lease: the bucket is too slow to keep the lease");
            }
            if let State::Waiting { unchanged } = &next {
                since = unchanged.as_ref().map_or(since, |(_, since)| *since);
            }
            // Closed before the release is sent, and open before anybody hears
            // that this server is active.
            self.guard.set(next.deadline());
            self.report(&state, &next, seen.as_ref());
            let next_phase = match &next {
                State::Waiting { .. } => Phase::Standby,
                State::Held(_) => Phase::Active { since },
                State::Releasing(_) => *phase.borrow(),
                State::Lost(_) => Phase::Lost,
                State::Released => Phase::Released,
            };
            phase.send_if_modified(|phase| std::mem::replace(phase, next_phase) != next_phase);
            (state, effect) = (next, next_effect);
        }
    }

    /// One log line for each change of the role, with its cause.
    fn report(&self, before: &State, after: &State, seen: Option<&Stored>) {
        match (before, after) {
            (State::Waiting { .. }, State::Held(holding)) => {
                let cause = match seen.map(|stored| &stored.record) {
                    None => "no server had it",
                    Some(record) if !record.held => "the last server released it",
                    Some(record) if record.server == self.me.server => {
                        "the last process on this data directory had it"
                    }
                    Some(_) => "the last server did not renew it",
                };
                let epoch = holding.stored.record.epoch;
                self.metrics.lease_taken(epoch);
                tracing::info!(epoch, cause, "lease: this server is active");
            }
            (State::Held(_), State::Lost(cause)) => {
                tracing::error!(cause, "lease: this server is not active any more");
            }
            (State::Held(_), State::Releasing(_)) => {
                tracing::info!(cause = "this server stops", "lease: released");
            }
            _ => {}
        }
    }

    fn call(&mut self, state: &State, effect: &Effect) -> Event {
        let sent = now();
        self.limit.set(Some(sent + state.call_time(effect)));
        let result = self
            .bucket()
            .and_then(|bucket| self.send(bucket.as_ref(), sent, effect));
        result.unwrap_or_else(|error| {
            tracing::debug!(error = format!("{error:#}"), "lease call failed");
            Event::Unclear { sent }
        })
    }

    fn bucket(&mut self) -> Result<Arc<dyn ObjectStore>> {
        if self.bucket.is_none() {
            let bucket = jj_tandem_storage::open(&self.spec, &self.metrics, &self.limit)
                .with_context(|| format!("open bucket {}", self.spec))?;
            self.bucket = Some(bucket);
        }
        self.bucket.clone().context("the bucket is open")
    }

    fn send(&self, bucket: &dyn ObjectStore, sent: Duration, effect: &Effect) -> Result<Event> {
        match effect {
            Effect::Read { .. } => self.read(bucket).map(|stored| Event::Read {
                started: sent,
                ended: now(),
                stored,
            }),
            Effect::Write {
                record, expected, ..
            } => {
                let bytes = serde_json::to_vec(record).expect("a lease record is JSON");
                match bucket.compare_and_put(LEASE_KEY, &bytes, expected.as_deref()) {
                    Ok(etag) => Ok(Event::Written {
                        sent,
                        stored: Stored {
                            record: record.clone(),
                            etag,
                        },
                    }),
                    Err(CasError::Conflict) => Ok(Event::Conflict),
                    Err(CasError::Other(error)) => Err(error),
                }
            }
            Effect::Done => unreachable!("the actor ends"),
        }
    }

    fn read(&self, bucket: &dyn ObjectStore) -> Result<Option<Stored>> {
        let Some((bytes, etag)) = bucket.get_with_etag(LEASE_KEY)? else {
            // Perhaps the disk of the bucket is not mounted.
            ensure!(!self.had_lease, "this is not the bucket that had the lease");
            return Ok(None);
        };
        let record =
            serde_json::from_slice(&bytes).with_context(|| format!("decode {LEASE_KEY}"))?;
        Ok(Some(Stored { record, etag }))
    }
}

/// Be the only server with the data directory of `dir`, in each mode and with
/// each bucket: the lease and the claims of writers count on it.
pub(crate) fn hold_data_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    // This directory can be in a workspace. A copy of the id in another
    // workspace could take the lease from a live server.
    fs::write(dir.join(".gitignore"), "*\n")
        .with_context(|| format!("write {}/.gitignore", dir.display()))?;
    jj_tandem_storage::hold_cache_root(dir)
}

/// The id of the server that holds the data directory of `dir`.
fn server_id(dir: &Path) -> Result<String> {
    let path = dir.join("server-id");
    match fs::read_to_string(&path) {
        // A stop in the middle of the write can leave an empty file.
        Ok(id) if !id.is_empty() => return Ok(id),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    }
    let id = crate::random_id()?;
    fs::write(&path, &id).with_context(|| format!("write {}", path.display()))?;
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lease::{CALL_TIME, HOLD_FOR};

    #[test]
    fn a_directory_keeps_its_server_id_out_of_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("new/data");
        hold_data_dir(&data_dir).unwrap();
        let id = server_id(&data_dir).unwrap();
        assert_eq!(server_id(&data_dir).unwrap(), id);
        // As a stop in the middle of the write leaves it.
        assert_eq!(
            fs::read_to_string(data_dir.join(".gitignore")).unwrap(),
            "*\n"
        );
        fs::write(data_dir.join("server-id"), "").unwrap();
        let next = server_id(&data_dir).unwrap();
        assert!(!next.is_empty() && next != id);
    }

    #[tokio::test]
    async fn a_release_ends_after_the_bucket_has_it() {
        let dir = tempfile::tempdir().unwrap();
        let (limit, guard, metrics) = (Guard::closed(), Guard::closed(), Metrics::default());
        let (called, calls) = mpsc::channel();
        limit.pause_before_calls({
            let limit = limit.clone();
            move |_, _| {
                let _ = called.send(limit.time_left().unwrap());
                std::thread::sleep(Duration::from_millis(200));
            }
        });
        let actor = Actor {
            spec: dir.path().to_str().unwrap().into(),
            bucket: None,
            had_lease: false,
            limit,
            guard: guard.clone(),
            metrics: metrics.clone(),
            me: Identity {
                server: "server".into(),
                process: "process".into(),
            },
        };
        let (phase_tx, phase) = watch::channel(Phase::Standby);
        let (stop, stopped) = mpsc::channel();
        std::thread::spawn(move || actor.run(&phase_tx, &stopped));
        let keeper = Keeper { phase, stop };

        keeper.active().await;
        for expected in [CALL_TIME, HOLD_FOR] {
            let limit = calls.recv().unwrap();
            assert!(limit <= expected && limit + Duration::from_secs(1) > expected);
        }
        assert!(guard.is_open());
        assert!(metrics
            .render(Default::default())
            .contains("tandem_lease_epoch 1"));
        keeper.release().await;
        assert!(!guard.is_open());
        let record = fs::read_to_string(dir.path().join(LEASE_KEY)).unwrap();
        assert!(record.contains(r#""held":false"#), "{record}");
        assert!(metrics
            .render(Default::default())
            .contains("tandem_lease_renewal_failures_total 0"));
    }
}
