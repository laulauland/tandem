//! The state machine against a model that knows only what a caller can see.

use super::*;
use proptest::prelude::*;
use std::collections::{BTreeMap, BTreeSet, HashSet};

const LIMITS: Limits = Limits {
    group: 3,
    waiting: 7,
    waiting_per_identity: 4,
};

/// Peers 0 and 1 are two workspaces of one identity.
fn peer(number: u8) -> Peer {
    Peer {
        identity: ["a", "a", "b", "c"][number as usize].to_string(),
        workspace: number.to_string(),
    }
}

/// What one arrival or one end of a step can be.
#[derive(Clone, Copy, Debug)]
enum Move {
    Arrive(u8),
    /// The step in progress ends well.
    Good,
    PlanWithoutChange,
    Unclear,
    Found(Index),
    Fail(Failure),
    Panic,
}

fn moves() -> impl Strategy<Value = Vec<Move>> {
    let index = prop::sample::select(vec![Index::Ours, Index::Unmoved, Index::Moved]);
    let failure = prop::sample::select(vec![Failure::Outage, Failure::Fault]);
    let one = prop_oneof![
        40 => (0..4u8).prop_map(Move::Arrive),
        30 => Just(Move::Good),
        3 => Just(Move::PlanWithoutChange),
        12 => Just(Move::Unclear),
        12 => index.prop_map(Move::Found),
        6 => failure.prop_map(Move::Fail),
        1 => Just(Move::Panic),
    ];
    prop::collection::vec(one, 0..120)
}

/// The world around the lane: which tickets wait, and what the bucket holds.
struct Model {
    lane: Lane,
    next: Ticket,
    peers: BTreeMap<Ticket, u8>,
    waiting: Vec<Ticket>,
    group: Vec<Ticket>,
    step: Option<Step>,
    /// The bucket holds what the group in progress planned.
    is_committed: bool,
    writes: u32,
    plans: u32,
    /// Members of a group with a fault, which go alone.
    alone: Vec<Ticket>,
    answers: BTreeMap<Ticket, Answer>,
    /// Groups that started since this ticket came.
    passed: BTreeMap<Ticket, usize>,
    is_closed: bool,
}

impl Model {
    fn new() -> Self {
        Self {
            lane: Lane::new(LIMITS),
            next: 0,
            peers: BTreeMap::new(),
            waiting: vec![],
            group: vec![],
            step: None,
            is_committed: false,
            writes: 0,
            plans: 0,
            alone: vec![],
            answers: BTreeMap::new(),
            passed: BTreeMap::new(),
            is_closed: false,
        }
    }

    /// The report of the shell, or `None` if this cannot happen in this step.
    fn event(&mut self, change: Move) -> Option<Event> {
        if let Move::Arrive(number) = change {
            let ticket = self.next;
            self.next += 1;
            self.peers.insert(ticket, number);
            let peer = peer(number);
            return Some(Event::Arrive { ticket, peer });
        }
        let event = match (self.step?, change) {
            (_, Move::Fail(failure)) => Event::Failed(failure),
            (_, Move::Panic) => Event::Panicked,
            (Step::Plan, Move::Good) => Event::Planned { changed: true },
            (Step::Plan, Move::PlanWithoutChange) => Event::Planned { changed: false },
            (Step::Store, Move::Good) => Event::Stored,
            (Step::Write, Move::Good) => Event::Written,
            (Step::Write, Move::Unclear) => Event::Unclear,
            (Step::Read, Move::Good) => Event::Found(Index::Ours),
            (Step::Read, Move::Found(index)) => Event::Found(index),
            (Step::Apply, Move::Good) => Event::Applied,
            _ => return None,
        };
        self.is_committed = matches!(
            event,
            Event::Written
                | Event::Applied
                | Event::Found(Index::Ours)
                | Event::Planned { changed: false }
        );
        Some(event)
    }

