//! jj's file format for a part of the commit index.
//!
//! An index is a chain of segment files, and each file names the one below it.
//! jj reads these files, but syncs each one that it writes to the disk. Here
//! are the same bytes for a writer that does not sync; the tests compare them
//! with what jj writes. jj documents the format at
//! `ReadonlyCommitIndexSegment` in `jj-default-index`.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use anyhow::{ensure, Context as _, Result};
use jj_lib::backend::{ChangeId, CommitId};
use jj_lib::object_id::ObjectId as _;
use jj_tandem_protocol::hex::{from_hex, to_hex};

use crate::storage_v2::RawHashBytes;

const FORMAT_VERSION: u32 = 6;
/// Bytes of a row of the graph table before the commit id: the generation, two
/// parents, and the change id.
const GRAPH_FIELDS: usize = 16;
const NONE: u32 = !0;
/// Set in a field that holds an inverted position in an overflow table.
const OVERFLOW: u32 = 0x8000_0000;

/// One commit. Positions count from the lowest segment of the chain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Entry {
    pub(super) commit_id: CommitId,
    pub(super) change_id: ChangeId,
    generation: u32,
    parents: Vec<u32>,
}

/// One immutable segment file, with those below it. Its tables are not decoded,
/// because a segment can hold the whole history and most reads need little.
#[derive(Debug)]
pub(super) struct Segment {
    id: Vec<u8>,
    below: Option<Arc<Segment>>,
    /// The number of commits in the segments below.
    first: u32,
    count: u32,
    commit_len: usize,
    change_len: usize,
    graph: Vec<u8>,
    /// Local positions, sorted by the commit id.
    by_commit_id: Vec<u8>,
    change_ids: Vec<u8>,
    parent_overflow: Vec<u8>,
}

/// A segment that has no file yet.
pub(super) struct NewSegment {
    pub(super) id: Vec<u8>,
    pub(super) bytes: Vec<u8>,
}

/// Commits to add to an index.
#[derive(Default)]
pub(super) struct Draft {
    base: Option<Arc<Segment>>,
    entries: Vec<Entry>,
    added: BTreeMap<CommitId, u32>,
}

impl Segment {
    /// Read the segment file `id` in `dir`, and all below it.
    pub(super) fn load(
        dir: &Path,
        id: &[u8],
        commit_len: usize,
        change_len: usize,
    ) -> Result<Self> {
        let path = dir.join(to_hex(id));
        let read = || {
            let bytes = std::fs::read(&path)?;
            let mut input = Input(&bytes);
            let version = input.u32()?;
            ensure!(version == FORMAT_VERSION, "format version {version}");
            let name_len = input.u32()? as usize;
            let below = match std::str::from_utf8(input.take(name_len)?)? {
                "" => None,
                name => {
                    let id = from_hex(name)?;
                    Some(Arc::new(Self::load(dir, &id, commit_len, change_len)?))
                }
            };
            let first = below.as_ref().map_or(0, |below| below.len());
            let count = input.u32()?;
            let changes = input.u32()? as usize;
            let parent_overflow = input.u32()? as usize;
            let _change_overflow = input.u32()?;
            let commits = count as usize;
            let mut table = |len: usize| Ok::<_, anyhow::Error>(input.take(len)?.to_vec());
            let graph = table(commits * (GRAPH_FIELDS + commit_len))?;
            let by_commit_id = table(commits * 4)?;
            let change_ids = table(changes * change_len)?;
            table(changes * 4)?;
            Ok(Self {
                id: id.to_vec(),
                below,
                first,
                count,
                commit_len,
                change_len,
                graph,
                by_commit_id,
                change_ids,
                parent_overflow: table(parent_overflow * 4)?,
            })
        };
        read().with_context(|| format!("read the index segment {}", path.display()))
    }

    /// The number of commits in this segment and below.
    fn len(&self) -> u32 {
        self.first + self.count
    }

    /// This segment and those below it.
    fn chain(self: &Arc<Self>) -> impl Iterator<Item = &Arc<Self>> {
        std::iter::successors(Some(self), |segment| segment.below.as_ref())
    }

    fn position(self: &Arc<Self>, id: &CommitId) -> Option<u32> {
        self.chain().find_map(|segment| {
            let local = segment.local_position(id.as_bytes())?;
            Some(segment.first + local)
        })
    }

