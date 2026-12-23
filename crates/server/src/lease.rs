//! Which server may use the bucket: a pure state machine.
//!
//! One object in the bucket names the holder. The holder writes it again and
//! again, always by compare-and-swap. A server that waits takes over when the
//! object says that it is free, or when it did not change for [`EXPIRE_AFTER`].
//!
//! No two servers hold the lease at one moment. The holder stops [`HOLD_FOR`]
//! after it *sent* its last confirmed write. Another server counts the longer
//! time from when it *read* that write. Each uses only its own clock, so the
//! clocks need the same speed but not the same time.
//!
//! [`step`] has no clock and no I/O. The module `lease_keeper` supplies both.

use std::time::Duration;

use serde::{Deserialize, Serialize};

pub const LEASE_KEY: &str = "_forge/lease.json";
pub const RENEW_EVERY: Duration = Duration::from_secs(3);
pub const HOLD_FOR: Duration = Duration::from_secs(8);
pub const EXPIRE_AFTER: Duration = Duration::from_secs(10);
pub const POLL_EVERY: Duration = Duration::from_secs(1);
/// How long a call can take. A renewal without an answer leaves time for a read
/// and one more write before [`HOLD_FOR`].
pub const CALL_TIME: Duration = Duration::from_secs(3);

/// The stored lease. No two writes have the same bytes, so an unchanged object
/// means that nobody wrote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// Grows each time a server takes the lease.
    pub epoch: u64,
    pub server: String,
    /// New at each start of a process.
    pub process: String,
    /// Grows with each write of one holder.
    pub renewal: u64,
    pub held: bool,
}

/// A record with the version of the object that has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stored {
    pub record: Record,
    pub etag: String,
}

/// Who runs this machine.
#[derive(Debug, Clone)]
pub struct Identity {
    /// The id in the data directory. The lock of that directory proves that no
    /// other process with this id is alive.
    pub server: String,
    pub process: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// Another server can hold the lease. `unchanged` is the version that this
    /// one read last, and when it had read it for the first time.
    Waiting {
        unchanged: Option<(String, Duration)>,
    },
    Held(Holding),
    /// The server uses the bucket no more and gives the lease back.
    Releasing(Holding),
    /// The end, with the cause: another server can be active, or can be soon.
    Lost(&'static str),
    /// The end: this server stopped.
    Released,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holding {
    pub stored: Stored,
    /// The holder stops at this time. Only a confirmed write moves it.
    pub until: Duration,
}

/// What happened. All times are of the clock of this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Read {
        started: Duration,
        ended: Duration,
        stored: Option<Stored>,
    },
    Written {
        sent: Duration,
        stored: Stored,
    },
    /// The object had another version, so the write did nothing.
    Conflict,
    /// The call failed. The bucket can apply the write, also later.
    Unclear {
        sent: Duration,
    },
    /// The server stops.
    Stop,
}

/// The next call. A `Stop` before its time replaces it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    Read {
        at: Duration,
    },
    /// Compare-and-swap; `None` creates the object.
    Write {
        at: Duration,
        record: Record,
        expected: Option<String>,
    },
    Done,
}

impl State {
    pub const START: Self = Self::Waiting { unchanged: None };

    /// How long to wait for the answer to `effect`. A server that waits has time:
    /// its write takes the lease only for the next one, if the answer is slow.
    pub fn call_time(&self, effect: &Effect) -> Duration {
        match (self, effect) {
            (Self::Waiting { .. }, Effect::Write { .. }) => HOLD_FOR,
            _ => CALL_TIME,
        }
    }

    /// Until when this server may use the bucket.
    pub fn deadline(&self) -> Option<Duration> {
        match self {
            Self::Held(holding) => Some(holding.until),
            _ => None,
        }
    }
}

