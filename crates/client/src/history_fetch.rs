//! Bringing the operations of other writers into the cache in few round trips.
//!
//! When jj loads new heads, it reads every operation that it has not seen, the
//! view of each, and the commits that are new in these, one after the other. This runs
//! before that and asks for all of them together. jj then finds them in the
//! cache and resolves the heads as it always does. What this could not get, jj
//! reads on its own, so a failure here costs time and nothing else.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::BufReader;

use anyhow::{bail, ensure, Context as _, Result};
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::{Operation, View};
use jj_tandem_jj::ids;
use jj_tandem_protocol::hex::to_hex;
use jj_tandem_protocol::history_stream::{
    CommitKey, HistoryItem, HistoryReader, HistoryRecord, HistoryRequest, OperationKey,
    MAX_REQUEST_IDS,
};
use jj_tandem_protocol::wire::{self, RepoCapability};

use crate::cache::{
    entry_size, RepositoryCache, NAMESPACE_COMMIT, NAMESPACE_OPERATION, NAMESPACE_VIEW,
};
use crate::http_client::HeadsState;
use crate::retry::{Failure, Retry};
use crate::{verify, TandemClient};

const READ_BUFFER_BYTES: usize = 128 * 1024;

/// How many operations one request names as known. The head of this workspace
/// alone is enough in most cases. The rest are for one that was away.
const MAX_HELD: usize = MAX_REQUEST_IDS / 2;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct HistorySummary {
    pub requests: usize,
    pub operations: usize,
}

impl TandemClient {
    /// Cache what jj is about to read for `state`, as far as the server gives
    /// it. Only reads: it neither resolves heads nor publishes.
    ///
    /// Call this before anything reads a head on its own: a head in the cache
    /// says that its ancestors are there too, and the server then leaves them
    /// out.
    pub fn prefetch_history(&self, state: &HeadsState, workspace_id: &str) {
        match self.fetch_history(state, workspace_id) {
            Ok(HistorySummary { requests: 0, .. }) => {}
            Ok(summary) => tracing::debug!(
                requests = summary.requests,
                operations = summary.operations,
                "fetched the operations of other writers"
            ),
            Err(error) => tracing::warn!(
                error = %format!("{error:#}"),
                "cannot fetch operations together; jj reads them one by one"
            ),
        }
    }

    fn fetch_history(&self, state: &HeadsState, workspace_id: &str) -> Result<HistorySummary> {
        let Some(cache) = self.cache() else {
            return Ok(HistorySummary::default());
        };
        if !self.supports_capability(RepoCapability::HistoryStream) {
            return Ok(HistorySummary::default());
        }
        let own_head = state.workspace_heads.get(workspace_id);
        let mut arrivals = Arrivals::new(cache);
        for head in state.heads.iter().chain(own_head) {
            arrivals.want(head);
        }
        if arrivals.is_complete() {
            return Ok(HistorySummary::default());
        }
        // Own head first: what this workspace saw last is close to it.
        let held: Vec<OperationKey> = own_head
            .into_iter()
            .chain(state.workspace_heads.values())
            .filter_map(|head| OperationKey::try_from(head.as_slice()).ok())
            .filter(|head| cache.probably_contains(NAMESPACE_OPERATION, head))
            .take(MAX_HELD)
            .collect();
        let result = self.fetch_arrivals(&held, MAX_REQUEST_IDS, &mut arrivals);
        let operations = arrivals.operations.len();
        // Also after a failure: jj goes on from there, one by one.
        arrivals.install();
        result.map(|requests| HistorySummary {
            requests,
            operations,
        })
    }

    /// Ask with at most `most_ids` in a request until every missing operation
    /// arrived or is known to be absent. Returns the number of requests.
    fn fetch_arrivals(
        &self,
        held: &[OperationKey],
        most_ids: usize,
        arrivals: &mut Arrivals,
    ) -> Result<usize> {
        let mut requests = 0;
        let mut retry = Retry::new(self.first_wait);
        loop {
            let before = arrivals.settled();
            requests += 1;
            arrivals.ask_for_some(most_ids - held.len());
            let result = self.fetch_history_part(held, arrivals);
            let progress = arrivals.settled() > before;
            if progress {
                retry = Retry::new(self.first_wait);
            }
            match result {
                // After a break only the end mark is missing.
                Ok(()) | Err(Failure::Broken(_)) if arrivals.is_complete() => return Ok(requests),
                Ok(()) if progress => {}
                Ok(()) => bail!("the server gave no operation that is missing here"),
                Err(failure) => retry.wait(failure)?,
            }
        }
    }

