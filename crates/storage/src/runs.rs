//! Immutable sorted tables that say in which segment each object is
//! (`TDMRUN\0\x01`).
//!
//! A checkpoint names a list of runs, the newest first, and the newest run that
//! knows an object decides. So a compaction writes only a table of what is new,
//! and merges old tables without a look at the objects.
//!
//! A run is searched in the form in which it is stored: the ids of one kind lie
//! sorted in one block, and a second block has a number for each of them.

use anyhow::{bail, ensure, Context as _, Result};
use std::collections::BTreeMap;

use crate::segments::blake2b_256_hex;

const RUN_MAGIC: &[u8; 8] = b"TDMRUN\0\x01";
const SEGMENT_ID_LEN: usize = 32;
const SECTION_HEADER_LEN: usize = 1 + 1 + 4;
const REF_LEN: usize = 4;
const INCOMPLETE: u32 = 1 << 31;
const LOSSY: u32 = 1 << 30;
const SEGMENT_MASK: u32 = LOSSY - 1;

pub fn run_key(run_id: &str) -> String {
    format!("runs/{run_id}.run")
}

/// What a run knows about one object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location<S = String> {
    /// The segment that has the object.
    pub segment: S,
    /// The object may name another one that the bucket does not have.
    pub incomplete: bool,
    /// The record in the segment gives another id: jj can read it, but nobody
    /// can write the object from it.
    pub lossy: bool,
}

impl Location<&str> {
    pub fn to_owned(self) -> Location {
        Location {
            segment: self.segment.to_string(),
            incomplete: self.incomplete,
            lossy: self.lossy,
        }
    }
}

/// The objects of one kind whose ids have the same length.
#[derive(Debug, Clone)]
struct Section {
    kind: u8,
    id_len: usize,
    count: usize,
    /// Where the ids start in the file. The references come after them.
    ids: usize,
}

impl Section {
    fn refs(&self) -> usize {
        self.ids + self.count * self.id_len
    }

    fn end(&self) -> usize {
        self.refs() + self.count * REF_LEN
    }
}

#[derive(Debug)]
pub struct Run {
    id: String,
    bytes: Vec<u8>,
    segments: Vec<String>,
    sections: Vec<Section>,
    len: usize,
    lossy: Vec<(u8, Vec<u8>)>,
}

impl Run {
    pub fn open(bytes: Vec<u8>) -> Result<Self> {
        let mut input = Input(&bytes);
        ensure!(input.take(8)? == RUN_MAGIC, "bad run magic");
        let segment_count = input.u32()? as usize;
        let mut segments = Vec::new();
        for _ in 0..segment_count {
            segments.push(to_hex(input.take(SEGMENT_ID_LEN)?));
        }
        let section_count = input.u32()?;
        let mut headers = Vec::new();
        for _ in 0..section_count {
            let header = input.take(SECTION_HEADER_LEN)?;
            let count = u32::from_le_bytes(header[2..].try_into().expect("four bytes"));
            headers.push((header[0], header[1] as usize, count as usize));
        }
        ensure!(
            headers.is_sorted_by_key(|&(kind, id_len, _)| (kind, id_len)),
            "run sections are not sorted"
        );
        let mut sections = Vec::new();
        for (kind, id_len, count) in headers {
            let ids = bytes.len() - input.0.len();
            let ids_len = count.checked_mul(id_len).context("run section overflow")?;
            let refs_len = count.checked_mul(REF_LEN).context("run section overflow")?;
            let table = input.take(ids_len)?;
            ensure!(
                id_len > 0 && table.chunks_exact(id_len).is_sorted_by(|a, b| a < b),
                "the ids of a run are not strictly sorted"
            );
            for reference in input.take(refs_len)?.chunks_exact(REF_LEN) {
                let reference = u32::from_le_bytes(reference.try_into().expect("four bytes"));
                ensure!(
                    ((reference & SEGMENT_MASK) as usize) < segments.len(),
                    "a run names a segment that is not in its table"
                );
            }
            sections.push(Section {
                kind,
                id_len,
                count,
                ids,
            });
        }
        ensure!(input.0.is_empty(), "a run has trailing bytes");
        let id = blake2b_256_hex(&bytes);
        let len = sections.iter().map(|section| section.count).sum();
        let mut run = Self {
            id,
            bytes,
            segments,
            sections,
            len,
            lossy: Vec::new(),
        };
        let lossy = run.iter().filter(|(_, _, location)| location.lossy);
        run.lossy = lossy.map(|(kind, id, _)| (kind, id.to_vec())).collect();
        Ok(run)
    }

