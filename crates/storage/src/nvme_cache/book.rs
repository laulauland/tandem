//! Which files the cache has, how large they are, and which one goes next.
//!
//! Nothing here touches a disk. The caller asks under a lock, does the file work
//! without it, and tells the result. While it does that work the key is busy, so
//! at most one thread at a time writes or removes the file of a key.

use std::collections::{BTreeMap, HashMap};

pub(super) type Key = (u8, Vec<u8>);

/// Tells one file of a key from a later one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Edition(u64);

#[derive(Debug, Clone, Copy)]
enum Slot {
    /// Its size is reserved. There is no file to read yet.
    Writing { size: u64 },
    Stored {
        size: u64,
        edition: Edition,
        last_used: u64,
    },
    /// It counts until the file is gone.
    Removing { size: u64 },
}

pub(super) struct Book {
    max_bytes: u64,
    /// Of all slots, so the files never take more than this.
    used_bytes: u64,
    clock: u64,
    slots: HashMap<Key, Slot>,
    /// The stored keys by their last use.
    order: BTreeMap<u64, Key>,
}

impl Book {
    pub(super) fn new(max_bytes: u64) -> Self {
        Self {
            max_bytes,
            used_bytes: 0,
            clock: 0,
            slots: HashMap::new(),
            order: BTreeMap::new(),
        }
    }

    /// More than the limit only by files that are being removed, or that an
    /// earlier process left and nobody can remove.
    pub(super) fn used_bytes(&self) -> u64 {
        self.used_bytes
    }

    pub(super) fn entries(&self) -> usize {
        self.order.len()
    }

    /// A file that an earlier process left. The most recent one comes last.
    pub(super) fn found(&mut self, key: Key, size: u64) {
        self.used_bytes += size;
        self.store(key, size);
    }

    /// The files to remove, so that the rest is within the limit.
    pub(super) fn shrink(&mut self) -> Vec<Key> {
        self.make_room(0).unwrap_or_default()
    }

    /// The file to read, if there is one. This is a use of it.
    pub(super) fn find(&mut self, key: &Key) -> Option<Edition> {
        let Some(Slot::Stored {
            edition, last_used, ..
        }) = self.slots.get_mut(key)
        else {
            return None;
        };
        self.clock += 1;
        let key = self.order.remove(last_used)?;
        self.order.insert(self.clock, key);
        *last_used = self.clock;
        Some(*edition)
    }

    /// Reserve the room for a new file. The caller removes the files that this
    /// returns, then writes, and tells the end of each with [`Self::finish`].
    ///
    /// `None` means that there is nothing to write: the file is there, another
    /// thread is busy with it, or such threads hold the room.
    pub(super) fn begin_write(&mut self, key: &Key, size: u64) -> Option<Vec<Key>> {
        if self.slots.contains_key(key) {
            self.find(key);
            return None;
        }
        let victims = self.make_room(size)?;
        self.used_bytes += size;
        self.slots.insert(key.clone(), Slot::Writing { size });
        Some(victims)
    }

    /// The caller's work on a busy key ended, well or not.
    pub(super) fn finish(&mut self, key: &Key, ok: bool) {
        let (size, is_there) = match self.slots.get(key) {
            Some(Slot::Writing { size }) => (*size, ok),
            Some(Slot::Removing { size }) => (*size, !ok),
            _ => return,
        };
        if is_there {
            // As the latest one. If a file cannot be removed, the next write
            // must not try the same one again.
            self.store(key.clone(), size);
        } else {
            self.used_bytes -= size;
            self.slots.remove(key);
        }
    }

    /// The file of this edition cannot be used. `true` means that the caller
    /// must remove it, and then call [`Self::finish`].
    pub(super) fn reject(&mut self, key: &Key, bad: Edition) -> bool {
        match self.slots.get(key) {
            Some(Slot::Stored { edition, .. }) if *edition == bad => {
                self.evict(key);
                true
            }
            // Another thread took it away, and perhaps wrote it again.
            _ => false,
        }
    }

    fn store(&mut self, key: Key, size: u64) {
        self.clock += 1;
        self.order.insert(self.clock, key.clone());
        let slot = Slot::Stored {
            size,
            edition: Edition(self.clock),
            last_used: self.clock,
        };
        self.slots.insert(key, slot);
    }

