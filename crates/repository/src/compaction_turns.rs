//! When a repository asks for a compaction.
//!
//! Each publish adds WAL entries that a host with an empty disk has to replay,
//! and that later publishes have to remember. When there are many, the
//! repository asks its host for a turn. The host gives turns one at a time, and
//! its timer and an operator can start a compaction without one.
//!
//! This module only decides. [`step`] knows no clock, no I/O and no thread.

/// The published WAL entries that the checkpoint does not cover.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tail {
    pub entries: usize,
    /// What they need when they are not compressed.
    pub bytes: u64,
}

/// A tail that is long enough for a compaction.
const LONG: Tail = Tail {
    entries: 128,
    bytes: 64 * 1024 * 1024,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Turns {
    phase: Phase,
    tail: Tail,
    /// What a compaction failed on. The next one waits for as much again, so a
    /// bucket that is out of service gets no request for each publish.
    failed_on: Tail,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Idle,
    Waiting,
    Running,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Event {
    /// A publish, or another host's compaction, left this tail.
    Measured(Tail),
    Started,
    /// The compaction left this tail: what was published while it ran.
    Finished(Tail),
    /// Also when the turn ends before the compaction starts.
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Effect {
    AskForTurn,
}

impl Turns {
    pub(super) fn tail(&self) -> Tail {
        self.tail
    }

    pub(super) fn is_waiting(&self) -> bool {
        self.phase == Phase::Waiting
    }

    fn is_due(&self) -> bool {
        self.tail.entries - self.failed_on.entries >= LONG.entries
            || self.tail.bytes - self.failed_on.bytes >= LONG.bytes
    }
}

pub(super) fn step(mut turns: Turns, event: Event) -> (Turns, Option<Effect>) {
    match event {
        Event::Measured(tail) => turns.tail = tail,
        Event::Started => turns.phase = Phase::Running,
        Event::Finished(tail) => {
            turns = Turns {
                tail,
                ..Turns::default()
            }
        }
        Event::Failed => {
            turns.phase = Phase::Idle;
            turns.failed_on = turns.tail;
        }
    }
    let Tail { entries, bytes } = turns.tail;
    turns.failed_on.entries = turns.failed_on.entries.min(entries);
    turns.failed_on.bytes = turns.failed_on.bytes.min(bytes);
    if turns.phase == Phase::Idle && turns.is_due() {
        turns.phase = Phase::Waiting;
        return (turns, Some(Effect::AskForTurn));
    }
    (turns, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn entries(entries: usize) -> Tail {
        Tail { entries, bytes: 0 }
    }

    /// The effects of `events`, one for each.
    fn run(events: &[Event]) -> Vec<bool> {
        let mut turns = Turns::default();
        let mut asks = Vec::new();
        for &event in events {
            let (next, effect) = step(turns, event);
            turns = next;
            asks.push(effect.is_some());
        }
        asks
    }

    #[test]
    fn a_long_tail_asks_once() {
        use Event::*;
        let long = Tail {
            entries: 1,
            bytes: LONG.bytes,
        };
        for long in [entries(128), long] {
            let asks = run(&[Measured(entries(127)), Measured(long), Measured(long)]);
            assert_eq!(asks, [false, true, false]);
        }
        let just_short = Tail {
            entries: 127,
            bytes: LONG.bytes - 1,
        };
        assert_eq!(run(&[Measured(just_short)]), [false]);
    }

    #[test]
    fn a_repository_that_grows_during_its_compaction_asks_after_it() {
        use Event::*;
        let events = [
            Measured(entries(128)),
            Started,
            Measured(entries(300)),
            Finished(entries(172)),
            Started,
            Finished(entries(3)),
        ];
        assert_eq!(run(&events), [true, false, false, true, false, false]);
    }

    #[test]
    fn a_failure_waits_for_as_much_again() {
        use Event::*;
        let events = [
            Measured(entries(200)),
            Started,
            Failed,
            Measured(entries(327)),
            Measured(entries(328)),
        ];
        assert_eq!(run(&events), [true, false, false, false, true]);
        let bytes = |bytes| Tail { entries: 1, bytes };
        let events = [
            Measured(bytes(LONG.bytes)),
            Started,
            Failed,
            Measured(bytes(2 * LONG.bytes - 1)),
            Measured(bytes(2 * LONG.bytes)),
        ];
        assert_eq!(run(&events), [true, false, false, false, true]);
        // Another host compacted, so the failure is about nothing now.
        let events = [
            Measured(entries(200)),
            Started,
            Failed,
            Measured(entries(0)),
            Measured(entries(128)),
        ];
        assert_eq!(run(&events), [true, false, false, false, true]);
    }

    proptest! {
        /// A tail grows without limit only while a turn is asked for or used,
        /// or after a failure.
        #[test]
        fn a_long_tail_never_waits_for_nothing(
            events in prop::collection::vec((0..5_u8, 0..400_usize), 1..60),
        ) {
            let mut turns = Turns::default();
            for (kind, size) in events {
                let running = turns.phase == Phase::Running;
                let event = match kind {
                    0 if !running => Event::Started,
                    1 if running => Event::Finished(entries(size)),
                    2 if running => Event::Failed,
                    _ => Event::Measured(entries(size)),
                };
                let was_waiting = turns.is_waiting();
                let (next, effect) = step(turns, event);
                turns = next;
                prop_assert_eq!(effect.is_some(), turns.is_waiting() && !was_waiting);
                prop_assert!(turns.failed_on.entries <= turns.tail.entries);
                let since_failure = turns.tail.entries - turns.failed_on.entries;
                prop_assert!(turns.phase != Phase::Idle || since_failure < LONG.entries);
            }
        }
    }
}
