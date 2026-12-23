//! Runs the publishes of one repository in groups, as [`super::lane`] says.
//!
//! There is no thread of its own. Each caller waits in [`Repository::publish`],
//! and the first member of a group does the work for all of its members.
//!
//! The members plan one after the other on one [`Draft`]. So the result is the
//! same as if they had come one by one, but the bucket sees one index write.

use anyhow::{anyhow, bail, Context as _, Result};
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::OperationId;
use jj_lib::repo::ReadonlyRepo;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::AtomicUsize;
use std::sync::{mpsc, Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::lane::{
    self, Answer, Effect, Event, Failure, Index, Lane, Limits, Peer, Refusal, Step, Ticket,
};
use super::places::PublishPlace;
use super::restorable::RestorableHeads;
use super::settle::HeadChange;
use super::{CrashWindow, HeadsMetadata, HeadsState, HostBusy, Repository, RepositoryLockGuard};
use jj_tandem_storage::metrics::PublishMetrics;
use jj_tandem_storage::BucketUnavailable;

/// One identity cannot fill the queue alone. See [`super::places`] for the limit
/// of the host.
const LIMITS: Limits = Limits {
    group: 32,
    waiting: 256,
    waiting_per_identity: 128,
};

/// The time between two log lines about a queue that is full.
const OVERLOAD_LOG_INTERVAL: Duration = Duration::from_secs(10);

/// A step that takes longer gets a line in the log.
const SLOW_STEP: Duration = Duration::from_secs(10);

/// The heads as a group will leave them. A plan changes the draft only when it
/// cannot fail any more.
pub(super) struct Draft {
    /// The version that the bucket has. The group commits the next one.
    pub version: u64,
    /// The heads before the group.
    before: Vec<OperationId>,
    /// Sorted. At first `before`, and what only a workspace record names.
    heads: Vec<OperationId>,
    pub workspace_heads: BTreeMap<String, String>,
    /// The operations of this group, in the order of their plans.
    arriving: Vec<OperationId>,
    /// The repository at `heads`, if something has loaded it.
    pub repo: Option<Arc<ReadonlyRepo>>,
}

impl Draft {
    pub(super) fn heads(&self) -> &[OperationId] {
        &self.heads
    }

    /// Whether an earlier member of the group has brought this operation.
    pub(super) fn has_arrived(&self, id: &OperationId) -> bool {
        self.arriving.contains(id)
    }

    /// Add an uploaded operation. It takes the place of its parents and of
    /// nothing else.
    pub(super) fn add(&mut self, new: OperationId, parents: &[OperationId]) {
        self.heads.retain(|head| !parents.contains(head));
        self.heads.push(new.clone());
        self.heads.sort();
        self.heads.dedup();
        self.arriving.push(new);
        self.repo = None;
    }

    /// Take in a head that only a workspace record names.
    pub(super) fn add_lost(&mut self, lost: OperationId) {
        self.heads.push(lost);
        self.heads.sort();
        self.heads.dedup();
        self.repo = None;
    }

    /// Put an operation of the server on top of all heads.
    pub(super) fn replace(&mut self, repo: Arc<ReadonlyRepo>) {
        self.heads = vec![repo.op_id().clone()];
        self.arriving.push(repo.op_id().clone());
        self.repo = Some(repo);
    }
}

/// Where in its group a publish is planned.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Turn {
    /// The server makes the operation, on top of the heads. Such publishes
    /// form a chain that needs no merge.
    Intent,
    /// A client made the operation, on heads that it saw earlier.
    Upload,
}

type Plan = Box<dyn Fn(&Repository, &mut Draft) + Send + Sync>;

struct Member {
    turn: Turn,
    plan: Plan,
    arrived: Instant,
    signal: mpsc::Sender<Signal>,
}

enum Signal {
    Lead(Vec<Ticket>),
    /// The group has ended, with these heads in the bucket.
    Done(Result<Arc<HeadsState>>),
}

/// What a group reached, for the members that get their answer now.
enum Outcome {
    /// The group goes on.
    Open,
    /// These heads are in the bucket.
    Committed(Arc<HeadsState>),
    Failed(anyhow::Error),
}

pub(super) struct PublishLane {
    inner: Mutex<Inner>,
    /// How many places of the host this repository has.
    places: Arc<AtomicUsize>,
}

