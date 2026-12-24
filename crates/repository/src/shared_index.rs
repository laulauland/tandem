//! One jj commit index for all operations of a checkpoint.
//!
//! jj builds the index of an operation from the index of one operation below it,
//! and reads all other commits again. Below a checkpoint that would be the full
//! history, and an old release may have lost a commit that only an operation
//! names: then the index is all that is left of it. So a checkpoint has an index
//! with all its commits, and each of its operations gets a link to that one when
//! somebody first needs it.
//!
//! jj's index is a chain of immutable files, each named by its content. The
//! manifest names those of the chain, so a compaction writes only new ones.

use anyhow::{bail, ensure, Context as _, Result};
use async_trait::async_trait;
use jj_lib::default_index::DefaultIndexStore;
use jj_lib::index::{MutableIndex, ReadonlyIndex};
use jj_lib::index_store::{IndexStore, IndexStoreError, IndexStoreResult};
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::OperationId;
use jj_lib::operation::Operation;
use jj_lib::store::Store;
use jj_tandem_jj::ids::is_root_operation_hex;
use jj_tandem_storage::segments::blake2b_256_hex;
use prost::Message as _;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use super::checkpoint::Checkpoint;
use super::index_store::{CacheIndexStore, Link};
use super::storage_v2::{write_bytes_overwrite, CheckpointPayload, SegmentCatalog, KIND_OPERATION};
use super::{from_hex, to_hex, write_bytes_if_missing, Directory, Repository};

/// Where jj says which index files an operation has.
const LINKS: &str = "op_links";
/// Where jj keeps the files of its commit index.
const COMMITS: &str = "segments";
/// Where jj keeps the files of its index of changed paths.
const CHANGED_PATHS: &str = "changed_paths";

/// The shared index of a checkpoint in the bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexFiles {
    /// The link that jj writes for an operation, in hex.
    pub link: String,
    pub files: Vec<IndexFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexFile {
    /// The path below jj's index directory.
    pub name: String,
    /// Where the bucket has it. The last part is the hash of the content.
    pub key: String,
}

/// The shared index of a checkpoint on this disk.
#[derive(Debug, Clone)]
pub(super) struct SharedIndex {
    link: Vec<u8>,
    /// jj drops all index files when it cannot read one of them.
    newest_file: PathBuf,
}

fn commit_file_name(id: &str) -> String {
    format!("{COMMITS}/{id}")
}

/// The files that `link` needs, below `index_dir`.
fn files_of(link: &[u8], index_dir: &Path) -> Result<Vec<String>> {
    let link = Link::decode(link).context("decode an index link")?;
    let mut files = Vec::new();
    let mut next = Some(to_hex(&link.segment));
    while let Some(id) = next {
        let name = commit_file_name(&id);
        next = parent_of(&index_dir.join(&name)).with_context(|| format!("read index {name}"))?;
        files.push(name);
    }
    let changed_paths = link.changed_paths.iter();
    files.extend(changed_paths.map(|id| format!("{CHANGED_PATHS}/{}", to_hex(id))));
    Ok(files)
}

/// The id of the file below a file of the commit index. A file starts with the
/// version of its format and the length of this id.
fn parent_of(path: &Path) -> Result<Option<String>> {
    let mut file = fs::File::open(path)?;
    let mut header = [0; 8];
    file.read_exact(&mut header)?;
    let len = u32::from_le_bytes(header[4..].try_into().expect("four bytes"));
    if len == 0 {
        return Ok(None);
    }
    let mut id = String::new();
    file.take(len.into()).read_to_string(&mut id)?;
    let id_is_whole = id.len() == len as usize && from_hex(&id).is_ok();
    ensure!(id_is_whole, "the index has a format that is not known");
    Ok(Some(id))
}

impl SharedIndex {
    fn new(link: Vec<u8>, index_dir: &Path) -> Result<Self> {
        let decoded = Link::decode(&link[..]).context("decode an index link")?;
        let newest = commit_file_name(&to_hex(&decoded.segment));
        Ok(Self {
            link,
            newest_file: index_dir.join(newest),
        })
    }
}

/// The index store of a directory, where the operations of the checkpoint have the shared
/// index.
#[derive(Debug)]
pub(super) struct CheckpointIndexStore {
    pub(super) inner: Box<dyn IndexStore>,
    links: PathBuf,
    catalog: Arc<SegmentCatalog>,
}