    fn fetch_history_part(
        &self,
        held: &[OperationKey],
        arrivals: &mut Arrivals,
    ) -> Result<(), Failure> {
        let broken = |error: wire::WireError| Failure::Broken(error.into());
        let request = HistoryRequest {
            wanted: arrivals.asked.iter().copied().collect(),
            held: held.to_vec(),
        };
        let response = self
            .request_history(&request)
            .map_err(Failure::of_transport)?;
        let response = Failure::check(response, "fetch operations")?;
        let input = BufReader::with_capacity(READ_BUFFER_BYTES, response);
        let mut records = HistoryReader::new(input).map_err(broken)?;
        loop {
            match records.next_item().map_err(broken)? {
                // The server could not know that this machine has the rest.
                // Hanging up is cheaper than reading it.
                HistoryItem::Record(_) if arrivals.asked.is_empty() => return Ok(()),
                HistoryItem::Record(record) => arrivals.accept(record).map_err(Failure::Final)?,
                HistoryItem::End { more: true } => return Ok(()),
                HistoryItem::End { more: false } => {
                    arrivals.give_up_what_was_asked();
                    return Ok(());
                }
            }
        }
    }
}

/// What has arrived, and what is missing here. A missing operation is in one of
/// the three sets until it arrives.
///
/// An operation in the cache says that its ancestors are there too, and the
/// next fetch stops at it. So operations are written last, by `install`.
struct Arrivals<'a> {
    cache: &'a RepositoryCache,
    /// Not in a request yet.
    waiting: BTreeSet<OperationKey>,
    /// The current request names them, or operations that came with it do.
    asked: BTreeSet<OperationKey>,
    /// The server was asked and does not have them, or cannot read them.
    absent: BTreeSet<OperationKey>,
    /// What the current response gave, wanted or not.
    given: BTreeSet<OperationKey>,
    operations: BTreeMap<OperationKey, Arrived>,
    /// What this fetch takes in the cache.
    stored: u64,
}

struct Arrived {
    data: Vec<u8>,
    /// Those that were missing here.
    parents: Vec<OperationKey>,
}

impl<'a> Arrivals<'a> {
    fn new(cache: &'a RepositoryCache) -> Self {
        Self {
            cache,
            waiting: BTreeSet::new(),
            asked: BTreeSet::new(),
            absent: BTreeSet::new(),
            given: BTreeSet::new(),
            operations: BTreeMap::new(),
            stored: 0,
        }
    }

    fn want(&mut self, id: &[u8]) {
        if let Some(id) = self.missing(id) {
            self.waiting.insert(id);
        }
    }

    /// The key of an operation that is not in the cache. It can have arrived.
    fn missing(&self, id: &[u8]) -> Option<OperationKey> {
        // Only the root operation of an old repository has another length.
        let id = OperationKey::try_from(id).ok()?;
        let is_root = id.iter().all(|byte| *byte == 0);
        (!is_root && !self.cache.probably_contains(NAMESPACE_OPERATION, &id)).then_some(id)
    }

    fn is_complete(&self) -> bool {
        self.waiting.is_empty() && self.asked.is_empty()
    }

    /// Grows with every answer that helps.
    fn settled(&self) -> usize {
        self.operations.len() + self.absent.len()
    }

    /// Choose what the next request names, at most `count`.
    fn ask_for_some(&mut self, count: usize) {
        self.given.clear();
        self.waiting.append(&mut self.asked);
        self.asked = self.waiting.iter().copied().take(count).collect();
        self.waiting.retain(|id| !self.asked.contains(id));
    }

    fn give_up_what_was_asked(&mut self) {
        self.absent.append(&mut self.asked);
    }