struct Inner {
    lane: Lane,
    next: Ticket,
    members: BTreeMap<Ticket, Arc<Member>>,
    metrics: PublishMetrics,
    /// The group in progress, if there is one.
    clock: Option<Clock>,
    overload_logged: Option<Instant>,
}

/// Since when a group and its step run.
struct Clock {
    group: Instant,
    step: Instant,
    /// Whether the log has this step as a slow one.
    is_reported: bool,
}

impl Clock {
    fn start(now: Instant) -> Self {
        Self {
            group: now,
            step: now,
            is_reported: false,
        }
    }
}

impl PublishLane {
    pub(super) fn new(metrics: PublishMetrics) -> Self {
        // From the start, because an alert sees only the growth of a series.
        for reason in REFUSALS {
            metrics.rejected(reason, 0);
        }
        Self {
            inner: Mutex::new(Inner {
                lane: Lane::new(LIMITS),
                next: 0,
                members: BTreeMap::new(),
                metrics,
                clock: None,
                overload_logged: None,
            }),
            places: Arc::default(),
        }
    }

    /// How many publishes wait for the group in progress.
    #[cfg(test)]
    pub(super) fn waiting(&self) -> usize {
        self.inner().lane.waiting()
    }

    /// No code panics under this lock.
    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn arrive(&self, peer: Peer, member: Member) {
        let mut inner = self.inner();
        let ticket = inner.next;
        inner.next += 1;
        inner.members.insert(ticket, Arc::new(member));
        inner.take(Event::Arrive { ticket, peer }, Outcome::Open);
    }
}

impl Inner {
    /// Give `event` to the state machine and do what it asks for. Returns the
    /// next step of the group that reported the event, if it goes on.
    fn take(&mut self, event: Event, mut outcome: Outcome) -> Option<Step> {
        let lane = std::mem::replace(&mut self.lane, Lane::new(LIMITS));
        let (lane, effects) = lane::step(lane, event);
        self.lane = lane;
        let mut next = None;
        let mut leader = None;
        for effect in effects {
            match effect {
                Effect::Start(group) => {
                    self.clock = Some(Clock::start(Instant::now()));
                    let first = group.first().and_then(|first| self.members.get(first));
                    leader = first.cloned().map(|first| (first, group));
                }
                Effect::Do(step) => {
                    if let Some(clock) = &mut self.clock {
                        (clock.step, clock.is_reported) = (Instant::now(), false);
                    }
                    next = Some(step);
                }
                Effect::Answer(tickets, answer) => {
                    if let Answer::Refused(refusal) = answer {
                        self.metrics.rejected(refusal.as_str(), tickets.len());
                        if matches!(refusal, Refusal::QueueFull | Refusal::PeerFull) {
                            self.log_overload(refusal.as_str());
                        }
                    }
                    let results = outcome.results(answer, tickets.len());
                    for (ticket, result) in tickets.iter().zip(results) {
                        if let Some(member) = self.members.remove(ticket) {
                            let _ = member.signal.send(Signal::Done(result));
                        }
                    }
                }
            }
        }
        if self.lane.busy().is_none() {
            self.clock = None;
        }
        self.metrics
            .lane(self.lane.waiting(), self.lane.is_closed());
        self.metrics
            .group(self.clock.as_ref().map(|clock| clock.group));
        if let Some((first, group)) = leader {
            let _ = first.signal.send(Signal::Lead(group));
        }
        next
    }

    /// The metrics have no label for the identity, so the log names it.
    fn log_overload(&mut self, reason: &'static str) {
        let is_due = self
            .overload_logged
            .is_none_or(|last| last.elapsed() >= OVERLOAD_LOG_INTERVAL);
        if !is_due {
            return;
        }
        self.overload_logged = Some(Instant::now());
        // When the host is full, the publishes can wait before the queue.
        let (identity, waiting) = self.lane.largest().unzip();
        tracing::warn!(
            repository = self.metrics.name(),
            reason,
            waiting = self.lane.waiting(),
            largest_identity = identity,
            largest_waiting = waiting,
            "publishes are refused"
        );
    }

    /// The step in progress and its time, once for each step that is slow.
    fn new_slow_step(&mut self) -> Option<(Step, Duration)> {
        let step = self.lane.busy()?;
        let clock = self.clock.as_mut()?;
        let elapsed = clock.step.elapsed();
        let is_new = elapsed >= SLOW_STEP && !clock.is_reported;
        clock.is_reported |= is_new;
        is_new.then_some((step, elapsed))
    }
}