    /// The hash of the stored bytes.
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The segments that its objects are in.
    pub fn segments(&self) -> &[String] {
        &self.segments
    }

    /// The kinds and ids of its lossy objects.
    pub fn lossy(&self) -> &[(u8, Vec<u8>)] {
        &self.lossy
    }

    pub fn get(&self, kind: u8, id: &[u8]) -> Option<Location<&str>> {
        let section = self
            .sections
            .iter()
            .find(|section| section.kind == kind && section.id_len == id.len())?;
        let position = self.lower_bound(section, id);
        (position < section.count && self.id_at(section, position) == id)
            .then(|| self.location_at(section, position))
    }

    /// Every object with its kind, sorted by kind, then by the length of the id,
    /// then by id.
    pub fn iter(&self) -> impl Iterator<Item = (u8, &[u8], Location<&str>)> {
        self.sections.iter().flat_map(move |section| {
            (0..section.count).map(move |at| {
                let location = self.location_at(section, at);
                (section.kind, self.id_at(section, at), location)
            })
        })
    }

    /// The ids of `kind` whose lowercase hex starts with `prefix`.
    pub fn ids_with_prefix<'a>(
        &'a self,
        kind: u8,
        prefix: &'a str,
    ) -> impl Iterator<Item = &'a [u8]> {
        // An odd digit and all other digits that are not there count as zero.
        let digit = |byte: &u8| char::from(*byte).to_digit(16).unwrap_or(0) as u8;
        let start: Vec<u8> = prefix
            .as_bytes()
            .chunks(2)
            .map(|pair| digit(&pair[0]) << 4 | pair.get(1).map_or(0, digit))
            .collect();
        let sections = self.sections.iter();
        sections
            .filter(move |section| section.kind == kind)
            .flat_map(move |section| {
                (self.lower_bound(section, &start)..section.count)
                    .map(move |at| self.id_at(section, at))
                    .take_while(move |id| to_hex(id).starts_with(prefix))
            })
    }

    /// One run with what the `runs`, the newest first, know together. Reads each
    /// of them once from front to back.
    pub fn merge(runs: &[&Run]) -> Result<Vec<u8>> {
        let mut out = Encoder::default();
        let mut inputs: Vec<_> = runs.iter().map(|run| run.iter().peekable()).collect();
        loop {
            let next = inputs
                .iter_mut()
                .filter_map(|input| input.peek().map(|&(kind, id, _)| (kind, id.len(), id)))
                .min();
            let Some(next) = next else {
                return out.finish();
            };
            let mut newest = None;
            for input in &mut inputs {
                let same = input.next_if(|&(kind, id, _)| (kind, id.len(), id) == next);
                newest = newest.or(same);
            }
            let (kind, id, location) = newest.expect("one input had the smallest id");
            out.push(kind, id, &location)?;
        }
    }

    /// Where `id` is or would be.
    fn lower_bound(&self, section: &Section, id: &[u8]) -> usize {
        let (mut low, mut high) = (0, section.count);
        while low < high {
            let middle = low + (high - low) / 2;
            if self.id_at(section, middle) < id {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        low
    }

    fn id_at(&self, section: &Section, position: usize) -> &[u8] {
        let start = section.ids + position * section.id_len;
        &self.bytes[start..start + section.id_len]
    }

    fn location_at(&self, section: &Section, position: usize) -> Location<&str> {
        let start = section.refs() + position * REF_LEN;
        debug_assert!(start < section.end());
        let bytes = self.bytes[start..start + REF_LEN].try_into();
        let reference = u32::from_le_bytes(bytes.expect("four bytes"));
        Location {
            segment: &self.segments[(reference & SEGMENT_MASK) as usize],
            incomplete: reference & INCOMPLETE != 0,
            lossy: reference & LOSSY != 0,
        }
    }
}

/// Encode the run of `objects`, which are by kind and id.
pub fn encode_run(objects: &BTreeMap<(u8, Vec<u8>), Location>) -> Result<Vec<u8>> {
    let mut sorted: Vec<_> = objects.iter().collect();
    sorted.sort_by_key(|((kind, id), _)| (*kind, id.len(), id));
    let mut out = Encoder::default();
    for ((kind, id), location) in sorted {
        let location = Location {
            segment: &location.segment[..],
            incomplete: location.incomplete,
            lossy: location.lossy,
        };
        out.push(*kind, id, &location)?;
    }
    out.finish()
}

/// How many of the older runs, given by their sizes from the newest to the
/// oldest, a new run of `new` objects takes in: all up to the last one that is not
/// larger than what is newer than it.
///
/// So each run that stays is larger than all newer ones together, and `n` objects
/// are in at most `log2(n) + 1` runs. A run that is taken in is not larger than
/// the last one, and that one not larger than the rest, so the new run is at least
/// two times as large. Each object is thus written at most `log2(n) + 1` times.
pub fn runs_to_merge(new: usize, older: impl IntoIterator<Item = usize>) -> usize {
    let mut newer = new;
    let mut taken = 0;
    for (index, older) in older.into_iter().enumerate() {
        if older <= newer {
            taken = index + 1;
        }
        newer += older;
    }
    taken
}

#[derive(Default)]
struct Encoder<'a> {
    segments: BTreeMap<&'a str, u32>,
    order: Vec<&'a str>,
    sections: Vec<EncodedSection>,
}

