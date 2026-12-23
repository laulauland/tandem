//! Fetching many missing objects in few round trips.
//!
//! `object_walk` decides what to ask for. This module asks, checks each object
//! against its id as it comes off the stream, and hands it on before it reads
//! the next, so that one object is in memory at a time and an interrupted
//! transfer keeps everything it received.

use std::io::BufReader;

use anyhow::{bail, ensure, Context as _, Result};
use jj_lib::backend::TreeId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPathBuf;
use jj_tandem_jj::protos::simple_store;
use jj_tandem_protocol::hex::to_hex;
use jj_tandem_protocol::object_stream::{
    Answer, AnswerReader, ObjectKey, ObjectKind, MAX_REQUEST_OBJECTS,
};
use jj_tandem_protocol::wire::RepoCapability;
use prost::Message as _;

use crate::cache::entry_size;
use crate::object_walk::{Scope, Step, Walk};
use crate::retry::{Failure, Retry};
use crate::{verify, TandemClient};

const READ_BUFFER_BYTES: usize = 128 * 1024;

/// What a fetch did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FetchSummary {
    pub requests: usize,
    /// Objects received and verified.
    pub objects: usize,
    pub bytes: u64,
    /// Objects the server did not give, or gave with the wrong content.
    pub refused: usize,
}

/// What this machine has under a key.
enum Held {
    Nothing,
    Leaf,
    Tree(simple_store::Tree),
}

impl TandemClient {
    /// Bring everything that a checkout of `roots` needs into the cache.
    ///
    /// `sparse` has jj's meaning: the root path selects all, an empty list
    /// nothing. Without a cache there is no place to put objects ahead of
    /// time, so this does nothing.
    pub fn prefetch_trees(&self, roots: &[TreeId], sparse: &[RepoPathBuf]) -> Result<FetchSummary> {
        let Some(cache) = self.cache() else {
            tracing::debug!("no cache, so no objects are fetched ahead of time");
            return Ok(FetchSummary::default());
        };
        let scope = Scope::paths(sparse.iter().map(|path| {
            path.components()
                .map(|name| name.as_internal_str().to_string())
                .collect()
        }));
        let mut walk = Walk::default();
        for root in roots {
            if root.as_bytes() == self.repo_info().empty_tree_id {
                continue;
            }
            let id = root
                .as_bytes()
                .try_into()
                .with_context(|| format!("tree id {root} is not a SHA-1 id"))?;
            walk.want_tree(id, scope.clone());
        }

        let look = |key: &ObjectKey| match key.kind {
            ObjectKind::Tree => cache
                .get(key.kind.name(), &key.id)
                .and_then(|data| simple_store::Tree::decode(data.as_slice()).ok())
                .map_or(Held::Nothing, Held::Tree),
            _ if cache.probably_contains(key.kind.name(), &key.id) => Held::Leaf,
            _ => Held::Nothing,
        };
        // Past half of the cache, new objects start to push out the ones this
        // same checkout is about to read.
        let limit = cache.max_bytes() / 2;
        let mut stored = 0;
        self.run(&mut walk, look, |key, data| {
            stored += entry_size(data.len());
            ensure!(
                stored <= limit,
                "the checkout needs more than half of the {} byte cache",
                cache.max_bytes()
            );
            cache
                .put(key.kind.name(), &key.id, &data)
                .context("cannot store an object in the cache")
        })
    }

    /// Fetch files and symlinks, and pass each to `receive` as it arrives.
    /// Objects that the server refuses are left out.
    pub fn fetch_leaves(
        &self,
        keys: impl IntoIterator<Item = ObjectKey>,
        mut receive: impl FnMut(ObjectKey, Vec<u8>) -> Result<()>,
    ) -> Result<FetchSummary> {
        let mut walk = Walk::default();
        for key in keys {
            walk.want_leaf(key);
        }
        self.run(
            &mut walk,
            |_| Held::Nothing,
            |key, data| {
                self.store_in_cache(key.kind.name(), &key.id, &data);
                receive(key, data)
            },
        )
    }

    fn run(
        &self,
        walk: &mut Walk,
        mut look: impl FnMut(&ObjectKey) -> Held,
        mut receive: impl FnMut(ObjectKey, Vec<u8>) -> Result<()>,
    ) -> Result<FetchSummary> {
        let mut summary = FetchSummary::default();
        let mut retry = Retry::new(self.first_wait);
        loop {
            let batch = match walk.next(MAX_REQUEST_OBJECTS) {
                Step::Done => return Ok(summary),
                Step::Look(key) => {
                    match look(&key) {
                        Held::Nothing => walk.absent(key),
                        Held::Leaf => walk.leaf_arrived(key),
                        Held::Tree(tree) => walk.tree_arrived(key.id, &tree),
                    }
                    continue;
                }
                Step::Fetch(batch) => batch,
            };
            ensure!(
                self.supports_capability(RepoCapability::ObjectStream),
                "the server cannot stream objects"
            );
            let before = (summary.objects, summary.refused);
            let result = self.fetch_batch(&batch, walk, &mut receive, &mut summary);
            if (summary.objects, summary.refused) != before {
                retry = Retry::new(self.first_wait);
            }
            if let Err(failure) = result {
                retry.wait(failure)?;
            }
        }
    }

    fn fetch_batch(
        &self,
        batch: &[ObjectKey],
        walk: &mut Walk,
        receive: &mut impl FnMut(ObjectKey, Vec<u8>) -> Result<()>,
        summary: &mut FetchSummary,
    ) -> Result<(), Failure> {
        let broken = |error: jj_tandem_protocol::wire::WireError| Failure::Broken(error.into());
        summary.requests += 1;
        let response = self.request_objects(batch).map_err(Failure::of_transport)?;
        let response = Failure::check(response, "fetch objects")?;
        let input = BufReader::with_capacity(READ_BUFFER_BYTES, response);
        let mut answers = AnswerReader::new(input, batch.len()).map_err(broken)?;
        let mut keys = batch.iter();
        while let Some(answer) = answers.next_answer().map_err(broken)? {
            let key = *keys
                .next()
                .expect("the reader stops at the requested count");
            match accept(&key, answer) {
                Ok((data, tree)) => {
                    summary.objects += 1;
                    summary.bytes += data.len() as u64;
                    receive(key, data).map_err(Failure::Final)?;
                    match tree {
                        Some(tree) => walk.tree_arrived(key.id, &tree),
                        None => walk.leaf_arrived(key),
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        kind = key.kind.name(),
                        id = %to_hex(&key.id),
                        error = %format!("{error:#}"),
                        "left an object out of a transfer"
                    );
                    summary.refused += 1;
                    walk.give_up(key);
                }
            }
        }
        if keys.len() == batch.len() {
            return Err(Failure::Broken(anyhow::anyhow!(
                "the server answered none of {} ids",
                batch.len()
            )));
        }
        Ok(())
    }
}

/// The object in an answer, once its content is known to match its id.
fn accept(key: &ObjectKey, answer: Answer) -> Result<(Vec<u8>, Option<simple_store::Tree>)> {
    let (data, tree_id) = match answer {
        Answer::Found(data) => (data, verify::TreeId::Exact),
        Answer::NormalizedTree(data) => (data, verify::TreeId::Normalized),
        Answer::Missing => bail!("the server does not have it"),
        Answer::Unavailable => bail!("the server cannot stream it"),
    };
    let tree = verify::object(key, &data, tree_id)?;
    Ok((data, tree))
}

#[cfg(test)]
mod tests;
