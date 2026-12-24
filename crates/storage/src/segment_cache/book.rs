//! Which segments are on the disk and which are open, and what has to go when
//! there is no room. No I/O and no clock: the cache does what this says.

use std::collections::{HashMap, HashSet};

/// `S` is what the readers of one segment share.
pub(super) struct Book<S> {
    max_bytes: u64,
    max_entries: usize,
    places: HashMap<String, Place<S>>,
    used: u64,
    /// The downloaded segments, until the first of them has to come again.
    downloaded: Option<HashSet<String>>,
}

struct Place<S> {
    /// The size of its file, if it has one.
    file: Option<u64>,
    held: Held<S>,
    last_used: u64,
}

enum Held<S> {
    No,
    /// Its file must not go away: somebody reads or writes it.
    Loading(S),
    Open(S, usize),
}

impl<S: Clone> Book<S> {
    /// `files` are the files of an earlier process, the oldest first.
    pub(super) fn new(max_bytes: u64, max_entries: usize, files: Vec<(String, u64)>) -> Self {
        let mut book = Self {
            max_bytes,
            max_entries,
            places: HashMap::new(),
            used: 0,
            downloaded: Some(HashSet::new()),
        };
        for (id, bytes) in files {
            let place = Place {
                file: Some(bytes),
                held: Held::No,
                last_used: book.next_use(),
            };
            book.places.insert(id, place);
        }
        book
    }

    fn next_use(&mut self) -> u64 {
        self.used += 1;
        self.used
    }

    /// What the readers of this segment share. The one who gets a new one loads
    /// the segment.
    pub(super) fn slot(&mut self, id: &str, new: impl FnOnce() -> S) -> S {
        let last_used = self.next_use();
        let place = self.places.entry(id.to_owned()).or_insert(Place {
            file: None,
            held: Held::No,
            last_used,
        });
        place.last_used = last_used;
        match &place.held {
            Held::Loading(slot) | Held::Open(slot, _) => slot.clone(),
            Held::No => {
                let slot = new();
                place.held = Held::Loading(slot.clone());
                slot
            }
        }
    }

    pub(super) fn has_file(&self, id: &str) -> bool {
        self.places
            .get(id)
            .is_some_and(|place| place.file.is_some())
    }

    pub(super) fn lose_file(&mut self, id: &str) {
        if let Some(place) = self.places.get_mut(id) {
            place.file = None;
        }
    }

    /// A download of this segment ended. Returns whether it is the first one that
    /// came again because it had to make room, and only once.
    pub(super) fn is_first_return(&mut self, id: &str) -> bool {
        let is_return = match &mut self.downloaded {
            Some(downloaded) => !downloaded.insert(id.to_owned()),
            None => false,
        };
        if is_return {
            self.downloaded = None;
        }
        is_return
    }

    /// Give a segment that loads room for its file. Returns whose files must go
    /// first, or `None` if there cannot be room, and then nobody goes.
    pub(super) fn make_room(&mut self, id: &str, bytes: u64) -> Option<Vec<String>> {
        let gone = self.idle_beyond(self.file_bytes().checked_add(bytes)?)?;
        for id in &gone {
            self.places.remove(id);
        }
        self.places.get_mut(id)?.file = Some(bytes);
        Some(gone)
    }

    /// Whose files must go because the limit is smaller than it was.
    pub(super) fn shrink(&mut self) -> Vec<String> {
        let gone = self.idle_beyond(self.file_bytes()).unwrap_or_default();
        for id in &gone {
            self.places.remove(id);
        }
        gone
    }

    /// The oldest idle files without which `used` bytes are within the limit, or
    /// `None` if they are not enough.
    fn idle_beyond(&self, mut used: u64) -> Option<Vec<String>> {
        let mut idle: Vec<(u64, &String, u64)> = self
            .places
            .iter()
            .filter(|(_, place)| !matches!(place.held, Held::Loading(_)))
            .filter_map(|(id, place)| Some((place.last_used, id, place.file?)))
            .collect();
        idle.sort_unstable();
        let mut gone = Vec::new();
        for (_, id, bytes) in idle {
            if used <= self.max_bytes {
                break;
            }
            used -= bytes;
            gone.push(id.clone());
        }
        (used <= self.max_bytes).then_some(gone)
    }

    /// The segment is loaded. Others close until the open ones have few enough
    /// entries, and only the newest one without a file stays.
    pub(super) fn opened(&mut self, id: &str, entries: usize) {
        let Some(place) = self.places.get_mut(id) else {
            return;
        };
        if let Held::Loading(slot) = &place.held {
            place.held = Held::Open(slot.clone(), entries);
        }
        let mut total = 0;
        let mut others = Vec::new();
        for (other, place) in &self.places {
            if let Held::Open(_, entries) = place.held {
                total += entries;
                if other != id {
                    others.push((
                        place.file.is_some(),
                        place.last_used,
                        other.clone(),
                        entries,
                    ));
                }
            }
        }
        // Those without a file come first.
        others.sort_unstable();
        for (has_file, _, other, entries) in others {
            if has_file && total <= self.max_entries {
                break;
            }
            total -= entries;
            if !has_file {
                self.places.remove(&other);
            } else if let Some(place) = self.places.get_mut(&other) {
                place.held = Held::No;
            }
        }
    }

    /// Forget a segment, unless somebody already loads it again. Returns whether
    /// its file must go.
    pub(super) fn discard(&mut self, id: &str, is_same: impl FnOnce(&S) -> bool) -> bool {
        let is_held = match self.places.get(id).map(|place| &place.held) {
            Some(Held::Loading(slot) | Held::Open(slot, _)) => is_same(slot),
            Some(Held::No) | None => false,
        };
        if !is_held {
            return false;
        }
        // It comes again because it is damaged, not because it had no room.
        if let Some(downloaded) = &mut self.downloaded {
            downloaded.remove(id);
        }
        let place = self.places.remove(id);
        place.is_some_and(|place| place.file.is_some())
    }

    pub(super) fn file_bytes(&self) -> u64 {
        self.places.values().filter_map(|place| place.file).sum()
    }

    pub(super) fn files(&self) -> usize {
        let places = self.places.values();
        places.filter(|place| place.file.is_some()).count()
    }
}

#[cfg(test)]
mod tests;