struct EncodedSection {
    kind: u8,
    id_len: u8,
    count: u32,
    ids: Vec<u8>,
    refs: Vec<u8>,
}

impl<'a> Encoder<'a> {
    /// The objects come in the order of [`Run::iter`].
    fn push(&mut self, kind: u8, id: &[u8], location: &Location<&'a str>) -> Result<()> {
        let next = self.order.len() as u32;
        let segment = *self.segments.entry(location.segment).or_insert_with(|| {
            self.order.push(location.segment);
            next
        });
        ensure!(segment < SEGMENT_MASK, "a run names too many segments");
        let id_len = u8::try_from(id.len()).context("an object id is too long for a run")?;
        ensure!(id_len > 0, "an object has an empty id");
        let is_new = |section: &EncodedSection| (section.kind, section.id_len) != (kind, id_len);
        if self.sections.last().is_none_or(is_new) {
            self.sections.push(EncodedSection {
                kind,
                id_len,
                count: 0,
                ids: Vec::new(),
                refs: Vec::new(),
            });
        }
        let section = self.sections.last_mut().expect("a section was just added");
        section.count = section
            .count
            .checked_add(1)
            .context("too many objects in a run")?;
        section.ids.extend_from_slice(id);
        let mut reference = segment;
        if location.incomplete {
            reference |= INCOMPLETE;
        }
        if location.lossy {
            reference |= LOSSY;
        }
        section.refs.extend_from_slice(&reference.to_le_bytes());
        Ok(())
    }

    fn finish(self) -> Result<Vec<u8>> {
        let mut bytes = RUN_MAGIC.to_vec();
        bytes.extend_from_slice(&(self.order.len() as u32).to_le_bytes());
        for segment in self.order {
            bytes.extend_from_slice(&segment_id_bytes(segment)?);
        }
        bytes.extend_from_slice(&(self.sections.len() as u32).to_le_bytes());
        for section in &self.sections {
            bytes.extend_from_slice(&[section.kind, section.id_len]);
            bytes.extend_from_slice(&section.count.to_le_bytes());
        }
        for section in self.sections {
            bytes.extend_from_slice(&section.ids);
            bytes.extend_from_slice(&section.refs);
        }
        Ok(bytes)
    }
}