    fn play(&mut self, change: Move) {
        let Some(event) = self.event(change) else {
            return;
        };
        let before = self.step;
        let had_room = self.waiting.len() < LIMITS.waiting;
        if let Event::Arrive { ticket, .. } = event {
            self.waiting.push(ticket);
            self.passed.insert(ticket, 0);
        }
        let lane = std::mem::replace(&mut self.lane, Lane::new(LIMITS));
        let (lane, effects) = step(lane, event.clone());
        self.lane = lane;
        if !matches!(event, Event::Arrive { .. }) {
            self.step = None;
        }
        for effect in effects {
            match effect {
                Effect::Answer(tickets, answer) => {
                    self.answer(tickets, answer, &event, before, had_room);
                }
                Effect::Start(group) => self.start(group),
                Effect::Do(next) => self.go_on(next, &event),
            }
        }
        // A group with a fault: its members wait again, and one of them went on.
        self.is_closed |= event == Event::Panicked;
        self.check();
    }

    fn answer(
        &mut self,
        tickets: Vec<Ticket>,
        answer: Answer,
        event: &Event,
        before: Option<Step>,
        had_room: bool,
    ) {
        assert!(!tickets.is_empty());
        let members = tickets.len();
        for ticket in tickets {
            let had_answer = self.answers.insert(ticket, answer);
            assert_eq!(had_answer, None, "{ticket} got two answers");
            let was_waiting = self.waiting.iter().position(|other| *other == ticket);
            match answer {
                Answer::Refused(refusal) => {
                    let at = was_waiting.expect("only one that waits is refused");
                    self.waiting.remove(at);
                    self.alone.retain(|other| *other != ticket);
                    let identity = |t: &Ticket| peer(self.peers[t]).identity;
                    let queued =
                        |t: &&Ticket| identity(t) == identity(&ticket) && !self.alone.contains(t);
                    let own = self.waiting.iter().filter(queued).count();
                    match refusal {
                        Refusal::QueueFull => assert!(!had_room),
                        Refusal::PeerFull => assert_eq!(own, LIMITS.waiting_per_identity),
                        Refusal::Outage => assert_eq!(*event, Event::Failed(Failure::Outage)),
                        Refusal::Closed => assert!(self.is_closed || *event == Event::Panicked),
                    }
                }
                _ => {
                    let at = self.group.iter().position(|member| *member == ticket);
                    self.group
                        .remove(at.expect("only a member gets the result of the group"));
                }
            }
            match answer {
                Answer::Done => assert!(self.is_committed, "success before the commit"),
                Answer::Overtaken => {
                    assert_eq!(
                        (event, self.plans),
                        (&Event::Found(Index::Moved), MAX_PLANS)
                    );
                }
                Answer::Unconfirmed => {
                    assert_eq!(
                        (event, self.writes),
                        (&Event::Found(Index::Unmoved), MAX_WRITES)
                    );
                }
                Answer::Failed => {
                    assert!(matches!(event, Event::Failed(_) | Event::Panicked));
                    let can_divide = matches!(before, Some(Step::Plan | Step::Store));
                    if *event == Event::Failed(Failure::Fault) && can_divide {
                        assert_eq!(members, 1, "a bad publish took others with it");
                    }
                }
                Answer::Refused(_) => {}
            }
        }
    }

    fn start(&mut self, group: Vec<Ticket>) {
        if !self.group.is_empty() {
            assert!(self.group.len() > 1, "one member has nobody to leave");
            assert!(!self.is_committed, "a committed group is not divided");
            self.alone.extend(&self.group);
            self.waiting.append(&mut self.group);
        }
        assert!(!group.is_empty() && group.len() <= LIMITS.group);
        if !self.alone.is_empty() {
            let first = self.alone.remove(0);
            assert_eq!(
                group,
                [first],
                "the members of a bad group go alone, in order"
            );
        } else {
            self.check_fair(&group);
            for ticket in self.waiting.iter().filter(|t| !group.contains(t)) {
                *self.passed.get_mut(ticket).unwrap() += 1;
            }
        }
        for ticket in &group {
            let at = self.waiting.iter().position(|other| other == ticket);
            self.waiting
                .remove(at.expect("only one that waits can start"));
        }
        self.group = group;
        self.step = Some(Step::Plan);
        self.plans = 1;
        self.writes = 0;
    }