impl CheckpointIndexStore {
    pub(super) fn load(
        store_path: &Path,
        catalog: Arc<SegmentCatalog>,
        directory: Directory,
    ) -> Self {
        Self {
            inner: match directory {
                Directory::Cache => Box::new(CacheIndexStore::load(store_path)),
                Directory::Workspace => Box::new(DefaultIndexStore::load(store_path)),
            },
            links: store_path.join(LINKS),
            catalog,
        }
    }

    /// Link the first operations of the checkpoint that jj would come to on its
    /// way down from `operation`.
    async fn link_below(&self, operation: &Operation) -> Result<()> {
        let checkpoint = self.catalog.checkpoint();
        let Some(shared) = &checkpoint.shared_index else {
            return Ok(());
        };
        let mut seen = HashSet::new();
        let mut pending = vec![operation.clone()];
        while let Some(operation) = pending.pop() {
            let id = operation.id();
            let link = self.links.join(id.hex());
            if !seen.insert(id.clone()) || link.is_file() {
                continue;
            }
            if checkpoint.find(KIND_OPERATION, id.as_bytes()).is_none() {
                pending.extend(operation.parents().await?);
            } else if shared.newest_file.is_file() {
                write_bytes_overwrite(&link, &shared.link)?;
            }
        }
        Ok(())
    }
}

#[async_trait(?Send)]
impl IndexStore for CheckpointIndexStore {
    fn name(&self) -> &str {
        self.inner.name()
    }

    async fn get_index_at_op(
        &self,
        operation: &Operation,
        store: &Arc<Store>,
    ) -> IndexStoreResult<Box<dyn ReadonlyIndex>> {
        self.link_below(operation)
            .await
            .map_err(|error| IndexStoreError::Read(error.into()))?;
        self.inner.get_index_at_op(operation, store).await
    }

    fn write_index(
        &self,
        index: Box<dyn MutableIndex>,
        operation: &Operation,
    ) -> IndexStoreResult<Box<dyn ReadonlyIndex>> {
        self.inner.write_index(index, operation)
    }
}

impl Repository {
    fn index_dir(&self) -> PathBuf {
        self.repo_dir.join("index")
    }

    fn link_path(&self, operation: &str) -> PathBuf {
        self.index_dir().join(LINKS).join(operation)
    }

    fn load_index(&self, head: &str) -> Result<(Operation, Box<dyn ReadonlyIndex>)> {
        let id = OperationId::new(from_hex(head)?);
        let operation = pollster::block_on(self.repo_loader.load_operation(&id))
            .with_context(|| format!("read checkpoint operation {head}"))?;
        let (index_store, store) = (self.repo_loader.index_store(), self.repo_loader.store());
        let index = pollster::block_on(index_store.get_index_at_op(&operation, store))
            .with_context(|| format!("read the index of checkpoint operation {head}"))?;
        Ok((operation, index))
    }

