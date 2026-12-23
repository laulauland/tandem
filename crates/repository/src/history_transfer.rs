//! Serving the operations that a client missed as one bounded stream.
//!
//! The client knows only the new heads, not the operations between them and
//! what it holds, so the walk happens here. It is a read of immutable data: it
//! does not look at the current heads, and it changes nothing.

use std::collections::{BTreeMap, HashSet};

use anyhow::{Context as _, Result};
use jj_tandem_jj::protos::simple_op_store;
use jj_tandem_protocol::hex::to_hex;
use jj_tandem_protocol::history_stream::{
    self, CommitKey, HistoryRecord, HistoryRequest, OperationKey, COMMIT_BASE_BYTES,
    MAX_RECORD_BYTES, MAX_RECORD_COMMITS, RECORD_BASE_BYTES,
};
use prost::Message as _;

use crate::{NotFound, Repository};

/// Small records are gathered into chunks of at least this size.
const CHUNK_BYTES: usize = 64 * 1024;

/// Where a response ends early. The bytes limit the operations that the walk
/// reads, and also what the response holds.
#[derive(Debug, Clone, Copy)]
pub struct HistoryLimits {
    pub bytes: usize,
    /// Includes the operations that the walk only passes. A read is a small
    /// local file, so even many take a fraction of a second.
    pub operation_reads: usize,
}

/// How a stream ended, for the request log.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HistorySummary {
    pub operations: usize,
    /// The bytes of the records.
    pub bytes: usize,
    pub more: bool,
}

/// An operation that the walk has read and not yet passed.
struct Pending {
    data: Vec<u8>,
    operation: simple_op_store::Operation,
}

/// Walks from the wanted operations to their ancestors, the latest end time
/// first, and leaves out what the held ones reach.
///
/// Clocks that disagree can make it give an operation before it learns that
/// the client holds it. That costs bytes and nothing else.
struct Walk<L> {
    load: L,
    queue: BTreeMap<(i64, OperationKey), Pending>,
    seen: HashSet<OperationKey>,
    held: HashSet<OperationKey>,
    limits: HistoryLimits,
    /// An operation was left unread because a limit was used up.
    cut: bool,
}

impl<L: FnMut(&OperationKey) -> Option<Vec<u8>>> Walk<L> {
    fn new(request: HistoryRequest, limits: HistoryLimits, load: L) -> Self {
        let mut walk = Self {
            load,
            queue: BTreeMap::new(),
            seen: HashSet::new(),
            held: request.held.iter().copied().collect(),
            limits,
            cut: false,
        };
        for id in request.wanted.into_iter().chain(request.held) {
            walk.enqueue(id);
        }
        walk
    }

    /// Without the operation there is nothing to give and no way past it. The
    /// client then reads it on its own and gets the reason.
    fn enqueue(&mut self, id: OperationKey) {
        if self.seen.contains(&id) {
            return;
        }
        if self.limits.operation_reads == 0 || self.limits.bytes == 0 {
            self.cut = true;
            return;
        }
        self.seen.insert(id);
        self.limits.operation_reads -= 1;
        let Some(data) = (self.load)(&id) else {
            return;
        };
        self.limits.bytes = self.limits.bytes.saturating_sub(data.len());
        let Ok(operation) = simple_op_store::Operation::decode(data.as_slice()) else {
            tracing::warn!(operation_id = %to_hex(&id), "cannot decode an operation");
            return;
        };
        let ended = operation
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.end_time)
            .map_or(0, |time| time.millis_since_epoch);
        self.queue.insert((ended, id), Pending { data, operation });
    }

    /// The next operation that the client lacks. After the last one, `cut`
    /// tells whether there are more.
    fn next(&mut self) -> Option<Pending> {
        loop {
            // The oldest first: what keeps a walk going is mostly an old branch.
            if self.cut || self.queue.keys().all(|(_, id)| self.held.contains(id)) {
                return None;
            }
            let ((_, id), pending) = self.queue.pop_last().expect("not all are held");
            let held = self.held.contains(&id);
            for parent in &pending.operation.parents {
                // The root operation of an old repository has another length.
                let Ok(parent) = OperationKey::try_from(parent.as_slice()) else {
                    continue;
                };
                if held {
                    self.held.insert(parent);
                }
                self.enqueue(parent);
            }
            if !held {
                return Some(pending);
            }
        }
    }
}