impl Outcome {
    /// One result for each of `count` publishes that get `answer`.
    fn results(&mut self, answer: Answer, count: usize) -> Vec<Result<Arc<HeadsState>>> {
        let each = |result: &dyn Fn() -> Result<Arc<HeadsState>>| {
            std::iter::repeat_with(result).take(count).collect()
        };
        let busy = match answer {
            Answer::Done | Answer::Failed => None,
            Answer::Refused(Refusal::Closed) => return each(&|| Err(closed())),
            Answer::Overtaken => Some(HostBusy::Overtaken),
            Answer::Unconfirmed => Some(HostBusy::Unconfirmed),
            Answer::Refused(Refusal::QueueFull) => Some(HostBusy::QueueFull),
            Answer::Refused(Refusal::PeerFull) => Some(HostBusy::PeerFull),
            Answer::Refused(Refusal::Outage) => Some(HostBusy::Bucket(
                "nothing was published: the bucket does not answer; repeat later".to_string(),
            )),
        };
        if let Some(busy) = busy {
            return each(&|| Err(busy.clone().into()));
        }
        match std::mem::replace(self, Outcome::Open) {
            Outcome::Committed(heads) => each(&|| Ok(heads.clone())),
            Outcome::Failed(error) if count == 1 => vec![Err(error)],
            Outcome::Failed(error) => each(&|| Err(shared(&error))),
            Outcome::Open => each(&|| Err(anyhow!("a publish group ended without a result"))),
        }
    }
}

impl Step {
    fn as_str(self) -> &'static str {
        match self {
            Step::Plan => "plan",
            Step::Store => "store",
            Step::Write => "write",
            Step::Read => "read",
            Step::Apply => "apply",
        }
    }
}

/// Refused before the lane, by the host.
const HOST_FULL: &str = "host_full";

/// All reasons to refuse a publish before it is tried.
const REFUSALS: [&str; 5] = [
    Refusal::QueueFull.as_str(),
    Refusal::PeerFull.as_str(),
    Refusal::Outage.as_str(),
    Refusal::Closed.as_str(),
    HOST_FULL,
];

impl Refusal {
    const fn as_str(self) -> &'static str {
        match self {
            Refusal::QueueFull => "queue_full",
            Refusal::PeerFull => "peer_full",
            Refusal::Outage => "outage",
            Refusal::Closed => "closed",
        }
    }
}

/// The work of one group, on the thread of its first member.
struct Run<'a> {
    repository: &'a Repository,
    members: Vec<Arc<Member>>,
    /// From the first plan to the end, also when the group plans again.
    guard: Option<RepositoryLockGuard<'a>>,
    progress: Progress,
}

/// What the steps so far have made.
enum Progress {
    New,
    Planned(Draft),
    Stored(Stored),
    Committed(Arc<HeadsState>),
}

/// What an index write puts into the bucket.
struct Stored {
    published: RestorableHeads,
    next: HeadsMetadata,
}