    /// One index with the commits of the indexes of all `heads`.
    fn merge_indexes<'a>(
        &self,
        heads: impl IntoIterator<Item = &'a String>,
    ) -> Result<Option<SharedIndex>> {
        let mut merged: Option<(Operation, Box<dyn MutableIndex>)> = None;
        for head in heads {
            let (operation, index) = self.load_index(head)?;
            match &mut merged {
                None => merged = Some((operation, index.start_modification())),
                Some((_, merged)) => merged.merge_in(&*index)?,
            }
        }
        let Some((operation, index)) = merged else {
            return Ok(None);
        };
        // The store of the cache would write only what this operation names.
        DefaultIndexStore::load(&self.index_dir()).write_index(index, &operation)?;
        let link = fs::read(self.link_path(&operation.id().hex()))?;
        SharedIndex::new(link, &self.index_dir()).map(Some)
    }

    /// The index of all commits at and below `heads` and in the checkpoint `base`.
    pub(super) fn build_shared_index(
        &self,
        heads: &[String],
        base: &Checkpoint,
    ) -> Result<Option<SharedIndex>> {
        let of_base = base.manifest().filter(|_| base.shared_index.is_some());
        let of_base = of_base.and_then(|manifest| manifest.op_heads.first());
        let heads = heads.iter().chain(of_base);
        self.merge_indexes(heads.filter(|head| !is_root_operation_hex(head)))
    }

    /// Put the files of `index` that the bucket does not have below `prefix`.
    pub(super) fn store_shared_index(
        &self,
        index: &SharedIndex,
        in_bucket: Option<&IndexFiles>,
        prefix: &str,
    ) -> Result<IndexFiles> {
        let in_bucket: HashMap<&str, &IndexFile> = in_bucket
            .iter()
            .flat_map(|index| &index.files)
            .map(|file| (&file.name[..], file))
            .collect();
        let index_dir = self.index_dir();
        let mut files = Vec::new();
        for name in files_of(&index.link, &index_dir)? {
            if let Some(&file) = in_bucket.get(&name[..]) {
                files.push(file.clone());
                continue;
            }
            let bytes = fs::read(index_dir.join(&name))
                .with_context(|| format!("read index file {name}"))?;
            let key = format!("{prefix}/{}", blake2b_256_hex(&bytes));
            self.bucket
                .put_immutable(&key, &bytes)
                .with_context(|| format!("write index file {key}"))?;
            files.push(IndexFile { name, key });
        }
        Ok(IndexFiles {
            link: to_hex(&index.link),
            files,
        })
    }

    /// Bring the files of a checkpoint's index to this disk and give them to its
    /// operation `head`. `None` if jj cannot use them: it then makes its own from
    /// the history.
    pub(super) fn fetch_shared_index(
        &self,
        index: &IndexFiles,
        head: &str,
    ) -> Result<Option<SharedIndex>> {
        for file in &index.files {
            let path = self.index_path(&file.name)?;
            if path.is_file() {
                continue;
            }
            let bytes = self
                .bucket
                .get(&file.key)
                .with_context(|| format!("read index file {}", file.key))?
                .with_context(|| format!("index file {} is missing", file.key))?;
            let hash = file.key.rsplit('/').next();
            ensure!(
                hash == Some(&blake2b_256_hex(&bytes)[..]),
                "index file content does not match {}",
                file.key
            );
            write_bytes_if_missing(&path, &bytes)?;
        }
        let link = from_hex(&index.link).context("decode an index link")?;
        write_bytes_overwrite(&self.link_path(head), &link)?;
        self.use_shared_index(link, head)
    }

    fn use_shared_index(&self, link: Vec<u8>, head: &str) -> Result<Option<SharedIndex>> {
        // Of files that it cannot read, jj leaves nothing. Another version of jj
        // may have written them.
        let loaded = self.load_index(head);
        if loaded.is_ok() && fs::read(self.link_path(head)).is_ok_and(|now| now == link) {
            return SharedIndex::new(link, &self.index_dir()).map(Some);
        }
        tracing::warn!(
            head,
            error = loaded.err().map(|error| format!("{error:#}")),
            "jj cannot read the index of the checkpoint and builds a new one"
        );
        Ok(None)
    }

    /// A path in jj's index directory, from a name in the bucket.
    pub(super) fn index_path(&self, name: &str) -> Result<PathBuf> {
        let path = Path::new(name);
        let is_below = |part| matches!(part, Component::Normal(_));
        if name.is_empty() || !path.components().all(is_below) {
            bail!("invalid checkpoint index path: {name}");
        }
        Ok(self.index_dir().join(path))
    }

    /// Write the index files of a checkpoint of an old release. It has an index
    /// for each head.
    pub(super) fn unpack_legacy_index(
        &self,
        payload: &CheckpointPayload,
    ) -> Result<Option<SharedIndex>> {
        let mut linked = Vec::new();
        for (name, bytes) in &payload.jj_index_files {
            let path = self.index_path(name)?;
            if let Some(operation) = name.strip_prefix(LINKS) {
                let operation = operation.trim_start_matches('/');
                let Some(head) = payload.op_heads.iter().find(|head| *head == operation) else {
                    continue;
                };
                linked.push(head);
            }
            write_bytes_overwrite(&path, bytes)?;
        }
        self.merge_indexes(linked).or_else(|error| {
            tracing::warn!(
                error = format!("{error:#}"),
                "jj cannot read the index of an old checkpoint and builds a new one"
            );
            Ok(None)
        })
    }
}
