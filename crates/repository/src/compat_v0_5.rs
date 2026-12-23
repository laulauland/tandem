//! Compatibility only: the batch reads that a v0.5.0 client makes.
//!
//! `POST /api/objects:fetch` and `POST /api/trees:prefetch` answer whole, from
//! memory, in frames that nothing else uses. Current clients use
//! `object_transfer`. When v0.5.0 clients are gone, delete this file and the
//! two routes that call it.

use std::collections::HashSet;

use anyhow::{Context as _, Result};
use jj_lib::matchers::{EverythingMatcher, Matcher, PrefixMatcher};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPathBuf;
use jj_tandem_jj::protos::simple_store::{tree_value::Value, Tree};
use jj_tandem_protocol::hex::to_hex;
use jj_tandem_protocol::wire::{self, MAX_REQUEST_BODY_BYTES};
use prost::Message as _;

use crate::{NotFound, Repository};

const REQUEST_MAGIC: &[u8] = b"TBFQ";
const RESPONSE_MAGIC: &[u8] = b"TBFS";

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrefetchRequest {
    pub rev: String,
    #[serde(default)]
    pub sparse_paths: Vec<String>,
    #[serde(default)]
    pub have_ids: Vec<String>,
}

#[derive(Debug)]
pub struct PrefetchResponse {
    pub commit_id: String,
    pub tree_id: String,
    pub body: Vec<u8>,
}

/// `TBFS | count:u32 | { status:u8, kind:u16, len:u32 id, len:u32 data }*`,
/// where status 1 is a missing object without data.
#[derive(Default)]
struct Response {
    count: u32,
    records: Vec<u8>,
}

impl Response {
    /// Returns false, and adds nothing, if a v0.5.0 client would refuse the
    /// longer body.
    fn push(&mut self, kind: u16, id: &[u8], data: Option<&[u8]>) -> bool {
        let bytes = data.unwrap_or_default();
        if self.records.len() + id.len() + bytes.len() + 19 > MAX_REQUEST_BODY_BYTES {
            return false;
        }
        self.count += 1;
        self.records.push(u8::from(data.is_none()));
        self.records.extend(kind.to_le_bytes());
        for blob in [id, bytes] {
            self.records.extend((blob.len() as u32).to_le_bytes());
            self.records.extend(blob);
        }
        true
    }

    fn finish(self) -> Vec<u8> {
        [RESPONSE_MAGIC, &self.count.to_le_bytes(), &self.records].concat()
    }
}

/// `TBFQ | count:u32 | { kind:u16, len:u32 id }*`
fn decode_request(body: &[u8]) -> Option<Vec<(u16, &[u8])>> {
    let (count, mut rest) = body.strip_prefix(REQUEST_MAGIC)?.split_at_checked(4)?;
    let mut keys = Vec::new();
    while !rest.is_empty() {
        let (kind, tail) = rest.split_at_checked(2)?;
        let (len, tail) = tail.split_at_checked(4)?;
        let len = u32::from_le_bytes(len.try_into().ok()?) as usize;
        let (id, tail) = tail.split_at_checked(len)?;
        keys.push((u16::from_le_bytes(kind.try_into().ok()?), id));
        rest = tail;
    }
    (keys.len() == u32::from_le_bytes(count.try_into().ok()?) as usize).then_some(keys)
}

impl Repository {
    pub fn fetch_v0_5(&self, body: &[u8]) -> Result<Vec<u8>> {
        let keys = decode_request(body).ok_or_else(|| Self::invalid_request("bad fetch frame"))?;
        let mut response = Response::default();
        for (kind, id) in keys {
            let name = wire::kind_name(kind)
                .ok_or_else(|| Self::invalid_request(format!("unknown object kind {kind}")))?;
            let data = match self.get_object_sync(name, id) {
                Ok(data) => Some(data),
                Err(error) if error.is::<NotFound>() => None,
                Err(error) => return Err(error),
            };
            if !response.push(kind, id, data.as_deref()) {
                return Err(Self::invalid_request(
                    "the objects do not fit in one answer",
                ));
            }
        }
        Ok(response.finish())
    }

    /// The commit and the wanted part of its trees. An answer that would grow
    /// too long stops early: the client reads what it does not get one by one.
    pub fn prefetch_v0_5(&self, request: &PrefetchRequest) -> Result<PrefetchResponse> {
        let commit = self.resolve_rev_to_commit(&request.rev)?;
        let sparse = Self::parse_sparse_paths(&request.sparse_paths)?;
        let matcher: Box<dyn Matcher> = if sparse.is_empty() {
            Box::new(EverythingMatcher)
        } else {
            Box::new(PrefixMatcher::new(&sparse))
        };
        let have: HashSet<_> = request
            .have_ids
            .iter()
            .map(|id| id.trim().to_ascii_lowercase())
            .collect();

        let mut response = Response::default();
        let mut seen = HashSet::new();
        let mut wanted: Vec<_> = commit
            .tree_ids()
            .iter()
            .map(|tree| (RepoPathBuf::root(), wire::KIND_TREE, tree.to_bytes()))
            .collect();
        wanted.push((
            RepoPathBuf::root(),
            wire::KIND_COMMIT,
            commit.id().to_bytes(),
        ));
        while let Some((path, kind, id)) = wanted.pop() {
            let known = have.contains(&to_hex(&id)) || !seen.insert((kind, id.clone()));
            // A known tree still leads to objects that are not.
            if known && kind != wire::KIND_TREE {
                continue;
            }
            let name = wire::kind_name(kind).expect("a fixed kind");
            let data = self
                .get_object_sync(name, &id)
                .with_context(|| format!("read {name} {}", to_hex(&id)))?;
            if !known && !response.push(kind, &id, Some(&data)) {
                break;
            }
            if kind != wire::KIND_TREE {
                continue;
            }
            for entry in Tree::decode(&data[..])?.entries {
                let path = path.join(&jj_lib::repo_path::RepoPathComponentBuf::new(entry.name)?);
                match entry.value.and_then(|value| value.value) {
                    Some(Value::TreeId(id)) if !matcher.visit(&path).is_nothing() => {
                        wanted.push((path, wire::KIND_TREE, id));
                    }
                    Some(Value::File(file)) if matcher.matches(&path) => {
                        wanted.push((path, wire::KIND_FILE, file.id));
                    }
                    Some(Value::SymlinkId(id)) if matcher.matches(&path) => {
                        wanted.push((path, wire::KIND_SYMLINK, id));
                    }
                    _ => {}
                }
            }
        }
        Ok(PrefetchResponse {
            commit_id: commit.id().hex(),
            tree_id: Self::tree_id_hex(&commit),
            body: response.finish(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_is_never_longer_than_a_v0_5_0_client_reads() {
        const HEAD: usize = 8;
        const RECORD_HEAD: usize = 11;
        let id = [7; 20];
        let first = 5;
        let room = MAX_REQUEST_BODY_BYTES - HEAD - 2 * (RECORD_HEAD + id.len()) - first;
        let mut data = vec![0; room + 1];

        let mut response = Response::default();
        assert!(response.push(2, &id, Some(&data[..first])));
        assert!(!response.push(2, &id, Some(&data)));
        data.pop();
        assert!(response.push(2, &id, Some(&data)));
        let body = response.finish();
        assert_eq!(body[4..8], 2u32.to_le_bytes());
        assert_eq!(body.len(), MAX_REQUEST_BODY_BYTES);
    }
}