    fn local_position(&self, id: &[u8]) -> Option<u32> {
        let (mut low, mut high) = (0, self.count);
        while low < high {
            let middle = low + (high - low) / 2;
            let local = u32_at(&self.by_commit_id, middle);
            match self.commit_id(local).cmp(id) {
                Ordering::Less => low = middle + 1,
                Ordering::Equal => return Some(local),
                Ordering::Greater => high = middle,
            }
        }
        None
    }

    fn row(&self, local: u32) -> &[u8] {
        let len = GRAPH_FIELDS + self.commit_len;
        &self.graph[local as usize * len..][..len]
    }

    fn commit_id(&self, local: u32) -> &[u8] {
        &self.row(local)[GRAPH_FIELDS..]
    }

    fn local_entry(&self, local: u32) -> Entry {
        let field = |number| u32_at(self.row(local), number);
        let parents = match (field(1), field(2)) {
            // An overflow at zero has the same first field as no parent.
            (NONE, NONE) => vec![],
            (first, NONE) => vec![first],
            (first, second) if first & OVERFLOW == 0 => vec![first, second],
            (start, count) => (!start..!start + !count)
                .map(|at| u32_at(&self.parent_overflow, at))
                .collect(),
        };
        let change = field(3) as usize * self.change_len;
        Entry {
            commit_id: CommitId::from_bytes(self.commit_id(local)),
            change_id: ChangeId::from_bytes(&self.change_ids[change..][..self.change_len]),
            generation: field(0),
            parents,
        }
    }

    fn local_entries(&self) -> impl Iterator<Item = Entry> + '_ {
        (0..self.count).map(|local| self.local_entry(local))
    }

    fn entry(self: &Arc<Self>, position: u32) -> Entry {
        let mut chain = self.chain();
        let segment = chain
            .find(|segment| segment.first <= position)
            .expect("the lowest segment starts at zero");
        segment.local_entry(position - segment.first)
    }
}

impl Draft {
    pub(super) fn on(base: Option<Arc<Segment>>) -> Self {
        Self {
            base,
            ..Self::default()
        }
    }

    fn position(&self, id: &CommitId) -> Option<u32> {
        let in_base = || self.base.as_ref()?.position(id);
        self.added.get(id).copied().or_else(in_base)
    }

    pub(super) fn has(&self, id: &CommitId) -> bool {
        self.position(id).is_some()
    }

    fn first(&self) -> u32 {
        self.base.as_ref().map_or(0, |base| base.len())
    }

    fn entry(&self, position: u32) -> Entry {
        match (position.checked_sub(self.first()), &self.base) {
            (Some(local), _) => self.entries[local as usize].clone(),
            (None, Some(base)) => base.entry(position),
            (None, None) => unreachable!("without a base the first position is zero"),
        }
    }

    /// Add a commit whose parents are there. Does nothing if it is there too.
    pub(super) fn add(
        &mut self,
        commit_id: &CommitId,
        change_id: &ChangeId,
        parents: &[CommitId],
    ) -> Result<()> {
        if self.has(commit_id) {
            return Ok(());
        }
        let parents = parents
            .iter()
            .map(|id| self.position(id).context("a parent is not in the index"))
            .collect::<Result<Vec<_>>>()?;
        let generations = parents
            .iter()
            .map(|parent| self.entry(*parent).generation + 1);
        let entry = Entry {
            commit_id: commit_id.clone(),
            change_id: change_id.clone(),
            generation: generations.max().unwrap_or(0),
            parents,
        };
        let position = self.first() + self.entries.len() as u32;
        self.added.insert(commit_id.clone(), position);
        self.entries.push(entry);
        Ok(())
    }

    /// Add what another index has more.
    pub(super) fn merge(&mut self, other: &Arc<Segment>) -> Result<()> {
        let shared = |segment: &Segment| {
            let mut chain = self.base.iter().flat_map(|base| base.chain());
            chain.any(|own| own.id == segment.id)
        };
        let mut segments: Vec<_> = other.chain().take_while(|other| !shared(other)).collect();
        while let Some(segment) = segments.pop() {
            for entry in segment.local_entries() {
                let parents: Vec<CommitId> = entry
                    .parents
                    .iter()
                    .map(|parent| other.entry(*parent).commit_id)
                    .collect();
                self.add(&entry.commit_id, &entry.change_id, &parents)?;
            }
        }
        Ok(())
    }

