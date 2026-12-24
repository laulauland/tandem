use std::collections::BTreeMap;

use proptest::prelude::*;

use super::*;

const MAX_BYTES: u64 = 100;
const MAX_ENTRIES: usize = 50;

/// What the cache asks, in the order in which it can ask it.
#[derive(Debug, Clone)]
enum Step {
    Use(u8),
    /// Finish a load: with a file of this size, or without one.
    Load(u8, Option<u64>, usize),
    Fail(u8),
    /// A reader finds damage. The flag: it has an old slot.
    Damaged(u8, bool),
}

fn step() -> impl Strategy<Value = Step> {
    let id = 0..8u8;
    prop_oneof![
        3 => id.clone().prop_map(Step::Use),
        6 => (id.clone(), prop::option::weighted(0.8, 1..120u64), 0..70usize)
            .prop_map(|(id, bytes, entries)| Step::Load(id, bytes, entries)),
        1 => id.clone().prop_map(Step::Fail),
        1 => (id, any::<bool>()).prop_map(|(id, is_old)| Step::Damaged(id, is_old)),
    ]
}

#[derive(Debug, Clone, Default)]
struct Model {
    file: Option<u64>,
    slot: Option<u32>,
    entries: Option<usize>,
    last_used: usize,
}

fn assert_same(book: &Book<u32>, model: &BTreeMap<String, Model>) {
    assert_eq!(book.places.len(), model.len());
    for (id, expected) in model {
        assert_eq!(book.has_file(id), expected.file.is_some());
        let held = match book.places[id].held {
            Held::No => (None, None),
            Held::Loading(slot) => (Some(slot), None),
            Held::Open(slot, entries) => (Some(slot), Some(entries)),
        };
        assert_eq!(held, (expected.slot, expected.entries), "{id}");
    }
    let bytes: u64 = model.values().filter_map(|place| place.file).sum();
    assert_eq!(book.file_bytes(), bytes);
    assert!(bytes <= MAX_BYTES);
    let files = model.values().filter(|place| place.file.is_some());
    assert_eq!(book.files(), files.count());
}

/// The least recently used of those that `may_go`.
fn oldest(
    model: &BTreeMap<String, Model>,
    may_go: impl Fn(&str, &Model) -> bool,
) -> Option<String> {
    let candidates = model.iter().filter(|(id, place)| may_go(id, place));
    let oldest = candidates.min_by_key(|(_, place)| place.last_used);
    oldest.map(|(id, _)| id.clone())
}

fn open_entries(model: &BTreeMap<String, Model>) -> usize {
    model.values().filter_map(|place| place.entries).sum()
}

proptest! {
    #[test]
    fn the_book_does_what_a_simple_model_does(steps in prop::collection::vec(step(), 0..60)) {
        let mut book = Book::new(MAX_BYTES, MAX_ENTRIES, Vec::new());
        let mut model: BTreeMap<String, Model> = BTreeMap::new();
        for (now, step) in steps.into_iter().enumerate() {
            let new = now as u32;
            match step {
                Step::Use(id) => {
                    let id = id.to_string();
                    let place = model.entry(id.clone()).or_default();
                    place.last_used = now;
                    let slot = *place.slot.get_or_insert(new);
                    prop_assert_eq!(book.slot(&id, || new), slot);
                }
                Step::Load(id, bytes, entries) => {
                    let id = id.to_string();
                    let is_loading = |place: &Model| place.slot.is_some() && place.entries.is_none();
                    if !model.get(&id).is_some_and(is_loading) {
                        continue;
                    }
                    // The loader found its file damaged, or had none.
                    book.lose_file(&id);
                    model.get_mut(&id).unwrap().file = None;
                    if let Some(bytes) = bytes {
                        let mut after = model.clone();
                        after.get_mut(&id).unwrap().file = Some(bytes);
                        let mut gone = Vec::new();
                        let fits = loop {
                            if after.values().filter_map(|place| place.file).sum::<u64>() <= MAX_BYTES {
                                break true;
                            }
                            match oldest(&after, |_, place| place.file.is_some() && !is_loading(place)) {
                                Some(id) => gone.push(id),
                                None => break false,
                            }
                            after.remove(gone.last().unwrap());
                        };
                        prop_assert_eq!(book.make_room(&id, bytes), fits.then_some(gone));
                        if fits {
                            model = after;
                        }
                    }
                    book.opened(&id, entries);
                    model.get_mut(&id).unwrap().entries = Some(entries);
                    model.retain(|other, place| *other == id || place.entries.is_none() || place.file.is_some());
                    while open_entries(&model) > MAX_ENTRIES {
                        let Some(other) = oldest(&model, |other, place| other != id && place.entries.is_some()) else {
                            break;
                        };
                        let place = model.get_mut(&other).unwrap();
                        (place.slot, place.entries) = (None, None);
                    }
                }
                Step::Fail(id) => {
                    let id = id.to_string();
                    let slot = model.get(&id).and_then(|place| place.slot);
                    if let Some(slot) = slot {
                        book.lose_file(&id);
                        prop_assert!(!book.discard(&id, |other| *other == slot));
                        model.remove(&id);
                    }
                }
                Step::Damaged(id, is_old) => {
                    let id = id.to_string();
                    let slot = model.get(&id).and_then(|place| place.slot);
                    let place = slot.filter(|_| !is_old).and_then(|_| model.remove(&id));
                    let had_file = place.is_some_and(|place| place.file.is_some());
                    prop_assert_eq!(book.discard(&id, |other| !is_old && Some(*other) == slot), had_file);
                }
            }
            assert_same(&book, &model);
        }
    }
}

#[test]
fn the_oldest_files_of_an_earlier_process_go_first() {
    let files = [("a", 60), ("b", 30), ("c", 30), ("d", 40)];
    let files = files.map(|(id, bytes)| (id.to_owned(), bytes));
    let mut book: Book<u32> = Book::new(MAX_BYTES, MAX_ENTRIES, files.into());
    assert_eq!(book.shrink(), ["a"]);
    assert_eq!((book.file_bytes(), book.files()), (100, 3));
    assert_eq!(book.shrink(), Vec::<String>::new());
    book.slot("b", || 1);
    book.slot("e", || 2);
    // "b" loads, so its file stays.
    assert_eq!(book.make_room("e", 10), Some(vec!["c".to_owned()]));
}

#[test]
fn a_segment_that_comes_again_for_want_of_room_is_told_once() {
    let mut book: Book<u32> = Book::new(MAX_BYTES, MAX_ENTRIES, Vec::new());
    let load = |book: &mut Book<u32>, id: &str| {
        book.slot(id, || 1);
        let is_return = book.is_first_return(id);
        book.make_room(id, 60).unwrap();
        book.opened(id, 1);
        is_return
    };
    assert!(!load(&mut book, "damaged"));
    assert!(book.discard("damaged", |_| true));
    assert!(!load(&mut book, "damaged"));
    // Both together have no room.
    assert!(!load(&mut book, "other"));
    assert!(load(&mut book, "damaged"));
    assert!(!load(&mut book, "other"));
}