impl Repository {
    /// Send what `request` asks for through `emit`, which returns false once
    /// nobody is listening any more.
    pub fn stream_history(
        &self,
        request: HistoryRequest,
        limits: HistoryLimits,
        emit: impl FnMut(Vec<u8>) -> bool,
    ) -> HistorySummary {
        let walk = Walk::new(request, limits, |id| {
            // The root operation is not stored anywhere.
            if id.iter().all(|byte| *byte == 0) {
                return None;
            }
            let operation = readable("operation", id, || self.get_operation_sync(id))?;
            // One that is too large for a record counts as unreadable here.
            (operation.len() <= MAX_RECORD_BYTES - RECORD_BASE_BYTES).then_some(operation)
        });
        write_history(
            walk,
            limits.bytes,
            |pending| self.record(pending, MAX_RECORD_BYTES),
            emit,
        )
    }

    /// The operation, and what fits with it in `most_bytes`. The client reads
    /// the rest on its own.
    fn record(&self, pending: Pending, most_bytes: usize) -> HistoryRecord {
        let Pending { data, operation } = pending;
        let mut room = Room(most_bytes.saturating_sub(RECORD_BASE_BYTES + data.len()));
        let view_id = &operation.view_id;
        let view = room.fit(|| readable("view", view_id, || self.get_view_sync(view_id)));
        let commits = written_commits(&operation)
            .filter(|ids| room.reserve(ids.len() * COMMIT_BASE_BYTES))
            .unwrap_or_default()
            .into_iter()
            .map(|id| {
                let read = || self.get_object_sync("commit", &id);
                (id, room.fit(|| readable("commit", &id, read)))
            })
            .collect();
        HistoryRecord {
            operation: data,
            view,
            commits,
        }
    }
}

/// The commits that an operation wrote, or `None` if a record cannot name them.
fn written_commits(operation: &simple_op_store::Operation) -> Option<Vec<CommitKey>> {
    let written = &operation.commit_predecessors;
    if written.len() > MAX_RECORD_COMMITS {
        return None;
    }
    let id = |commit: &simple_op_store::CommitPredecessors| commit.commit_id[..].try_into().ok();
    written.iter().map(id).collect()
}

/// The bytes that a record can still take.
struct Room(usize);

impl Room {
    fn reserve(&mut self, bytes: usize) -> bool {
        let left = self.0.checked_sub(bytes);
        self.0 = left.unwrap_or(0);
        left.is_some()
    }

    /// What `read` gives, if it fits. After something that does not fit there
    /// is no room, so that nothing more is read only to be left out.
    fn fit(&mut self, read: impl FnOnce() -> Option<Vec<u8>>) -> Option<Vec<u8>> {
        if self.0 == 0 {
            return None;
        }
        read().filter(|data| self.reserve(data.len()))
    }
}

/// What `read` gives. One unreadable entry must not cost the caller the others;
/// the single read that follows reports the reason.
fn readable(kind: &str, id: &[u8], read: impl FnOnce() -> Result<Vec<u8>>) -> Option<Vec<u8>> {
    match read().with_context(|| format!("cannot stream {kind} {}", to_hex(id))) {
        Ok(data) => Some(data),
        Err(error) if error.is::<NotFound>() => None,
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "left an entry out of a stream");
            None
        }
    }
}

fn write_history<L: FnMut(&OperationKey) -> Option<Vec<u8>>>(
    mut walk: Walk<L>,
    byte_budget: usize,
    mut record: impl FnMut(Pending) -> HistoryRecord,
    mut emit: impl FnMut(Vec<u8>) -> bool,
) -> HistorySummary {
    let mut summary = HistorySummary::default();
    let mut chunk = Vec::new();
    history_stream::push_header(&mut chunk);
    while let Some(pending) = walk.next() {
        // Checked after the walk knows that there is more. The first record goes
        // out at any size, so that a large one does not stop the client for good.
        if summary.bytes >= byte_budget {
            summary.more = true;
            break;
        }
        let record = record(pending);
        let before = chunk.len();
        history_stream::push_record(&mut chunk, &record);
        summary.bytes += chunk.len() - before;
        summary.operations += 1;
        if chunk.len() >= CHUNK_BYTES && !emit(std::mem::take(&mut chunk)) {
            return summary;
        }
    }
    summary.more |= walk.cut;
    history_stream::push_end(&mut chunk, summary.operations, summary.more);
    emit(chunk);
    summary
}

#[cfg(test)]
mod tests;