fn segment_id_bytes(id: &str) -> Result<[u8; SEGMENT_ID_LEN]> {
    let mut bytes = [0; SEGMENT_ID_LEN];
    let is_id = id.len() == 2 * SEGMENT_ID_LEN
        && id
            .bytes()
            .all(|digit| matches!(digit, b'0'..=b'9' | b'a'..=b'f'));
    ensure!(is_id, "invalid segment id {id:?}");
    for (byte, digits) in bytes.iter_mut().zip(id.as_bytes().chunks_exact(2)) {
        let digits = std::str::from_utf8(digits).expect("checked above");
        *byte = u8::from_str_radix(digits, 16).expect("checked above");
    }
    Ok(bytes)
}

pub(crate) fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    bytes
        .iter()
        .flat_map(|byte| [byte >> 4, byte & 15])
        .map(|digit| char::from(DIGITS[digit as usize]))
        .collect()
}

struct Input<'a>(&'a [u8]);

impl<'a> Input<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let Some((taken, rest)) = self.0.split_at_checked(len) else {
            bail!("a run is truncated");
        };
        self.0 = rest;
        Ok(taken)
    }

    fn u32(&mut self) -> Result<u32> {
        let bytes = self.take(4)?.try_into().expect("four bytes");
        Ok(u32::from_le_bytes(bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    type Objects = BTreeMap<(u8, Vec<u8>), Location>;

    /// Few ids, so that runs overlap and prefixes are shared.
    fn objects() -> impl Strategy<Value = Objects> {
        let id = prop_oneof![
            prop::collection::vec(0..4_u8, 2),
            prop::collection::vec(prop_oneof![Just(0x10_u8), Just(0x1f), Just(0xff)], 3),
        ];
        let location =
            (0..4_u8, any::<bool>(), any::<bool>()).prop_map(|(segment, incomplete, lossy)| {
                Location {
                    segment: to_hex(&[segment; SEGMENT_ID_LEN]),
                    incomplete,
                    lossy,
                }
            });
        prop::collection::btree_map((1..4_u8, id), location, 0..24)
    }

    fn open(objects: &Objects) -> Run {
        Run::open(encode_run(objects).unwrap()).unwrap()
    }

    fn contents(run: &Run) -> Objects {
        run.iter()
            .map(|(kind, id, location)| ((kind, id.to_vec()), location.to_owned()))
            .collect()
    }

    proptest! {
        #[test]
        fn a_run_gives_back_its_objects(objects in objects(), others in objects()) {
            let run = open(&objects);
            prop_assert_eq!(&contents(&run), &objects);
            let lossy: Vec<_> = run.lossy().to_vec();
            prop_assert_eq!(lossy.len(), objects.values().filter(|location| location.lossy).count());
            prop_assert!(lossy.iter().all(|key| objects[key].lossy));
            prop_assert_eq!((run.len(), run.is_empty()), (objects.len(), objects.is_empty()));
            for (kind, id) in objects.keys().chain(others.keys()) {
                let expected = objects.get(&(*kind, id.clone())).cloned();
                prop_assert_eq!(run.get(*kind, id).map(Location::to_owned), expected);
            }
        }

        #[test]
        fn a_prefix_finds_the_same_ids_as_a_scan(objects in objects(), prefix in "[01f]{0,7}") {
            let run = open(&objects);
            for kind in 0..5 {
                let mut found: Vec<_> = run.ids_with_prefix(kind, &prefix).map(to_hex).collect();
                found.sort();
                let ids = objects.keys().filter(|(of, _)| *of == kind);
                let mut expected: Vec<_> = ids
                    .map(|(_, id)| to_hex(id))
                    .filter(|id| id.starts_with(&prefix))
                    .collect();
                expected.sort();
                prop_assert_eq!(found, expected);
            }
        }

        #[test]
        fn in_a_merge_the_newest_run_wins(runs in prop::collection::vec(objects(), 0..5)) {
            let opened: Vec<Run> = runs.iter().map(open).collect();
            let merged = Run::merge(&opened.iter().collect::<Vec<_>>()).unwrap();
            let mut expected = Objects::new();
            for run in runs.iter().rev() {
                expected.extend(run.clone());
            }
            // The same bytes as if it had been written at once.
            prop_assert_eq!(&merged, &encode_run(&expected).unwrap());
            let merged = Run::open(merged).unwrap();
            let named: std::collections::BTreeSet<_> =
                expected.values().map(|location| location.segment.clone()).collect();
            prop_assert_eq!(merged.segments().iter().cloned().collect::<std::collections::BTreeSet<_>>(), named);
        }

        #[test]
        fn no_damage_makes_a_panic(objects in objects(), at in any::<prop::sample::Index>(), to in any::<u8>()) {
            let bytes = encode_run(&objects).unwrap();
            let at = at.index(bytes.len());
            prop_assert!(Run::open(bytes[..at].to_vec()).is_err());
            let mut damaged = bytes.clone();
            damaged[at] = to;
            if let Ok(run) = Run::open(damaged) {
                prop_assert_eq!(run.id() == open(&objects).id(), to == bytes[at]);
                prop_assert_eq!(run.iter().count(), run.len());
            }
            let longer = [&bytes[..], &[0]].concat();
            prop_assert!(Run::open(longer).is_err());
        }

        /// However large the compactions are, few runs stay and few entries are
        /// copied.
        #[test]
        fn the_number_of_runs_and_of_copies_is_logarithmic(sizes in sizes()) {
            let mut runs: Vec<usize> = Vec::new();
            let mut written = 0;
            for &size in &sizes {
                let taken = runs_to_merge(size, runs.iter().copied());
                let merged = size + runs[..taken].iter().sum::<usize>();
                prop_assert!(runs[..taken].iter().all(|run| 2 * run <= merged));
                runs.splice(..taken, [merged]);
                written += merged;
                // Nothing to add gives no reason to merge.
                prop_assert_eq!(runs_to_merge(0, runs.iter().copied()), 0);
            }
            let total: usize = sizes.iter().sum();
            let levels = total.ilog2() as usize + 1;
            prop_assert_eq!(runs.iter().sum::<usize>(), total);
            prop_assert!(runs.len() <= levels, "{} runs, limit {levels}", runs.len());
            prop_assert!(written <= total * levels, "{written} of {total}");
        }
    }

    /// Series of compactions that grow, shrink, double or stay equal, one after
    /// the other. Random sizes alone do not find the bad ones.
    fn sizes() -> impl Strategy<Value = Vec<usize>> {
        let series = prop_oneof![
            prop::collection::vec(1..5_000_usize, 1..100),
            (1..300_usize).prop_map(|n| (1..=n).rev().collect()),
            (1..300_usize).prop_map(|n| (1..=n).collect()),
            (1..5_000_usize, 1..100_usize).prop_map(|(size, n)| vec![size; n]),
            (1..16_u32).prop_map(|n| (0..n).map(|bit| 1 << bit).collect()),
            (1..16_u32).prop_map(|n| (0..n).rev().map(|bit| 1 << bit).collect()),
            (1..16_u32).prop_map(|n| (0..n).rev().map(|bit| (1 << bit) + 1).collect()),
        ];
        prop::collection::vec(series, 1..5).prop_map(|series| series.concat())
    }

    #[test]
    fn a_run_takes_in_only_runs_that_are_not_larger() {
        assert_eq!(runs_to_merge(10, []), 0);
        assert_eq!(runs_to_merge(10, [10]), 1);
        assert_eq!(runs_to_merge(10, [11]), 0);
        assert_eq!(runs_to_merge(10, [10, 20, 41]), 2);
    }

    #[test]
    fn an_id_that_does_not_fit_is_refused() {
        let location = |segment: String| Location {
            segment,
            incomplete: false,
            lossy: false,
        };
        let encode = |id: Vec<u8>, segment: &str| {
            encode_run(&BTreeMap::from([((1, id), location(segment.into()))]))
        };
        let segment = "ab".repeat(32);
        assert!(encode(vec![0; 255], &segment).is_ok());
        for (id, segment) in [
            (vec![], &segment[..]),
            (vec![0; 256], &segment),
            (vec![0], "ab"),
            (vec![0], &"AB".repeat(32)),
        ] {
            assert!(encode(id, segment).is_err());
        }
    }
}