impl Run<'_> {
    fn step(&mut self, step: Step) -> Result<Event> {
        let faults = &self.repository.faults;
        match step {
            Step::Plan => {
                let draft = self.plan()?;
                let changed = !draft.arriving.is_empty();
                self.progress = match changed {
                    true => Progress::Planned(draft),
                    false => Progress::Committed(Arc::new(HeadsState {
                        version: draft.version,
                        heads: draft.heads.iter().map(|head| head.hex()).collect(),
                        workspace_heads: draft.workspace_heads,
                        unseen_workspaces: Vec::new(),
                    })),
                };
                Ok(Event::Planned { changed })
            }
            Step::Store => {
                faults.stop_at(CrashWindow::BeforeWalWrite)?;
                let Progress::Planned(draft) = self.take_progress() else {
                    bail!("a group stores what it planned");
                };
                let stored = self.repository.store_draft(draft);
                if stored.is_err() {
                    // A lost head may have become bad since the server read it.
                    self.repository
                        .lock_heads()?
                        .take_if(|unseen| !unseen.lost.is_empty());
                }
                self.progress = Progress::Stored(stored?);
                faults.stop_at(CrashWindow::AfterWalWrite)?;
                Ok(Event::Stored)
            }
            Step::Write => {
                let stored = self.stored()?;
                let written = self
                    .repository
                    .publish_index(&stored.published, &stored.next);
                match written {
                    Ok(true) => Ok(Event::Written),
                    Ok(false) => Ok(Event::Unclear),
                    Err(error) => {
                        tracing::warn!(error = %format!("{error:#}"), "an index write failed");
                        Ok(Event::Unclear)
                    }
                }
            }
            Step::Read => {
                let stored = self.stored()?;
                let found = self
                    .repository
                    .index_after_unclear_write(stored.published.heads())
                    .context(
                        "the index write got no clear reply, so it is not known whether this was \
                         published; repeat it",
                    )?;
                if found == Index::Ours {
                    let heads = Arc::new(self.repository.get_heads_sync()?);
                    self.progress = Progress::Committed(heads);
                }
                Ok(Event::Found(found))
            }
            Step::Apply => {
                let Progress::Stored(Stored { published, next }) = self.take_progress() else {
                    bail!("a group applies what it wrote");
                };
                self.repository
                    .apply_commit(published.heads(), &next)
                    .with_context(|| {
                        format!(
                            "the bucket has committed operation {}, but this host could not apply it",
                            published.heads().join(" and ")
                        )
                    })?;
                self.repository.notify_watchers(next.version);
                self.progress = Progress::Committed(Arc::new(HeadsState {
                    version: next.version,
                    heads: published.heads().to_vec(),
                    workspace_heads: next.workspace_heads,
                    unseen_workspaces: Vec::new(),
                }));
                Ok(Event::Applied)
            }
        }
    }

    fn take_progress(&mut self) -> Progress {
        std::mem::replace(&mut self.progress, Progress::New)
    }

    fn stored(&self) -> Result<&Stored> {
        match &self.progress {
            Progress::Stored(stored) => Ok(stored),
            _ => bail!("a group writes what it stored"),
        }
    }

    fn outcome(&self) -> Outcome {
        match &self.progress {
            Progress::Committed(heads) => Outcome::Committed(heads.clone()),
            _ => Outcome::Open,
        }
    }

    fn plan(&mut self) -> Result<Draft> {
        let repository = self.repository;
        if self.guard.is_none() {
            self.guard = Some(repository.begin_publish("publish")?);
        }
        let metadata = repository.read_heads_metadata()?;
        let before = repository.op_head_ids()?;
        let mut slot = repository.lock_heads()?;
        let unseen = repository.unseen(&mut slot, &before, &metadata.workspace_heads)?;
        let mut heads = [&before[..], &unseen.lost].concat();
        drop(slot);
        heads.sort();
        heads.dedup();
        let mut draft = Draft {
            version: metadata.version,
            before,
            heads,
            workspace_heads: metadata.workspace_heads,
            arriving: Vec::new(),
            repo: None,
        };
        for member in &self.members {
            (member.plan)(repository, &mut draft);
        }
        Ok(draft)
    }
}

impl Repository {
    /// Name this repository in the metrics of its host.
    pub fn with_name(mut self, name: &str) -> Self {
        self.lane = PublishLane::new(self.host.metrics.publisher(name));
        self
    }

    /// A place for one request that will wait in the lane. It is taken before
    /// the request gets a thread or memory for its body.
    pub fn admit_publish(&self) -> Result<PublishPlace, HostBusy> {
        let place = self.host.publish_places.take(&self.lane.places);
        place.ok_or_else(|| {
            let mut inner = self.lane.inner();
            inner.metrics.rejected(HOST_FULL, 1);
            inner.log_overload(HOST_FULL);
            HostBusy::HostFull
        })
    }

    /// Log the step in progress if it is slow. The thread that runs it may hang,
    /// so another one must call this from time to time.
    pub fn report_slow_step(&self) {
        let mut inner = self.lane.inner();
        if let Some((step, elapsed)) = inner.new_slow_step() {
            tracing::warn!(
                repository = inner.metrics.name(),
                phase = step.as_str(),
                elapsed_ms = elapsed.as_millis() as u64,
                "a step of a publish group is slow"
            );
        }
    }