/// The state and the next call after `event`, at the time `now`.
pub fn step(me: &Identity, state: State, now: Duration, event: Event) -> (State, Effect) {
    let holding = match state {
        State::Waiting { unchanged } => return wait(me, unchanged, now, event),
        State::Lost(_) | State::Released => return (state, Effect::Done),
        State::Held(ref holding) if now >= holding.until => {
            let lost = State::Lost("no renewal was confirmed in time");
            return (lost, Effect::Done);
        }
        State::Releasing(ref holding) if now >= holding.until => {
            return (State::Released, Effect::Done);
        }
        State::Held(ref holding) | State::Releasing(ref holding) => holding.clone(),
    };
    let releasing = matches!(state, State::Releasing(_));
    match event {
        Event::Written { .. } if releasing => (State::Released, Effect::Done),
        Event::Written { sent, stored } => {
            let until = sent + HOLD_FOR;
            let renew = write_again(&stored, sent + RENEW_EVERY, true);
            (State::Held(Holding { stored, until }), renew)
        }
        Event::Conflict => (state, Effect::Read { at: now }),
        Event::Unclear { sent } => {
            let at = now.max(sent + POLL_EVERY);
            (state, Effect::Read { at })
        }
        // Our own write with an unclear result can be the present version. It
        // moves no deadline: only a write with an answer does.
        Event::Read {
            stored: Some(stored),
            ..
        } if stored.record.process == me.process => {
            if !stored.record.held {
                return (State::Released, Effect::Done);
            }
            let next = write_again(&stored, now, !releasing);
            let until = holding.until;
            let holding = Holding { stored, until };
            match releasing {
                true => (State::Releasing(holding), next),
                false => (State::Held(holding), next),
            }
        }
        Event::Read { .. } if releasing => (State::Released, Effect::Done),
        Event::Read { .. } => (State::Lost("another server took it"), Effect::Done),
        Event::Stop => {
            let release = write_again(&holding.stored, now, false);
            (State::Releasing(holding), release)
        }
    }
}

fn wait(
    me: &Identity,
    unchanged: Option<(String, Duration)>,
    now: Duration,
    event: Event,
) -> (State, Effect) {
    match event {
        Event::Read {
            started,
            ended,
            stored,
        } => {
            let since = match (&stored, unchanged) {
                (Some(stored), Some((etag, since))) if etag == stored.etag => since,
                _ => ended,
            };
            let is_free = stored.as_ref().is_none_or(|Stored { record, .. }| {
                !record.held || record.server == me.server || started >= since + EXPIRE_AFTER
            });
            let effect = if is_free {
                Effect::Write {
                    at: now,
                    record: Record {
                        epoch: stored.as_ref().map_or(0, |stored| stored.record.epoch) + 1,
                        server: me.server.clone(),
                        process: me.process.clone(),
                        renewal: 0,
                        held: true,
                    },
                    expected: stored.as_ref().map(|stored| stored.etag.clone()),
                }
            } else {
                let at = started + POLL_EVERY;
                Effect::Read { at }
            };
            let unchanged = stored.map(|stored| (stored.etag, since));
            (State::Waiting { unchanged }, effect)
        }
        // This server gave the lease back, see below. Another one can be quicker.
        Event::Written { sent, stored } if !stored.record.held => {
            let at = now.max(sent + POLL_EVERY);
            (State::Waiting { unchanged }, Effect::Read { at })
        }
        // The answer was so slow that the time that is left could end before a
        // renewal is confirmed. So renew first. If that is slow too, let another
        // server try.
        Event::Written { sent, stored } if now > sent + RENEW_EVERY => {
            let is_first_try = stored.record.renewal == 0;
            let next = write_again(&stored, now, is_first_try);
            (State::Waiting { unchanged }, next)
        }
        Event::Written { sent, stored } => {
            let until = sent + HOLD_FOR;
            let renew = write_again(&stored, sent + RENEW_EVERY, true);
            (State::Held(Holding { stored, until }), renew)
        }
        Event::Conflict => (State::Waiting { unchanged }, Effect::Read { at: now }),
        Event::Unclear { sent } => {
            let at = now.max(sent + POLL_EVERY);
            (State::Waiting { unchanged }, Effect::Read { at })
        }
        Event::Stop => (State::Released, Effect::Done),
    }
}