    /// Nobody gets a second place before each peer that waits has one, and the
    /// publishes of one peer keep their order.
    fn check_fair(&self, group: &[Ticket]) {
        let count =
            |tickets: &[Ticket], peer| tickets.iter().filter(|t| self.peers[t] == peer).count();
        for peer in 0..4u8 {
            let own: Vec<_> = self
                .waiting
                .iter()
                .filter(|t| self.peers[t] == peer)
                .collect();
            let taken: Vec<_> = group.iter().filter(|t| self.peers[t] == peer).collect();
            assert_eq!(taken, own[..taken.len()]);
            if taken.len() == own.len() {
                continue;
            }
            assert_eq!(
                group.len(),
                LIMITS.group,
                "someone waits beside a free place"
            );
            for other in 0..4u8 {
                assert!(count(group, other) <= taken.len() + 1, "{group:?}");
            }
        }
        // Four peers with at most four each, three in a group: whoever waits
        // has at most three of its own and four rounds of the others before it.
        for (ticket, passed) in &self.passed {
            if self.waiting.contains(ticket) {
                assert!(*passed <= LIMITS.waiting_per_identity * 4 / LIMITS.group + 1);
            }
        }
    }

    fn go_on(&mut self, next: Step, event: &Event) {
        let expected = match event {
            Event::Planned { changed: true } => Step::Store,
            Event::Stored | Event::Found(Index::Unmoved) => Step::Write,
            Event::Written => Step::Apply,
            Event::Unclear => Step::Read,
            Event::Found(Index::Moved) => Step::Plan,
            _ => panic!("the group cannot go on after {event:?}"),
        };
        assert_eq!(next, expected);
        match next {
            Step::Plan => {
                self.plans += 1;
                self.writes = 0;
            }
            Step::Write => self.writes += 1,
            _ => {}
        }
        assert!(self.plans <= MAX_PLANS && self.writes <= MAX_WRITES);
        self.step = Some(next);
    }