    /// Keep a record if its operation is one that was asked for. An error means
    /// that no more can be kept, or that the server repeats itself.
    fn accept(&mut self, record: HistoryRecord) -> Result<()> {
        let (id, operation) = match ids::operation_with_id(&record.operation) {
            Ok(decoded) => decoded,
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "left an operation out");
                return Ok(());
            }
        };
        let id = OperationKey::try_from(id).expect("the id is a BLAKE2b-512 hash");
        ensure!(
            self.given.insert(id),
            "the server gave operation {} twice",
            to_hex(&id)
        );
        // Not asked for: a wrong operation, or one that is here already.
        if !self.asked.remove(&id) {
            return Ok(());
        }
        let mut known_view = None;
        if let Some(data) = &record.view {
            match check_view(&operation, data) {
                Ok(view) => {
                    self.store(NAMESPACE_VIEW, operation.view_id.as_bytes(), data)?;
                    known_view = Some(view);
                }
                Err(error) => {
                    tracing::warn!(error = %format!("{error:#}"), "left a view out");
                }
            }
        }
        match check_commit_keys(&operation, known_view, &record.commits) {
            Ok(()) => self.store_commits(&record.commits)?,
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "left the commits of an operation out");
            }
        }
        self.charge(&record.operation)?;
        let parents: Vec<_> = operation
            .parents
            .iter()
            .filter_map(|parent| self.missing(parent.as_bytes()))
            .collect();
        // The server goes on with the parents without being asked again.
        for parent in &parents {
            if !self.operations.contains_key(parent) && !self.absent.contains(parent) {
                self.waiting.remove(parent);
                self.asked.insert(*parent);
            }
        }
        let data = record.operation;
        self.operations.insert(id, Arrived { data, parents });
        Ok(())
    }

    /// A commit does not hash to its key. That the server put the right one
    /// there is trusted, as in a single read; TCP covers damage on the way.
    fn store_commits(&mut self, commits: &[(CommitKey, Option<Vec<u8>>)]) -> Result<()> {
        for (id, commit) in commits {
            let Some(commit) = commit else { continue };
            match verify::commit(id, commit) {
                Ok(()) => self.store(NAMESPACE_COMMIT, id, commit)?,
                Err(error) => {
                    tracing::warn!(error = %format!("{error:#}"), "left a commit out");
                }
            }
        }
        Ok(())
    }

    fn store(&mut self, namespace: &str, id: &[u8], data: &[u8]) -> Result<()> {
        self.charge(data)?;
        self.cache
            .put(namespace, id, data)
            .context("cannot store history in the cache")
    }

    /// Past half of the cache, new entries start to push out the ones that jj
    /// is about to read.
    fn charge(&mut self, data: &[u8]) -> Result<()> {
        self.stored += entry_size(data.len());
        ensure!(
            self.stored <= self.cache.max_bytes() / 2,
            "the history needs more than half of the {} byte cache",
            self.cache.max_bytes()
        );
        Ok(())
    }

    fn install(self) {
        for id in installable(&self.operations) {
            let data = &self.operations[&id].data;
            // `put` logs the reason. What follows could name this one.
            if self.cache.put(NAMESPACE_OPERATION, &id, data).is_err() {
                return;
            }
        }
    }
}

/// The operations whose missing ancestors all arrived, parents first.
fn installable(arrived: &BTreeMap<OperationKey, Arrived>) -> Vec<OperationKey> {
    let mut children: BTreeMap<OperationKey, Vec<OperationKey>> = BTreeMap::new();
    // How many parents of each still have to go first. A parent that did not
    // arrive never goes, and so holds its descendants back.
    let mut blocked_by: BTreeMap<OperationKey, usize> = BTreeMap::new();
    let mut order = Vec::new();
    for (id, operation) in arrived {
        blocked_by.insert(*id, operation.parents.len());
        for parent in &operation.parents {
            children.entry(*parent).or_default().push(*id);
        }
        if operation.parents.is_empty() {
            order.push(*id);
        }
    }
    let mut next = 0;
    while let Some(id) = order.get(next) {
        next += 1;
        for child in children.remove(id).unwrap_or_default() {
            let blocked = blocked_by.get_mut(&child).expect("a child arrived");
            *blocked -= 1;
            if *blocked == 0 {
                order.push(child);
            }
        }
    }
    order
}

fn check_view(operation: &Operation, data: &[u8]) -> Result<View> {
    let (id, view) = ids::view_with_id(data)?;
    verify::same_id("view", operation.view_id.as_bytes(), &id)?;
    Ok(view)
}

/// The record names a commit once, and only one that the operation or its view
/// names. jj reads on its own what the record should have named and does not.
fn check_commit_keys(
    operation: &Operation,
    view: Option<View>,
    commits: &[(CommitKey, Option<Vec<u8>>)],
) -> Result<()> {
    let mut given: HashSet<&[u8]> = commits.iter().map(|(id, _)| &id[..]).collect();
    ensure!(given.len() == commits.len(), "a commit is there twice");
    for (written, _) in operation.commit_predecessors.iter().flatten() {
        given.remove(written.as_bytes());
    }
    if given.is_empty() {
        return Ok(());
    }
    if let Some(view) = view {
        for named in jj_lib::view::View::new(view, false).all_referenced_commit_ids() {
            given.remove(named.as_bytes());
        }
    }
    ensure!(
        given.is_empty(),
        "neither the operation nor its view names {} of the commits",
        given.len()
    );
    Ok(())
}

#[cfg(test)]
mod tests;
