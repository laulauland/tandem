//! How many publishes may wait on one host, and for which repositories.
//!
//! Each waiting publish holds a thread. A slow repository takes many of them,
//! and must leave some for the others.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// One repository alone gets half of them: more than its lane can hold.
pub const PUBLISH_PLACES: usize = 640;

/// The places of one host.
pub struct PublishPlaces {
    /// `own` counts change only under this lock.
    free: Mutex<usize>,
}

impl Default for PublishPlaces {
    fn default() -> Self {
        Self {
            free: Mutex::new(PUBLISH_PLACES),
        }
    }
}

impl PublishPlaces {
    /// A repository gets a place while it has fewer than there are free ones.
    /// So a busy one never takes the last places, and several share equally.
    pub(super) fn take(self: &Arc<Self>, own: &Arc<AtomicUsize>) -> Option<PublishPlace> {
        let mut free = self.free();
        if own.load(Ordering::Relaxed) >= *free {
            return None;
        }
        *free -= 1;
        own.fetch_add(1, Ordering::Relaxed);
        Some(PublishPlace {
            host: self.clone(),
            own: own.clone(),
        })
    }

    fn free(&self) -> MutexGuard<'_, usize> {
        self.free.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A place on the host, for as long as this value lives.
pub struct PublishPlace {
    host: Arc<PublishPlaces>,
    own: Arc<AtomicUsize>,
}

impl Drop for PublishPlace {
    fn drop(&mut self) {
        let mut free = self.host.free();
        *free += 1;
        self.own.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn fill(host: &Arc<PublishPlaces>) -> Vec<PublishPlace> {
        let own = Arc::default();
        std::iter::from_fn(|| host.take(&own)).collect()
    }

    #[test]
    fn a_busy_repository_leaves_places_for_the_others() {
        let host = Arc::new(PublishPlaces::default());
        let held: Vec<_> = (0..4).map(|_| fill(&host)).collect();
        let sizes: Vec<_> = held.iter().map(Vec::len).collect();
        assert_eq!(sizes, [320, 160, 80, 40]);
        drop(held);
        assert_eq!(fill(&host).len(), 320);
    }

    proptest! {
        /// Who has no place gets one, unless every place is taken, and all come
        /// back.
        #[test]
        fn places_are_counted(moves in prop::collection::vec((0..12usize, any::<bool>()), 0..1500)) {
            let host = Arc::new(PublishPlaces::default());
            let owners: [Arc<AtomicUsize>; 12] = Default::default();
            let mut held: [Vec<PublishPlace>; 12] = Default::default();
            for (who, takes) in moves {
                let free = PUBLISH_PLACES - held.iter().map(Vec::len).sum::<usize>();
                if takes {
                    let place = host.take(&owners[who]);
                    prop_assert_eq!(place.is_some(), held[who].len() < free);
                    held[who].extend(place);
                } else {
                    held[who].pop();
                }
            }
            drop(held);
            prop_assert_eq!(*host.free(), PUBLISH_PLACES);
            prop_assert!(owners.iter().all(|own| own.load(Ordering::Relaxed) == 0));
        }
    }
}