    /// What is true between two events.
    fn check(&self) {
        assert_eq!(self.lane.busy(), self.step);
        assert_eq!(self.lane.waiting(), self.waiting.len());
        assert_eq!(self.lane.is_closed(), self.is_closed);
        assert_eq!(self.step.is_none(), self.group.is_empty());
        if self.step.is_none() {
            assert!(self.waiting.is_empty(), "someone waits for nothing");
        }
        assert!(self.waiting.len() <= LIMITS.waiting + LIMITS.group);
        let known = self.answers.len() + self.waiting.len() + self.group.len();
        assert_eq!(known as Ticket, self.next, "a publish got lost");
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    #[test]
    fn each_publish_gets_one_true_answer_in_a_fair_order(moves in moves()) {
        let mut model = Model::new();
        for change in moves {
            model.play(change);
        }
        // Whatever came before, the queue comes to an end when the steps do.
        for _ in 0..100 {
            model.play(Move::Good);
        }
        prop_assert_eq!(model.answers.len() as Ticket, model.next);
    }
}

fn arrive(lane: Lane, ticket: Ticket, peer: &str) -> (Lane, Vec<Effect>) {
    let peer = Peer {
        identity: peer.to_string(),
        ..Peer::default()
    };
    step(lane, Event::Arrive { ticket, peer })
}

/// The steps of one publish whose index writes never succeed, and its answer.
fn never_written(found: Index) -> (Vec<Step>, Answer) {
    let (mut lane, mut effects) = arrive(Lane::new(LIMITS), 0, "a");
    let mut steps = vec![];
    loop {
        let next = match effects.pop() {
            Some(Effect::Start(_)) => Step::Plan,
            Some(Effect::Do(next)) => next,
            Some(Effect::Answer(_, answer)) => return (steps, answer),
            other => panic!("{other:?} does not go on"),
        };
        steps.push(next);
        let event = match next {
            Step::Plan => Event::Planned { changed: true },
            Step::Store => Event::Stored,
            Step::Write => Event::Unclear,
            Step::Read => Event::Found(found),
            Step::Apply => panic!("nothing was written"),
        };
        (lane, effects) = step(lane, event);
    }
}

#[test]
fn a_group_repeats_its_write_and_its_plan_only_so_often() {
    use Step::*;
    let writes = vec![Plan, Store, Write, Read, Write, Read, Write, Read];
    assert_eq!(never_written(Index::Unmoved), (writes, Answer::Unconfirmed));
    let plans = [Plan, Store, Write, Read].repeat(4);
    assert_eq!(never_written(Index::Moved), (plans, Answer::Overtaken));
}

#[test]
fn a_report_that_does_not_belong_to_the_step_closes_the_lane() {
    let (lane, _) = arrive(Lane::new(LIMITS), 0, "a");
    let (lane, effects) = step(lane, Event::Written);
    assert_eq!(effects, [Effect::Answer(vec![0], Answer::Failed)]);
    assert!(lane.is_closed());
    let (lane, effects) = step(Lane::new(LIMITS), Event::Applied);
    assert_eq!(effects, []);
    assert!(lane.is_closed());
    let refused = Answer::Refused(Refusal::Closed);
    assert_eq!(arrive(lane, 1, "a").1, [Effect::Answer(vec![1], refused)]);
}

#[test]
fn the_members_of_a_divided_group_wait_above_the_limit() {
    let mut lane = Lane::new(LIMITS);
    for ticket in 0..4 {
        lane = arrive(lane, ticket, "a").0;
    }
    lane = step(lane, Event::Planned { changed: false }).0;
    for (ticket, peer) in (4..).zip(["a", "a", "a", "a", "b", "b", "b"]) {
        lane = arrive(lane, ticket, peer).0;
    }
    assert_eq!((lane.waiting(), lane.largest()), (7, Some(("a", 4))));
    lane = step(lane, Event::Failed(Failure::Fault)).0;
    assert_eq!(lane.waiting(), LIMITS.waiting + LIMITS.group - 1);
}

/// How much must still happen before the answer to `ticket`. Each report makes
/// it smaller, so nobody waits for ever.
fn distance(lane: &Lane, ticket: Ticket) -> impl PartialOrd + std::fmt::Debug {
    let Phase::Busy(group) = &lane.phase else {
        panic!("{ticket} waits for nothing");
    };
    let place = |own: &VecDeque<Ticket>| own.iter().position(|other| *other == ticket);
    let mut queues = lane.waiting.iter().enumerate();
    let queued = queues.find_map(|(turn, (_, own))| Some((3, place(own)?, turn)));
    let is_member = group.members.contains(&ticket);
    let queued = match (queued, place(&lane.alone)) {
        (Some(queued), _) => queued,
        (None, Some(place)) => (1, place, 0),
        (None, None) => {
            assert!(is_member, "{ticket} is lost");
            (if group.members.len() > 1 { 2 } else { 0 }, 0, 0)
        }
    };
    let divisible = usize::from(group.members.len() > 1);
    let writes = match group.step {
        Step::Plan | Step::Store => MAX_WRITES,
        _ => MAX_WRITES - group.writes,
    };
    let steps = match group.step {
        Step::Plan => 5,
        Step::Store => 4,
        Step::Write => 3,
        Step::Read => 2,
        Step::Apply => 1,
    };
    (
        queued,
        lane.alone.len() + group.members.len() + divisible,
        MAX_PLANS - group.plans,
        writes,
        steps,
    )
}

/// All tickets that have no answer. The lane has each of them one time.
fn unanswered(lane: &Lane) -> BTreeSet<Ticket> {
    let queued = lane.waiting.iter().flat_map(|(_, own)| own);
    let mut all: Vec<_> = queued.chain(&lane.alone).copied().collect();
    assert_eq!(all.len(), lane.waiting());
    match &lane.phase {
        Phase::Busy(group) => {
            assert!((1..=lane.limits.group).contains(&group.members.len()));
            assert!(lane.alone.is_empty() || group.members.len() == 1);
            all.extend(&group.members);
        }
        Phase::Idle | Phase::Closed => assert!(all.is_empty()),
    }
    let tickets: BTreeSet<_> = all.iter().copied().collect();
    assert_eq!(tickets.len(), all.len());
    tickets
}

/// Every report in every state that a small lane can reach with six publishes
/// of two callers, also the reports that cannot belong to the state.
#[test]
fn every_report_in_every_state_brings_each_publish_nearer_to_its_answer() {
    let limits = Limits {
        group: 2,
        waiting: 3,
        waiting_per_identity: 2,
    };
    let reports = [
        Event::Panicked,
        Event::Failed(Failure::Outage),
        Event::Failed(Failure::Fault),
        Event::Applied,
        Event::Found(Index::Ours),
        Event::Found(Index::Unmoved),
        Event::Found(Index::Moved),
        Event::Planned { changed: true },
        Event::Planned { changed: false },
        Event::Stored,
        Event::Written,
        Event::Unclear,
    ];
    let mut seen = HashSet::new();
    let mut todo = vec![(Lane::new(limits), 0)];
    while let Some((lane, next)) = todo.pop() {
        if !seen.insert((format!("{lane:?}"), next)) {
            continue;
        }
        let before = unanswered(&lane);
        for report in reports.clone() {
            let belongs = matches!(
                (lane.busy(), &report),
                (Some(_), Event::Failed(_))
                    | (Some(Step::Plan), Event::Planned { .. })
                    | (Some(Step::Store), Event::Stored)
                    | (Some(Step::Write), Event::Written | Event::Unclear)
                    | (Some(Step::Read), Event::Found(_))
                    | (Some(Step::Apply), Event::Applied)
            );
            let (after, effects) = step(lane.clone(), report);
            assert_eq!(after.is_closed(), lane.is_closed() || !belongs);
            let left = check_effects(&after, effects, before.clone(), None);
            for ticket in left {
                assert!(distance(&after, ticket) < distance(&lane, ticket));
            }
            todo.push((after, next));
        }
        for caller in ["a", "b"].into_iter().take_while(|_| next < 6) {
            let (after, effects) = arrive(lane.clone(), next, caller);
            let mut expected = before.clone();
            expected.insert(next);
            check_effects(&after, effects, expected, lane.busy());
            for ticket in &before {
                let (now, then) = (distance(&after, *ticket), distance(&lane, *ticket));
                assert!(now <= then && now >= then, "an arrival moved {ticket}");
            }
            todo.push((after, next + 1));
        }
    }
    assert_eq!(seen.len(), 20958);
}

/// Who gets no answer is still in the lane, and the shell runs the step that
/// the lane waits for. Returns who has no answer.
fn check_effects(
    after: &Lane,
    effects: Vec<Effect>,
    mut expected: BTreeSet<Ticket>,
    mut running: Option<Step>,
) -> BTreeSet<Ticket> {
    for effect in effects {
        let next = match effect {
            Effect::Answer(tickets, _) => {
                assert!(tickets.iter().all(|ticket| expected.remove(ticket)));
                continue;
            }
            Effect::Start(_) => Step::Plan,
            Effect::Do(next) => next,
        };
        assert_eq!(running.replace(next), None);
    }
    assert_eq!(running, after.busy());
    assert_eq!(unanswered(after), expected);
    expected
}