    /// The segment that holds the new commits. `Err` is the id of the base: it
    /// has all commits already.
    ///
    /// The new segment also takes the place of small segments below it, by the
    /// same rule as jj, so that the chain stays short.
    pub(super) fn finish(self) -> Result<NewSegment, Vec<u8>> {
        let mut base = self.base;
        if self.entries.is_empty() {
            if let Some(base) = base {
                return Err(base.id.clone());
            }
        }
        let mut parts = vec![self.entries];
        let mut count = parts[0].len();
        while let Some(below) = &base {
            let below_count = below.count as usize;
            if 2 * count < below_count {
                break;
            }
            count += below_count;
            parts.push(below.local_entries().collect());
            base = below.below.clone();
        }
        // The positions of the commits stay the same.
        let entries: Vec<Entry> = parts.into_iter().rev().flatten().collect();
        let bytes = encode(base.as_deref(), &entries);
        let id = jj_lib::content_hash::blake2b_hash(&RawHashBytes(&bytes)).to_vec();
        Ok(NewSegment { id, bytes })
    }
}

fn encode(below: Option<&Segment>, entries: &[Entry]) -> Vec<u8> {
    let mut by_commit_id = BTreeMap::new();
    let mut by_change_id: BTreeMap<&ChangeId, Vec<u32>> = BTreeMap::new();
    for (local, entry) in (0..).zip(entries) {
        by_commit_id.insert(&entry.commit_id, local);
        by_change_id
            .entry(&entry.change_id)
            .or_default()
            .push(local);
    }
    let change_positions: BTreeMap<&ChangeId, u32> =
        by_change_id.keys().copied().zip(0u32..).collect();

    let mut parent_overflow: Vec<u32> = Vec::new();
    let mut graph = Vec::new();
    for entry in entries {
        put(&mut graph, entry.generation);
        let (first, second) = match entry.parents[..] {
            [] => (NONE, NONE),
            [first] => (first, NONE),
            [first, second] => (first, second),
            _ => {
                let start = parent_overflow.len() as u32;
                parent_overflow.extend(&entry.parents);
                (!start, !(entry.parents.len() as u32))
            }
        };
        put(&mut graph, first);
        put(&mut graph, second);
        put(&mut graph, change_positions[&entry.change_id]);
        graph.extend(entry.commit_id.as_bytes());
    }
    let mut change_overflow: Vec<u32> = Vec::new();
    let mut changes = Vec::new();
    for commits in by_change_id.values() {
        let position = match commits[..] {
            [only] => only,
            _ => {
                let start = change_overflow.len() as u32;
                change_overflow.extend(commits);
                !start
            }
        };
        put(&mut changes, position);
    }

    let mut out = Vec::new();
    put(&mut out, FORMAT_VERSION);
    let below = below.map(|below| to_hex(&below.id)).unwrap_or_default();
    put(&mut out, below.len() as u32);
    out.extend(below.as_bytes());
    put(&mut out, entries.len() as u32);
    put(&mut out, by_change_id.len() as u32);
    put(&mut out, parent_overflow.len() as u32);
    put(&mut out, change_overflow.len() as u32);
    out.extend(graph);
    by_commit_id
        .values()
        .for_each(|local| put(&mut out, *local));
    by_change_id.keys().for_each(|id| out.extend(id.as_bytes()));
    out.extend(changes);
    let overflows = parent_overflow.iter().chain(&change_overflow);
    overflows.for_each(|position| put(&mut out, *position));
    out
}

fn put(out: &mut Vec<u8>, value: u32) {
    out.extend(value.to_le_bytes());
}

fn u32_at(table: &[u8], index: u32) -> u32 {
    let (values, _) = table.as_chunks::<4>();
    u32::from_le_bytes(values[index as usize])
}

struct Input<'a>(&'a [u8]);

impl<'a> Input<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(len).context("the file is short")?;
        self.0 = tail;
        Ok(head)
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into()?))
    }
}