/// The next write of a holder.
fn write_again(stored: &Stored, at: Duration, held: bool) -> Effect {
    let mut record = stored.record.clone();
    record.renewal += 1;
    record.held = held;
    Effect::Write {
        at,
        record,
        expected: Some(stored.etag.clone()),
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn seconds(seconds: f64) -> Duration {
        Duration::from_secs_f64(seconds)
    }

    fn me(server: &str, process: &str) -> Identity {
        Identity {
            server: server.into(),
            process: process.into(),
        }
    }

    fn held(server: &str, process: &str, epoch: u64, renewal: u64) -> Record {
        Record {
            epoch,
            server: server.into(),
            process: process.into(),
            renewal,
            held: true,
        }
    }

    fn stored(record: &Record) -> Stored {
        Stored {
            etag: serde_json::to_string(record).unwrap(),
            record: record.clone(),
        }
    }

    fn read(at: f64, record: Option<&Record>) -> Event {
        Event::Read {
            started: seconds(at),
            ended: seconds(at + 0.5),
            stored: record.map(stored),
        }
    }

    fn unclear(sent: f64) -> Event {
        Event::Unclear {
            sent: seconds(sent),
        }
    }

    fn holding(record: &Record, until: f64) -> State {
        State::Held(Holding {
            stored: stored(record),
            until: seconds(until),
        })
    }

    #[test]
    fn a_free_lease_is_taken_at_once() {
        let me = me("a", "a1");
        let mut released = held("b", "b1", 7, 3);
        released.held = false;
        for (present, epoch) in [
            (None, 1),
            (Some(released), 8),
            // The process before this one, on the same data directory.
            (Some(held("a", "a0", 4, 9)), 5),
        ] {
            let event = read(0.0, present.as_ref());
            let (state, effect) = step(&me, State::START, seconds(0.5), event);
            assert_eq!(state.deadline(), None, "asking is not holding");
            let record = held("a", "a1", epoch, 0);
            let expected = present.as_ref().map(|record| stored(record).etag);
            let at = seconds(0.5);
            assert_eq!(
                effect,
                Effect::Write {
                    at,
                    record: record.clone(),
                    expected
                }
            );
            let event = Event::Written {
                sent: seconds(0.5),
                stored: stored(&record),
            };
            let (state, effect) = step(&me, state, seconds(1.0), event);
            assert_eq!(state.deadline(), Some(seconds(8.5)));
            assert_eq!(
                effect,
                Effect::Write {
                    at: seconds(3.5),
                    record: held("a", "a1", epoch, 1),
                    expected: Some(stored(&record).etag),
                }
            );
        }
    }

    #[test]
    fn a_held_lease_is_taken_after_ten_seconds_without_a_change() {
        let me = me("a", "a1");
        let first = held("b", "b1", 7, 3);
        let second = held("b", "b1", 7, 4);
        let mut state = State::START;
        // The second version was read first at 4.5, so it expires at 14.5.
        for (at, record, taken) in [
            (0.0, &first, false),
            (4.0, &second, false),
            (14.4, &second, false),
            (14.5, &second, true),
        ] {
            let (next, effect) = step(&me, state, seconds(at + 0.5), read(at, Some(record)));
            state = next;
            match effect {
                Effect::Write { record, .. } => assert!(taken && record.epoch == 8, "{at}"),
                effect => assert!(
                    !taken
                        && effect
                            == Effect::Read {
                                at: seconds(at + 1.0)
                            }
                ),
            }
        }
        // A call that failed says nothing about the holder.
        let (after, effect) = step(&me, state.clone(), seconds(16.0), unclear(15.5));
        assert_eq!(after, state);
        assert_eq!(effect, Effect::Read { at: seconds(16.5) });
        let (conflict, effect) = step(&me, state.clone(), seconds(16.0), Event::Conflict);
        assert_eq!(conflict, state);
        assert_eq!(effect, Effect::Read { at: seconds(16.0) });
        let (state, effect) = step(&me, state, seconds(24.0), Event::Stop);
        assert_eq!((state, effect), (State::Released, Effect::Done));
    }

    #[test]
    fn a_holder_reads_after_an_unclear_renewal_and_gains_no_time_from_it() {
        let me = me("a", "a1");
        let sent = held("a", "a1", 2, 5);
        let state = holding(&held("a", "a1", 2, 4), 8.0);
        // A call that fails at once is not repeated at once.
        let (_, effect) = step(&me, state.clone(), seconds(3.1), unclear(3.0));
        assert_eq!(effect, Effect::Read { at: seconds(4.0) });
        let (state, effect) = step(&me, state, seconds(6.0), unclear(3.0));
        assert_eq!(effect, Effect::Read { at: seconds(6.0) });
        let (state, effect) = step(&me, state, seconds(6.5), read(6.0, Some(&sent)));
        assert_eq!(state, holding(&sent, 8.0));
        assert_eq!(
            effect,
            Effect::Write {
                at: seconds(6.5),
                record: held("a", "a1", 2, 6),
                expected: Some(stored(&sent).etag),
            }
        );
        let (state, effect) = step(&me, state, seconds(6.6), Event::Conflict);
        assert_eq!(effect, Effect::Read { at: seconds(6.6) });

        let other = held("b", "b1", 3, 0);
        for present in [Some(&other), None] {
            let (state, effect) = step(&me, state.clone(), seconds(7.0), read(6.6, present));
            assert_eq!(state, State::Lost("another server took it"));
            assert_eq!(effect, Effect::Done);
        }
        // Also a good answer is too late at the deadline.
        let late = Event::Written {
            sent: seconds(6.5),
            stored: stored(&held("a", "a1", 2, 6)),
        };
        let (kept, effect) = step(&me, state.clone(), seconds(7.9), late.clone());
        assert_eq!(kept.deadline(), Some(seconds(14.5)));
        assert!(matches!(effect, Effect::Write { at, .. } if at == seconds(9.5)));
        let (lost, effect) = step(&me, state, seconds(8.0), late.clone());
        assert_eq!(lost, State::Lost("no renewal was confirmed in time"));
        assert_eq!(effect, Effect::Done);
        assert_eq!(step(&me, lost.clone(), seconds(8.1), late).0, lost);
    }

    #[test]
    fn a_stop_gives_the_lease_back() {
        let me = me("a", "a1");
        let last = held("a", "a1", 2, 4);
        let release = |renewal, at, last: &Record| Effect::Write {
            at,
            record: Record {
                renewal,
                held: false,
                ..held("a", "a1", 2, 0)
            },
            expected: Some(stored(last).etag),
        };
        let (state, effect) = step(&me, holding(&last, 8.0), seconds(1.0), Event::Stop);
        assert_eq!(state.deadline(), None);
        assert_eq!(effect, release(5, seconds(1.0), &last));

        // The release lost against an earlier renewal of our own.
        let (state, effect) = step(&me, state, seconds(1.5), Event::Conflict);
        assert_eq!(effect, Effect::Read { at: seconds(1.5) });
        let renewed = held("a", "a1", 2, 5);
        let (state, effect) = step(&me, state, seconds(2.0), read(1.5, Some(&renewed)));
        assert_eq!(state.deadline(), None);
        assert_eq!(effect, release(6, seconds(2.0), &renewed));

        let mut free = held("a", "a1", 2, 6);
        free.held = false;
        let other = held("b", "b1", 3, 0);
        let written = Event::Written {
            sent: seconds(2.0),
            stored: stored(&free),
        };
        for (now, event) in [
            (2.5, written),
            (2.5, read(2.0, Some(&free))),
            (2.5, read(2.0, Some(&other))),
            // Another server takes over without the release now.
            (8.0, unclear(7.0)),
        ] {
            let end = step(&me, state.clone(), seconds(now), event);
            assert_eq!(end, (State::Released, Effect::Done));
        }
    }

    /// Each call of one server takes `latency`. Does it get the lease in a minute,
    /// and does it keep it?
    fn alone_with(latency: f64) -> (bool, bool) {
        let me = me("a", "a1");
        let latency = seconds(latency);
        let (mut state, mut effect) = (State::START, Effect::Read { at: Duration::ZERO });
        let mut bucket = Bucket::default();
        let (mut now, mut got_it) = (Duration::ZERO, false);
        while now < seconds(60.0) {
            let sent = match &effect {
                Effect::Read { at } | Effect::Write { at, .. } => now.max(*at),
                Effect::Done => return (got_it, false),
            };
            let limit = state.call_time(&effect);
            now = sent + latency.min(limit);
            let mut event = bucket.apply(effect, sent, now);
            if latency >= limit {
                event = Event::Unclear { sent };
            }
            (state, effect) = step(&me, state, now, event);
            got_it |= state.deadline().is_some();
        }
        (got_it, state.deadline().is_some())
    }

    #[test]
    fn a_server_keeps_the_lease_of_a_slow_bucket() {
        for (latency, expected) in [
            (0.1, (true, true)),
            (2.0, (true, true)),
            (2.9, (true, true)),
            (3.0, (false, false)),
        ] {
            assert_eq!(alone_with(latency), expected, "{latency} s");
        }
    }

    #[test]
    fn a_slow_answer_gives_no_lease_before_a_quick_one() {
        let me = me("a", "a1");
        let written = |sent, renewal, held| Event::Written {
            sent: seconds(sent),
            stored: stored(&record(renewal, held)),
        };
        let next = |at, renewal, held| Effect::Write {
            at: seconds(at),
            record: record(renewal, held),
            expected: Some(stored(&record(renewal - 1, true)).etag),
        };
        let (start, take) = step(&me, State::START, seconds(0.5), read(0.0, None));
        assert_eq!(start.call_time(&take), HOLD_FOR);

        // With 5 seconds left, there is time for a renewal, a read and a write.
        let (state, effect) = step(&me, start.clone(), seconds(3.5), written(0.5, 0, true));
        assert_eq!(state.deadline(), Some(seconds(8.5)));
        assert_eq!(state.call_time(&effect), CALL_TIME);
        assert_eq!(effect, next(3.5, 1, true));

        for slow in [3.6, 8.4, 9.0] {
            let (state, effect) = step(&me, start.clone(), seconds(slow), written(0.5, 0, true));
            assert_eq!(state.deadline(), None, "{slow}");
            assert_eq!(effect, next(slow, 1, true));
            // The time counts from the quick answer.
            let quick = written(slow, 1, true);
            let (active, _) = step(&me, state.clone(), seconds(slow + 0.2), quick);
            assert_eq!(active.deadline(), Some(seconds(slow) + HOLD_FOR));

            // Slow again. Another server can wait for this one to end.
            let at = slow + 4.0;
            let (state, effect) = step(&me, state, seconds(at), written(slow, 1, true));
            assert_eq!(state.deadline(), None);
            assert_eq!(effect, next(at, 2, false));
            let (state, effect) = step(&me, state, seconds(at + 0.2), written(at, 2, false));
            assert_eq!(state.deadline(), None, "it gave the lease back");
            assert_eq!(
                effect,
                Effect::Read {
                    at: seconds(at + 1.0)
                }
            );
        }
    }

    fn record(renewal: u64, held: bool) -> Record {
        Record {
            held,
            ..self::held("a", "a1", 1, renewal)
        }
    }

    /// One decision of the network or the scheduler. A test without decisions
    /// has a good network and no pauses.
    #[derive(Debug, Clone, Copy)]
    struct Fate {
        /// Until the bucket applies a call. `None`: never.
        apply_after: Option<u16>,
        /// From there until the answer. `None`: never.
        answer_after: Option<u16>,
        /// The process does not run for this long after the answer.
        pause: u16,
        /// What the process does then.
        then: Then,
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Then {
        Continue,
        Stop,
        /// A new process on the same data directory.
        Restart,
    }

    const GOOD: Fate = Fate {
        apply_after: Some(20),
        answer_after: Some(20),
        pause: 0,
        then: Then::Continue,
    };

    fn fate() -> impl Strategy<Value = Fate> {
        // Milliseconds. A call without an answer in time is unclear, but the
        // bucket can apply it much later.
        let delay = || prop_oneof![6 => (1u16..500).prop_map(Some), 2 => (500u16..14_000).prop_map(Some), 1 => Just(None)];
        let pause = prop_oneof![8 => Just(0u16), 1 => 1u16..20_000];
        let then = prop_oneof![40 => Just(Then::Continue), 1 => Just(Then::Stop), 2 => Just(Then::Restart)];
        (delay(), delay(), pause, then).prop_map(|(apply_after, answer_after, pause, then)| Fate {
            apply_after,
            answer_after,
            pause,
            then,
        })
    }

    struct Contender {
        me: Identity,
        /// This clock shows `offset + speed * time`.
        offset: f64,
        speed: f64,
        state: State,
        effect: Effect,
        /// When it does its next step, on the clock of the world.
        wakes: f64,
        then: Then,
        event: Option<Event>,
    }

    impl Contender {
        fn clock(&self, time: f64) -> Duration {
            seconds(self.offset + self.speed * time)
        }

        fn time(&self, clock: Duration) -> f64 {
            (clock.as_secs_f64() - self.offset) / self.speed
        }

        fn holds(&self, time: f64) -> bool {
            self.state
                .deadline()
                .is_some_and(|until| self.clock(time) < until)
        }
    }

    /// A call on its way to the bucket.
    struct Call {
        applied_at: f64,
        effect: Effect,
        /// Who waits for the answer, if it comes in time.
        waits: Option<(usize, Duration, Duration)>,
    }

    /// Every version that the object had.
    #[derive(Default)]
    struct Bucket(Vec<Record>);

    impl Bucket {
        fn apply(&mut self, effect: Effect, sent: Duration, ended: Duration) -> Event {
            let present = self.0.last().map(stored);
            match effect {
                Effect::Read { .. } => Event::Read {
                    started: sent,
                    ended,
                    stored: present,
                },
                Effect::Write {
                    record, expected, ..
                } if present.as_ref().map(|stored| &stored.etag) == expected.as_ref() => {
                    assert!(!self.0.contains(&record), "two writes with the same bytes");
                    self.0.push(record.clone());
                    let stored = stored(&record);
                    Event::Written { sent, stored }
                }
                Effect::Write { .. } => Event::Conflict,
                Effect::Done => unreachable!(),
            }
        }
    }

    /// Run the contenders, and check after each step that the lease has at most
    /// one holder.
    fn run(clocks: &[(f64, f64)], fates: Vec<Fate>, length: f64) -> Result<(), TestCaseError> {
        let mut fates = fates.into_iter();
        let mut bucket = Bucket::default();
        let mut calls: Vec<Call> = Vec::new();
        let mut processes = 0;
        let mut new_identity = |server: &str| {
            processes += 1;
            me(server, &format!("p{processes}"))
        };
        let mut contenders: Vec<Contender> = clocks
            .iter()
            .enumerate()
            .map(|(index, &(offset, speed))| Contender {
                me: new_identity(&format!("s{index}")),
                offset,
                speed,
                state: State::START,
                effect: Effect::Read { at: Duration::ZERO },
                wakes: 0.0,
                then: Then::Continue,
                event: None,
            })
            .collect();
        let mut quiet_since = None;
        loop {
            let index = (0..contenders.len())
                .min_by(|a, b| contenders[*a].wakes.total_cmp(&contenders[*b].wakes))
                .unwrap();
            let mut time = contenders[index].wakes;
            let call = (0..calls.len())
                .min_by(|a, b| calls[*a].applied_at.total_cmp(&calls[*b].applied_at))
                .filter(|call| calls[*call].applied_at <= time);
            if let Some(call) = call {
                time = calls[call].applied_at;
            }
            if fates.len() == 0 && quiet_since.is_none() {
                // From here on the world is good, after the last late effect.
                let wakes = contenders.iter().map(|one| one.wakes);
                let wakes = wakes.filter(|wakes| wakes.is_finite());
                let applied = calls.iter().map(|call| call.applied_at);
                quiet_since = Some(applied.chain(wakes).fold(time, f64::max));
            }
            if time.is_infinite() || quiet_since.is_some_and(|since| time > since + length) {
                break;
            }
            if let Some(call) = call {
                let call = calls.swap_remove(call);
                let waits = call.waits;
                let (_, sent, ended) = waits.unwrap_or_default();
                let event = bucket.apply(call.effect, sent, ended);
                if let Some((index, ..)) = waits {
                    contenders[index].event = Some(event);
                }
                continue;
            }

            let one = &mut contenders[index];
            let now = one.clock(time);
            if let Some(event) = one.event.take() {
                let before = one.state.clone();
                let sent = match &event {
                    Event::Written { sent, .. } => Some(*sent + HOLD_FOR),
                    _ => None,
                };
                let (state, effect) = step(&one.me, before.clone(), now, event);
                if let (State::Lost(_) | State::Released, after) = (&before, &state) {
                    prop_assert_eq!(&before, after, "there is a life after the end");
                }
                if state.deadline() > before.deadline() {
                    prop_assert_eq!(state.deadline(), sent, "only an answer gives time");
                }
                (one.state, one.effect) = (state, effect);
                match std::mem::replace(&mut one.then, Then::Continue) {
                    Then::Continue => {}
                    Then::Stop => {
                        (one.state, one.effect) =
                            step(&one.me, one.state.clone(), now, Event::Stop);
                    }
                    Then::Restart => {
                        one.me = new_identity(&one.me.server);
                        one.state = State::START;
                        one.effect = Effect::Read { at: now };
                    }
                }
                let at = match &one.effect {
                    Effect::Read { at } | Effect::Write { at, .. } => one.time(*at),
                    // The last two states can only restart. `lease_keeper` does.
                    Effect::Done if matches!(one.state, State::Lost(_)) => {
                        one.me = new_identity(&one.me.server);
                        one.state = State::START;
                        one.effect = Effect::Read { at: Duration::ZERO };
                        time + 1.0
                    }
                    Effect::Done => f64::INFINITY,
                };
                one.wakes = at.max(time);
            } else {
                // Send the call now, and wake up with its result.
                let fate = fates.next().unwrap_or(GOOD);
                let milliseconds = |value: u16| f64::from(value) / 1000.0;
                let limit = time + one.state.call_time(&one.effect).as_secs_f64();
                let applied = fate.apply_after.map(|after| time + milliseconds(after));
                let answered = applied
                    .zip(fate.answer_after)
                    .map(|(at, after)| at + milliseconds(after))
                    .filter(|at| *at < limit);
                one.wakes = answered.unwrap_or(limit);
                one.then = fate.then;
                one.event = Some(Event::Unclear { sent: now });
                if let Some(applied_at) = applied {
                    calls.push(Call {
                        applied_at,
                        effect: one.effect.clone(),
                        waits: answered.map(|ended| (index, now, one.clock(ended))),
                    });
                }
                one.wakes += milliseconds(fate.pause);
            }
            let holders = contenders.iter().filter(|one| one.holds(time)).count();
            prop_assert!(holders <= 1, "{holders} holders at {time}");
        }
        // With a good network one of the living servers is active.
        let end = quiet_since.unwrap_or(0.0) + length;
        if contenders.iter().any(|one| one.wakes.is_finite()) {
            let holders = contenders.iter().filter(|one| one.holds(end)).count();
            prop_assert_eq!(holders, 1, "nobody took over");
        }
        Ok(())
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4000))]

        /// Lost and late answers, late writes, pauses, stops, and restarts, with
        /// clocks that show other times and differ by 10 % in speed.
        #[test]
        fn the_lease_has_at_most_one_holder(
            clocks in prop::collection::vec((0.0f64..1000.0, 0.95f64..1.05), 1..4),
            fates in prop::collection::vec(fate(), 0..120),
        ) {
            run(&clocks, fates, 40.0)?;
        }
    }
}
