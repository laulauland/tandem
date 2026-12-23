//! The order in which the publishes of one repository reach the bucket.
//!
//! One group at a time moves the operation heads. While it is on its way, the
//! next publishes wait, and then they go together: their WAL entries at the
//! same time, and one index write for all. So more load gives larger groups,
//! not more index writes.
//!
//! This module only decides. [`step`] knows no clock, no I/O and no thread;
//! [`super::group`] runs what it asks for and reports back.

use std::collections::VecDeque;

/// One waiting publish.
pub(super) type Ticket = u64;

/// How many times one plan is written while the index does not move.
const MAX_WRITES: u32 = 3;
/// How many times a group is planned again because another host moved the index.
pub(super) const MAX_PLANS: u32 = 4;

#[derive(Clone, Copy, Debug)]
pub(super) struct Limits {
    pub group: usize,
    /// For new arrivals. The members of a divided group come back above it, so
    /// up to `group - 1` more can wait.
    pub waiting: usize,
    pub waiting_per_identity: usize,
}

/// Who publishes. The workspaces of one identity take turns like everybody
/// else, but the caller chooses their names, so the limit is on the identity.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Peer {
    pub identity: String,
    pub workspace: String,
}

#[derive(Clone, Debug)]
pub(super) struct Lane {
    limits: Limits,
    /// The peers that wait, in the order of their next turn. None is empty.
    waiting: VecDeque<(Peer, VecDeque<Ticket>)>,
    /// Members of a group that failed. Each goes alone, so that each gets the
    /// result of its own publish.
    alone: VecDeque<Ticket>,
    phase: Phase,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    Busy(Group),
    /// A panic can leave local state that no later step expects.
    Closed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Group {
    members: Vec<Ticket>,
    step: Step,
    plans: u32,
    writes: u32,
}

/// What a group does now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Step {
    /// Decide the next heads from the ones that the bucket has.
    Plan,
    /// Write the WAL entries.
    Store,
    /// Compare-and-swap the index.
    Write,
    /// Read the index, because the write gave no clear result.
    Read,
    /// Move the local heads to the committed ones.
    Apply,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Event {
    Arrive {
        ticket: Ticket,
        peer: Peer,
    },
    Planned {
        changed: bool,
    },
    Stored,
    Written,
    /// The index write lost a race, or its reply did not come. Only the bucket
    /// can tell which.
    Unclear,
    Found(Index),
    Applied,
    Failed(Failure),
    Panicked,
}

/// What the bucket index holds after an unclear write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Index {
    Ours,
    Unmoved,
    Moved,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Failure {
    /// The bucket does not answer. The next group would wait for the same.
    Outage,
    /// Something in this group.
    Fault,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Effect {
    /// These go together now, and their first step is [`Step::Plan`].
    Start(Vec<Ticket>),
    /// The next step of the group in progress.
    Do(Step),
    Answer(Vec<Ticket>, Answer),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Answer {
    /// The bucket holds all that the group planned.
    Done,
    /// The step that ran last failed.
    Failed,
    /// Other hosts moved the index before each attempt.
    Overtaken,
    /// The bucket confirmed no write. A late one can still arrive.
    Unconfirmed,
    Refused(Refusal),
}

/// Why a publish did not get into a group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Refusal {
    QueueFull,
    /// This identity has its share of the queue.
    PeerFull,
    /// The bucket failed the group before it.
    Outage,
    Closed,
}

impl Lane {
    pub(super) fn new(limits: Limits) -> Self {
        Self {
            limits,
            waiting: VecDeque::new(),
            alone: VecDeque::new(),
            phase: Phase::Idle,
        }
    }

    pub(super) fn waiting(&self) -> usize {
        self.alone.len() + self.waiting.iter().map(|(_, own)| own.len()).sum::<usize>()
    }

    /// The step in progress, or `None` between groups.
    pub(super) fn busy(&self) -> Option<Step> {
        match &self.phase {
            Phase::Busy(group) => Some(group.step),
            Phase::Idle | Phase::Closed => None,
        }
    }

    pub(super) fn is_closed(&self) -> bool {
        self.phase == Phase::Closed
    }

    /// The identity with the most waiting publishes, and how many.
    pub(super) fn largest(&self) -> Option<(&str, usize)> {
        let identities = self.waiting.iter().map(|(peer, _)| peer.identity.as_str());
        identities
            .map(|identity| (identity, self.waiting_of(identity)))
            .max_by_key(|(_, waiting)| *waiting)
    }

    fn waiting_of(&self, identity: &str) -> usize {
        let own = self
            .waiting
            .iter()
            .filter(|(peer, _)| peer.identity == identity);
        own.map(|(_, tickets)| tickets.len()).sum()
    }

    fn refusal(&self, peer: &Peer) -> Option<Refusal> {
        if self.is_closed() {
            Some(Refusal::Closed)
        } else if self.waiting() >= self.limits.waiting {
            Some(Refusal::QueueFull)
        } else if self.waiting_of(&peer.identity) >= self.limits.waiting_per_identity {
            Some(Refusal::PeerFull)
        } else {
            None
        }
    }

    fn enqueue(&mut self, ticket: Ticket, peer: Peer) {
        match self.waiting.iter_mut().find(|(name, _)| *name == peer) {
            Some((_, own)) => own.push_back(ticket),
            None => self.waiting.push_back((peer, VecDeque::from([ticket]))),
        }
    }

    /// One publish of each peer in turn, until the group is full.
    fn next_group(&mut self) -> Vec<Ticket> {
        if let Some(ticket) = self.alone.pop_front() {
            return vec![ticket];
        }
        let mut members = Vec::new();
        while members.len() < self.limits.group {
            let Some((peer, mut own)) = self.waiting.pop_front() else {
                break;
            };
            members.extend(own.pop_front());
            if !own.is_empty() {
                self.waiting.push_back((peer, own));
            }
        }
        members
    }

    /// Start the next group, if anyone waits.
    fn advance(&mut self) -> Vec<Effect> {
        let members = self.next_group();
        if members.is_empty() {
            self.phase = Phase::Idle;
            return vec![];
        }
        self.phase = Phase::Busy(Group {
            members: members.clone(),
            step: Step::Plan,
            plans: 1,
            writes: 0,
        });
        vec![Effect::Start(members)]
    }

    /// Answer everyone who waits.
    fn drain(&mut self, refusal: Refusal) -> Option<Effect> {
        let mut rest: Vec<Ticket> = self.alone.drain(..).collect();
        rest.extend(self.waiting.drain(..).flat_map(|(_, own)| own));
        (!rest.is_empty()).then_some(Effect::Answer(rest, Answer::Refused(refusal)))
    }

    fn close(&mut self, members: Vec<Ticket>) -> Vec<Effect> {
        self.phase = Phase::Closed;
        let members = (!members.is_empty()).then_some(Effect::Answer(members, Answer::Failed));
        members
            .into_iter()
            .chain(self.drain(Refusal::Closed))
            .collect()
    }

    fn continue_group(&mut self, mut group: Group, event: Event) -> Vec<Effect> {
        let next = match (group.step, event) {
            (Step::Plan, Event::Planned { changed: true }) => Ok(Step::Store),
            (Step::Plan, Event::Planned { changed: false }) => Err(Answer::Done),
            (Step::Store, Event::Stored) => {
                group.writes = 1;
                Ok(Step::Write)
            }
            (Step::Write, Event::Written) => Ok(Step::Apply),
            (Step::Write, Event::Unclear) => Ok(Step::Read),
            (Step::Read, Event::Found(Index::Ours)) => Err(Answer::Done),
            (Step::Read, Event::Found(Index::Unmoved)) if group.writes < MAX_WRITES => {
                group.writes += 1;
                Ok(Step::Write)
            }
            (Step::Read, Event::Found(Index::Unmoved)) => Err(Answer::Unconfirmed),
            (Step::Read, Event::Found(Index::Moved)) if group.plans < MAX_PLANS => {
                group.plans += 1;
                Ok(Step::Plan)
            }
            (Step::Read, Event::Found(Index::Moved)) => Err(Answer::Overtaken),
            (Step::Apply, Event::Applied) => Err(Answer::Done),
            (_, Event::Failed(Failure::Outage)) => {
                let mut effects = vec![Effect::Answer(group.members, Answer::Failed)];
                effects.extend(self.drain(Refusal::Outage));
                self.phase = Phase::Idle;
                return effects;
            }
            // The index has not been written, so one bad publish cannot take
            // the others with it.
            (Step::Plan | Step::Store, Event::Failed(Failure::Fault))
                if group.members.len() > 1 =>
            {
                self.alone.extend(group.members);
                return self.advance();
            }
            (_, Event::Failed(Failure::Fault)) => Err(Answer::Failed),
            // A panic, or a report that does not belong to this step.
            _ => return self.close(group.members),
        };
        match next {
            Ok(step) => {
                group.step = step;
                self.phase = Phase::Busy(group);
                vec![Effect::Do(step)]
            }
            Err(answer) => {
                let mut effects = vec![Effect::Answer(group.members, answer)];
                effects.extend(self.advance());
                effects
            }
        }
    }
}

pub(super) fn step(mut lane: Lane, event: Event) -> (Lane, Vec<Effect>) {
    let effects = match (std::mem::replace(&mut lane.phase, Phase::Idle), event) {
        (phase, Event::Arrive { ticket, peer }) => {
            let idle = phase == Phase::Idle;
            lane.phase = phase;
            if let Some(refusal) = lane.refusal(&peer) {
                vec![Effect::Answer(vec![ticket], Answer::Refused(refusal))]
            } else {
                lane.enqueue(ticket, peer);
                if idle {
                    lane.advance()
                } else {
                    vec![]
                }
            }
        }
        (Phase::Busy(group), event) => lane.continue_group(group, event),
        (Phase::Idle | Phase::Closed, _) => lane.close(vec![]),
    };
    (lane, effects)
}

#[cfg(test)]
#[path = "lane_tests.rs"]
mod tests;