    /// Plan a change of the operation heads, and commit it together with the
    /// publishes that wait at the same time. Returns when the bucket has it.
    ///
    /// `plan` runs again each time that the heads moved below it. An error of
    /// the plan is the answer to this caller only.
    pub(super) fn publish<T: Send + 'static>(
        &self,
        peer: Peer,
        turn: Turn,
        plan: impl Fn(&Repository, &mut Draft) -> Result<T> + Send + Sync + 'static,
    ) -> Result<(T, Arc<HeadsState>)> {
        let planned = Arc::new(Mutex::new(None));
        let slot = planned.clone();
        let (signal, signals) = mpsc::channel();
        self.lane.arrive(
            peer,
            Member {
                turn,
                plan: Box::new(move |repository, draft| {
                    let result = plan(repository, draft);
                    *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(result);
                }),
                arrived: Instant::now(),
                signal,
            },
        );
        let committed = loop {
            match signals.recv().context("the publish lane lost a member")? {
                Signal::Lead(group) => self.lead(&group),
                Signal::Done(result) => break result?,
            }
        };
        let planned = planned
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .context("a group ended without the plan of a member")??;
        Ok((planned, committed))
    }

    fn lead(&self, group: &[Ticket]) {
        let mut members: Vec<Arc<Member>> = {
            let inner = self.lane.inner();
            let started = Instant::now();
            let member = |ticket| inner.members.get(ticket).cloned();
            let members = group.iter().filter_map(member);
            let admitted = members.inspect(|member| {
                let waited = started.duration_since(member.arrived);
                inner.metrics.waited(waited);
                tracing::debug!(
                    admission_wait_ms = waited.as_millis() as u64,
                    queue_depth = inner.lane.waiting(),
                    "publish admitted"
                );
            });
            admitted.collect()
        };
        members.sort_by_key(|member| member.turn);
        let run = Run {
            repository: self,
            members,
            guard: None,
            progress: Progress::New,
        };
        // The panic drops the lock of the repository on its way, and so poisons
        // it. Everybody gets an answer, this caller too.
        let step = Cell::new(Step::Plan);
        if catch_unwind(AssertUnwindSafe(|| self.run_group(run, &step))).is_err() {
            let step = step.get();
            tracing::error!(phase = step.as_str(), "a publish panicked");
            let outcome = Outcome::Failed(panicked(step));
            self.lane.inner().take(Event::Panicked, outcome);
        }
    }

    fn run_group(&self, mut run: Run<'_>, at: &Cell<Step>) {
        let mut step = Some(at.get());
        while let Some(current) = step {
            at.set(current);
            let began = Instant::now();
            let result = run.step(current);
            let elapsed = began.elapsed();
            tracing::debug!(
                phase = current.as_str(),
                duration_us = elapsed.as_micros() as u64,
                members = run.members.len(),
                "publish phase"
            );
            self.faults.panic_if_armed(current.as_str());
            let (event, outcome) = match result {
                Ok(event) => (event, run.outcome()),
                Err(error) => (Event::Failed(failure_of(&error)), Outcome::Failed(error)),
            };
            let mut inner = self.lane.inner();
            inner.metrics.phase(current.as_str(), elapsed);
            step = inner.take(event, outcome);
        }
    }

    /// Settle the heads of the draft and write what the bucket needs for them.
    fn store_draft(&self, draft: Draft) -> Result<Stored> {
        let next = HeadsMetadata {
            version: draft
                .version
                .checked_add(1)
                .context("heads version exhausted")?,
            workspace_heads: draft.workspace_heads,
        };
        let settled = self.settle_heads(&HeadChange {
            before: &draft.before,
            after: &draft.heads,
            arriving: &draft.arriving,
        });
        let hex = |heads: &[OperationId]| heads.iter().map(|head| head.hex()).collect();
        let (heads, settled): (Vec<String>, Vec<String>) = (hex(&draft.heads), hex(&settled));
        let stored = match self.faults.derived_head_wal_fault() {
            Some(error) if settled != heads => Err(error),
            _ => self.make_restorable(&settled),
        };
        let published = match stored {
            // The merge can be made again from its parents. Without it the
            // repository has several heads, which each jj client can merge.
            Err(error) if settled != heads && failure_of(&error) == Failure::Fault => {
                tracing::warn!(
                    error = %format!("{error:#}"),
                    "could not store the merged op heads; publishing them unmerged"
                );
                self.make_restorable(&heads)
            }
            result => result,
        };
        let published = published.context("write WAL entries before acknowledging head update")?;
        Ok(Stored { published, next })
    }
}