    /// Give up the files that were not used for the longest time, no more than
    /// needed. If all of them are not enough, none.
    fn make_room(&mut self, size: u64) -> Option<Vec<Key>> {
        let most = self.max_bytes.checked_sub(size)?;
        let mut left = self.used_bytes;
        let mut victims = Vec::new();
        for key in self.order.values() {
            if left <= most {
                break;
            }
            if let Some(Slot::Stored { size, .. }) = self.slots.get(key) {
                left -= size;
                victims.push(key.clone());
            }
        }
        if left > most {
            return None;
        }
        for key in &victims {
            self.evict(key);
        }
        Some(victims)
    }

    fn evict(&mut self, key: &Key) {
        if let Some(slot) = self.slots.get_mut(key) {
            if let Slot::Stored {
                size, last_used, ..
            } = *slot
            {
                self.order.remove(&last_used);
                *slot = Slot::Removing { size };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    const LIMIT: u64 = 20;
    /// Of one file.
    const LARGEST: u64 = 9;

    fn key(id: u8) -> Key {
        (1, vec![id])
    }

    /// The work that a thread does without the lock.
    #[derive(Debug, Clone)]
    enum Work {
        Read(u8, Edition),
        /// Remove the victims, one at each step, then write.
        Put(u8, Vec<Key>),
        Remove(u8),
    }

    #[derive(Debug, Clone, Copy)]
    enum Action {
        Get(u8),
        Put(u8),
        /// Do the next step of one of the threads. File work can fail.
        Go(prop::sample::Index, bool),
        /// The disk loses the bytes of a file, not its name.
        Spoil(u8),
    }

    fn size(id: u8) -> u64 {
        3 + u64::from(id)
    }

    /// Threads, a disk, and the order of use in the simplest form.
    struct Model {
        book: Book,
        threads: Vec<Work>,
        /// Whether the bytes are good.
        disk: BTreeMap<u8, bool>,
        stored: Vec<u8>,
        writing: Vec<u8>,
        removing: Vec<u8>,
    }

    fn total(ids: &[u8]) -> u64 {
        ids.iter().map(|id| size(*id)).sum()
    }

    impl Model {
        fn touch(&mut self, id: u8) {
            self.stored.retain(|other| *other != id);
            self.stored.push(id);
        }

        fn finish(&mut self, id: u8, ok: bool) {
            let busy = |busy: &mut Vec<u8>| {
                let at = busy.iter().position(|other| *other == id);
                at.map(|at| busy.remove(at)).is_some()
            };
            if busy(&mut self.writing) == ok {
                self.stored.push(id);
            }
            busy(&mut self.removing);
            self.book.finish(&key(id), ok);
        }

        fn act(&mut self, action: Action) {
            match action {
                Action::Get(id) => {
                    let found = self.book.find(&key(id));
                    assert_eq!(found.is_some(), self.stored.contains(&id));
                    if let Some(edition) = found {
                        self.touch(id);
                        self.threads.push(Work::Read(id, edition));
                    }
                }
                Action::Put(id) => self.put(id),
                Action::Go(thread, ok) => {
                    if !self.threads.is_empty() {
                        let at = thread.index(self.threads.len());
                        let work = self.threads.remove(at);
                        self.go(work, ok);
                    }
                }
                Action::Spoil(id) => {
                    self.disk.entry(id).and_modify(|good| *good = false);
                }
            }
        }

        fn put(&mut self, id: u8) {
            let begun = self.book.begin_write(&key(id), size(id));
            let busy = self.writing.contains(&id) || self.removing.contains(&id);
            if self.stored.contains(&id) || busy {
                assert_eq!(begun, None);
                if self.stored.contains(&id) {
                    self.touch(id);
                }
                return;
            }
            let mut expected = Vec::new();
            let mut left = self.stored.clone();
            let needed = total(&self.writing) + total(&self.removing) + size(id);
            while !left.is_empty() && total(&left) + needed > LIMIT {
                expected.push(key(left.remove(0)));
            }
            if total(&left) + needed > LIMIT {
                assert_eq!(begun, None);
                return;
            }
            assert_eq!(begun.as_ref(), Some(&expected));
            self.stored = left;
            self.removing.extend(expected.iter().map(|key| key.1[0]));
            self.writing.push(id);
            self.threads.push(Work::Put(id, expected));
        }

        fn go(&mut self, work: Work, ok: bool) {
            match work {
                Work::Read(id, edition) => {
                    if self.disk.get(&id) != Some(&true) && self.book.reject(&key(id), edition) {
                        self.stored.retain(|other| *other != id);
                        self.removing.push(id);
                        self.threads.push(Work::Remove(id));
                    }
                }
                Work::Remove(id) => {
                    if ok {
                        self.disk.remove(&id);
                    }
                    self.finish(id, ok);
                }
                Work::Put(id, mut victims) => {
                    if victims.is_empty() {
                        if ok {
                            assert_eq!(self.disk.insert(id, true), None, "two files of {id}");
                        }
                        self.finish(id, ok);
                    } else if ok {
                        let victim = victims.remove(0).1[0];
                        self.disk.remove(&victim);
                        self.finish(victim, true);
                        self.threads.push(Work::Put(id, victims));
                    } else {
                        // It gives up, also what it did not begin.
                        for victim in victims {
                            self.finish(victim.1[0], false);
                        }
                        self.finish(id, false);
                    }
                }
            }
        }

        fn check(&self) {
            let removing = total(&self.removing);
            let used = total(&self.stored) + total(&self.writing) + removing;
            assert_eq!(self.book.used_bytes(), used);
            assert!(used <= LIMIT + removing);
            assert_eq!(self.book.entries(), self.stored.len());
            for id in &self.stored {
                assert!(self.disk.contains_key(id), "{id} has no file");
            }
            // The bounds that `NvmeCache` states.
            let busy = |work: &&Work| !matches!(work, Work::Read(..));
            let busy = self.threads.iter().filter(busy).count() as u64;
            let on_disk: u64 = self.disk.keys().map(|id| size(*id)).sum();
            assert!(on_disk <= used);
            assert!(on_disk <= LIMIT + busy * LARGEST);
        }
    }

    fn action() -> impl Strategy<Value = Action> {
        prop_oneof![
            2 => (0..7u8).prop_map(Action::Get),
            3 => (0..7u8).prop_map(Action::Put),
            5 => (any::<prop::sample::Index>(), prop::bool::weighted(0.9))
                .prop_map(|(thread, ok)| Action::Go(thread, ok)),
            1 => (0..7u8).prop_map(Action::Spoil),
        ]
    }

    proptest! {
        #[test]
        fn the_book_agrees_with_the_disk_in_each_order_of_the_threads(
            actions in prop::collection::vec(action(), 1..120),
        ) {
            let mut model = Model {
                book: Book::new(LIMIT),
                threads: Vec::new(),
                disk: BTreeMap::new(),
                stored: Vec::new(),
                writing: Vec::new(),
                removing: Vec::new(),
            };
            for action in actions {
                model.act(action);
                model.check();
            }
            // Each thread ends, and nothing stays that the book does not know.
            while let Some(work) = model.threads.pop() {
                model.go(work, true);
                model.check();
            }
            let mut stored = model.stored.clone();
            stored.sort();
            prop_assert_eq!(model.disk.keys().copied().collect::<Vec<_>>(), stored);
            prop_assert_eq!(model.book.slots.len(), model.stored.len());
        }
    }

    #[test]
    fn a_late_reader_does_not_reject_a_newer_file() {
        let mut book = Book::new(10);
        assert_eq!(book.begin_write(&key(1), 6), Some(vec![]));
        book.finish(&key(1), true);
        let old = book.find(&key(1)).unwrap();
        assert_eq!(book.begin_write(&key(2), 6), Some(vec![key(1)]));
        assert!(!book.reject(&key(1), old), "somebody else removes it");
        book.finish(&key(1), true);
        book.finish(&key(2), true);
        assert_eq!(book.begin_write(&key(1), 6), Some(vec![key(2)]));
        book.finish(&key(2), true);
        book.finish(&key(1), true);

        assert!(!book.reject(&key(1), old));
        let new = book.find(&key(1)).unwrap();
        assert!(book.reject(&key(1), new));
        assert_eq!((book.find(&key(1)), book.used_bytes()), (None, 6));
        book.finish(&key(1), true);
        assert_eq!(book.used_bytes(), 0);
    }

    #[test]
    fn what_was_found_shrinks_to_the_limit() {
        let mut book = Book::new(10);
        for id in 0..4 {
            book.found(key(id), 4);
        }
        assert_eq!(book.shrink(), [key(0), key(1)]);
        // One of them stays, and is not the first to go the next time.
        book.finish(&key(0), true);
        book.finish(&key(1), false);
        assert_eq!(book.used_bytes(), 12);
        assert_eq!(book.shrink(), [key(2)]);
        book.finish(&key(2), true);
        assert_eq!(book.shrink(), [] as [Key; 0]);
    }
}