/// Only a bucket that is away fails the next groups too.
fn failure_of(error: &anyhow::Error) -> Failure {
    let is_away = matches!(error.downcast_ref(), Some(HostBusy::Bucket(_)));
    match is_away || error.is::<BucketUnavailable>() {
        true => Failure::Outage,
        false => Failure::Fault,
    }
}

/// The error of a group, for one of several members.
fn shared(error: &anyhow::Error) -> anyhow::Error {
    let message = format!("{error:#}");
    match failure_of(error) {
        Failure::Outage => HostBusy::Bucket(message).into(),
        Failure::Fault => anyhow::Error::msg(message),
    }
}

/// For who comes to a closed lane, or was in it before the index write.
fn closed() -> anyhow::Error {
    anyhow::Error::new(HostBusy::Closed).context("nothing was published")
}

/// What the members of a group know after a panic in this step.
fn panicked(step: Step) -> anyhow::Error {
    match step {
        Step::Plan | Step::Store => closed(),
        Step::Write | Step::Read => anyhow!(
            "it is not known whether this was published: the server panicked during the index \
             write; restart this server, and look before you repeat"
        ),
        Step::Apply => anyhow!(
            "this was published, but the server panicked before it had applied it; restart this \
             server, and do not repeat"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arrive(lane: &PublishLane, count: usize) {
        for _ in 0..count {
            let peer = Peer {
                identity: "greedy".to_string(),
                workspace: String::new(),
            };
            let member = Member {
                turn: Turn::Upload,
                plan: Box::new(|_, _| ()),
                arrived: Instant::now(),
                signal: mpsc::channel().0,
            };
            lane.arrive(peer, member);
        }
    }

    #[test]
    fn an_overload_is_logged_once_in_an_interval() {
        let metrics = jj_tandem_storage::metrics::Metrics::default();
        let lane = PublishLane::new(metrics.publisher("app"));
        arrive(&lane, 1 + LIMITS.waiting_per_identity);
        assert_eq!(lane.inner().overload_logged, None);
        arrive(&lane, 1);
        let first = lane.inner().overload_logged;
        assert!(first.is_some());
        arrive(&lane, 1);
        assert_eq!(lane.inner().overload_logged, first);
        let earlier = first.and_then(|first| first.checked_sub(OVERLOAD_LOG_INTERVAL));
        lane.inner().overload_logged = earlier;
        arrive(&lane, 1);
        assert!(lane.inner().overload_logged >= first);
    }

    #[test]
    fn a_closed_lane_is_no_overload() {
        let metrics = jj_tandem_storage::metrics::Metrics::default();
        let lane = PublishLane::new(metrics.publisher("app"));
        arrive(&lane, 1);
        let outcome = Outcome::Failed(panicked(Step::Plan));
        lane.inner().take(Event::Panicked, outcome);
        arrive(&lane, 1);
        assert_eq!(lane.inner().overload_logged, None);
    }

    #[test]
    fn each_slow_step_is_reported_once() {
        let metrics = jj_tandem_storage::metrics::Metrics::default();
        let lane = PublishLane::new(metrics.publisher("app"));
        let wait = |inner: &mut Inner| {
            let clock = inner.clock.as_mut().unwrap();
            clock.step = clock.step.checked_sub(SLOW_STEP).unwrap();
        };
        assert_eq!(lane.inner().new_slow_step(), None);
        arrive(&lane, 1);
        assert_eq!(lane.inner().new_slow_step(), None);
        for (step, done) in [
            (Step::Plan, Event::Planned { changed: true }),
            (Step::Store, Event::Stored),
        ] {
            let mut inner = lane.inner();
            wait(&mut inner);
            let (slow, elapsed) = inner.new_slow_step().unwrap();
            assert_eq!(slow, step);
            assert!(elapsed >= SLOW_STEP);
            assert_eq!(inner.new_slow_step(), None);
            inner.take(done, Outcome::Open);
            assert_eq!(inner.new_slow_step(), None);
        }
        let outcome = Outcome::Failed(panicked(Step::Write));
        lane.inner().take(Event::Panicked, outcome);
        assert!(lane.inner().clock.is_none());
    }
}
