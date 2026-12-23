//! Native Storage v2: zstd CAS segments, bounded NVMe cache, and checkpoints.
//!
//! The bucket keeps a manifest naming one compressed checkpoint plus the live
//! immutable segments. A cold boot installs the checkpoint's object index and
//! faults individual objects from segments on demand, so it never replays the
//! full operation history or unpacks every historical object.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use futures::io::Cursor;
use futures::stream::BoxStream;
use futures::AsyncRead;
use jj_lib::backend::{
    Backend, BackendError, BackendResult, ChangeId, Commit, CommitId, CopyHistory, CopyId, FileId,
    RelatedCopy, SigningFn, SymlinkId, Tree, TreeId,
};
use jj_lib::content_hash::blake2b_hash;
use jj_lib::default_index::DefaultIndexStore;
use jj_lib::index::MutableIndex;
use jj_lib::index_store::IndexStore as _;
use jj_lib::object_id::{HexPrefix, ObjectId as _, PrefixResolution};
use jj_lib::op_store::{
    OpStore, OpStoreError, OpStoreResult, Operation, OperationId, RootOperationData, View, ViewId,
};
use jj_lib::repo_path::RepoPath;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::signing::SignError;
use jj_tandem_jj::git_object::{self, Kind};
use jj_tandem_jj::ids::is_root_operation_hex;
use jj_tandem_jj::{proto_convert, protos};
use jj_tandem_protocol::forge::{CompactResponse, StorageStatsResponse};
use jj_tandem_storage::nvme_cache::NvmeCache;
use jj_tandem_storage::segments::{segment_key, SegmentBuilder, SegmentReader};
use jj_tandem_storage::{CasError, ObjectStore};
use jj_tandem_wal as wal;
use prost::Message as _;
use serde::{Deserialize, Serialize};

use super::closure::{ObjectKey, Walk};
use super::commit_metadata::CommitMetadata;
use super::index_store::CacheIndexStore;
use super::record::{is_loss, missing};
use super::{from_hex, to_hex, write_bytes_if_missing, Directory, HeadsMetadata, Repository};

// ─── Record kinds (match wal::RecordKind) ─────────────────────────────────────

pub const KIND_OPERATION: u8 = 1;
pub const KIND_VIEW: u8 = 2;
pub const KIND_FILE: u8 = 3;
pub const KIND_TREE: u8 = 4;
pub const KIND_COMMIT: u8 = 5;
pub const KIND_SYMLINK: u8 = 6;

pub const MANIFEST_KEY: &str = "manifest/v2.json";

pub fn checkpoint_key(id: &str) -> String {
    format!("checkpoints/{id}.chk")
}

// ─── Manifest and checkpoint payloads ─────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageManifest {
    pub version: u64,
    pub checkpoint_id: String,
    #[serde(default)]
    pub checkpoint_op_heads: Vec<String>,
    #[serde(default)]
    pub live_segments: Vec<String>,
    #[serde(default)]
    pub updated_at: u64,
}

impl StorageManifest {
    pub fn encode(&self) -> Result<Vec<u8>> {
        serde_json::to_vec_pretty(self).context("encode storage manifest")
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        serde_json::from_slice(bytes).context("decode storage manifest")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectSegmentRef {
    pub kind: u8,
    pub id_hex: String,
    pub segment_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointPayload {
    pub version: u64,
    #[serde(default)]
    pub op_heads: Vec<String>,
    #[serde(default)]
    pub workspace_heads: BTreeMap<String, String>,
    #[serde(default)]
    pub segments: Vec<String>,
    #[serde(default)]
    pub object_index: Vec<ObjectSegmentRef>,
    /// Commits and trees in the segments that may name an object which the
    /// bucket does not have. `None` in old checkpoints: not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incomplete: Option<Vec<(u8, String)>>,
    /// Commits and trees whose packed record gives another id: jj can read it,
    /// but nobody can write the object from it. `None` in old checkpoints: not
    /// known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lossy: Option<Vec<(u8, String)>>,
    #[serde(default)]
    pub jj_index_files: Vec<(String, Vec<u8>)>,
    #[serde(default)]
    pub head_ops_and_views: Vec<(u8, String, Vec<u8>)>,
}

pub(super) struct RawHashBytes<'a>(pub(super) &'a [u8]);

impl jj_lib::content_hash::ContentHash for RawHashBytes<'_> {
    fn hash(&self, state: &mut impl jj_lib::content_hash::DigestUpdate) {
        state.update(self.0);
    }
}

pub(super) fn blake2b_256_hex(data: &[u8]) -> String {
    use std::fmt::Write as _;
    let digest = blake2b_hash(&RawHashBytes(data));
    let mut out = String::with_capacity(64);
    for byte in &digest[..32] {
        write!(&mut out, "{byte:02x}").expect("writing to a String cannot fail");
    }
    out
}

pub(super) fn catalog_kind(kind: wal::RecordKind) -> u8 {
    match kind {
        wal::RecordKind::File => KIND_FILE,
        wal::RecordKind::Symlink => KIND_SYMLINK,
        wal::RecordKind::Tree => KIND_TREE,
        wal::RecordKind::Commit => KIND_COMMIT,
        wal::RecordKind::View => KIND_VIEW,
        wal::RecordKind::Operation => KIND_OPERATION,
    }
}

/// Where jj says which index segment an operation has.
const OP_LINKS: &str = "op_links/";

fn decode_keys(keys: &[(u8, String)]) -> Result<HashSet<ObjectKey>> {
    let key = |(kind, id): &(u8, String)| {
        let kind = match *kind {
            KIND_TREE => wal::RecordKind::Tree,
            KIND_COMMIT => wal::RecordKind::Commit,
            other => bail!("a checkpoint cannot list an object of kind {other}"),
        };
        Ok((kind, from_hex(id)?))
    };
    keys.iter().map(key).collect()
}

// ─── Segment catalog ──────────────────────────────────────────────────────────

pub struct SegmentCatalog {
    bucket: Arc<dyn ObjectStore>,
    nvme: Arc<NvmeCache>,
    index: RwLock<HashMap<(u8, Vec<u8>), String>>,
    live_segments: RwLock<Vec<String>>,
    checkpoint_id: Mutex<Option<String>>,
    /// The operation heads that the checkpoint restores.
    op_heads: Mutex<Vec<String>>,
    /// See [`CheckpointPayload::incomplete`].
    incomplete: RwLock<Option<HashSet<ObjectKey>>>,
    /// See [`CheckpointPayload::lossy`].
    lossy: Mutex<Option<Arc<HashSet<ObjectKey>>>>,
}

impl fmt::Debug for SegmentCatalog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SegmentCatalog")
            .field("segments", &self.segment_count())
            .field("objects", &self.indexed_objects())
            .finish_non_exhaustive()
    }
}

impl SegmentCatalog {
    pub fn new(bucket: Arc<dyn ObjectStore>, nvme: Arc<NvmeCache>) -> Self {
        Self {
            bucket,
            nvme,
            index: RwLock::new(HashMap::new()),
            live_segments: RwLock::new(Vec::new()),
            checkpoint_id: Mutex::new(None),
            op_heads: Mutex::default(),
            incomplete: RwLock::default(),
            lossy: Mutex::new(Some(Arc::default())),
        }
    }

    pub fn install_from_checkpoint(
        &self,
        checkpoint_id: String,
        segments: Vec<String>,
        payload: &CheckpointPayload,
    ) -> Result<()> {
        let decode = |keys: &Option<Vec<_>>| keys.as_deref().map(decode_keys).transpose();
        let incomplete =
            decode(&payload.incomplete).context("decode the incomplete objects of a checkpoint")?;
        let lossy = decode(&payload.lossy).context("decode the lossy objects of a checkpoint")?;
        let mut index = HashMap::with_capacity(payload.object_index.len());
        for entry in &payload.object_index {
            let id = from_hex(&entry.id_hex)
                .with_context(|| format!("decode checkpoint object id {}", entry.id_hex))?;
            index.insert((entry.kind, id), entry.segment_id.clone());
        }
        *self
            .index
            .write()
            .map_err(|e| anyhow!("segment index lock: {e}"))? = index;
        *self
            .live_segments
            .write()
            .map_err(|e| anyhow!("live segments lock: {e}"))? = segments;
        *self
            .op_heads
            .lock()
            .map_err(|e| anyhow!("checkpoint heads lock: {e}"))? = payload.op_heads.clone();
        *self
            .incomplete
            .write()
            .map_err(|e| anyhow!("incomplete objects lock: {e}"))? = incomplete;
        *self
            .lossy
            .lock()
            .map_err(|e| anyhow!("lossy objects lock: {e}"))? = lossy.map(Arc::new);
        *self
            .checkpoint_id
            .lock()
            .map_err(|e| anyhow!("checkpoint id lock: {e}"))? = Some(checkpoint_id);
        Ok(())
    }

    pub fn contains(&self, kind: u8, id: &[u8]) -> bool {
        self.index
            .read()
            .map(|index| index.contains_key(&(kind, id.to_vec())))
            .unwrap_or(false)
    }

    /// Whether the segments hold this object with all that it names.
    pub(super) fn is_complete(&self, key: &ObjectKey) -> bool {
        self.contains(catalog_kind(key.0), &key.1)
            && (matches!(key.0, wal::RecordKind::File | wal::RecordKind::Symlink)
                || self.incomplete.read().is_ok_and(|incomplete| {
                    incomplete.as_ref().is_some_and(|ids| !ids.contains(key))
                }))
    }

    /// The objects with a lossy record, or the result of `find` if the
    /// checkpoint does not list them. `find` runs once for each checkpoint.
    pub(super) fn lossy_or_find(
        &self,
        find: impl FnOnce() -> Result<HashSet<ObjectKey>>,
    ) -> Result<Arc<HashSet<ObjectKey>>> {
        let mut slot = self
            .lossy
            .lock()
            .map_err(|e| anyhow!("lossy objects lock: {e}"))?;
        if let Some(lossy) = &*slot {
            return Ok(lossy.clone());
        }
        let lossy = Arc::new(find()?);
        *slot = Some(lossy.clone());
        Ok(lossy)
    }

    /// Give `visit` each packed tree and commit, and read each segment once.
    pub(super) fn visit_trees_and_commits(
        &self,
        mut visit: impl FnMut(wal::WalRecord) -> Result<()>,
    ) -> Result<()> {
        let mut by_segment: BTreeMap<String, Vec<(wal::RecordKind, u8, Vec<u8>)>> = BTreeMap::new();
        {
            let index = self
                .index
                .read()
                .map_err(|e| anyhow!("segment index lock: {e}"))?;
            for ((kind, id), segment) in index.iter() {
                let record_kind = match *kind {
                    KIND_TREE => wal::RecordKind::Tree,
                    KIND_COMMIT => wal::RecordKind::Commit,
                    _ => continue,
                };
                let objects = by_segment.entry(segment.clone()).or_default();
                objects.push((record_kind, *kind, id.clone()));
            }
        }
        for (segment, objects) in by_segment {
            let reader = self.read_segment(&segment)?;
            for (record_kind, kind, id) in objects {
                let data = reader.get(kind, &id)?.with_context(|| {
                    format!("segment {segment} does not hold object {}", to_hex(&id))
                })?;
                visit(wal::WalRecord {
                    kind: record_kind,
                    id,
                    data,
                })?;
            }
        }
        Ok(())
    }

    /// Whether the checkpoint says which of its objects are complete.
    pub fn knows_completeness(&self) -> bool {
        self.incomplete
            .read()
            .is_ok_and(|incomplete| incomplete.is_some())
    }

    pub fn segment_count(&self) -> usize {
        self.live_segments
            .read()
            .map(|segments| segments.len())
            .unwrap_or(0)
    }

    pub fn indexed_objects(&self) -> usize {
        self.index.read().map(|index| index.len()).unwrap_or(0)
    }

    pub fn checkpoint_id(&self) -> Option<String> {
        self.checkpoint_id.lock().ok().and_then(|slot| slot.clone())
    }

    /// The operation heads that the checkpoint restores.
    pub fn op_heads(&self) -> Vec<String> {
        self.op_heads
            .lock()
            .map(|heads| heads.clone())
            .unwrap_or_default()
    }

    pub fn live_segments(&self) -> Vec<String> {
        self.live_segments
            .read()
            .map(|segments| segments.clone())
            .unwrap_or_default()
    }

    pub fn fetch(&self, kind: u8, id: &[u8]) -> Result<Option<Vec<u8>>> {
        match self.nvme.get(kind, id) {
            Some(bytes) => Ok(Some(bytes)),
            None => self.fetch_from_segment(kind, id),
        }
    }

    fn fetch_from_segment(&self, kind: u8, id: &[u8]) -> Result<Option<Vec<u8>>> {
        let segment_id = {
            let index = self
                .index
                .read()
                .map_err(|e| anyhow!("segment index lock: {e}"))?;
            index.get(&(kind, id.to_vec())).cloned()
        };
        let Some(segment_id) = segment_id else {
            return Ok(None);
        };
        let reader = self.read_segment(&segment_id)?;
        let data = reader
            .get(kind, id)
            .with_context(|| format!("read object kind={kind} from segment {segment_id}"))?;
        if let Some(bytes) = data {
            self.nvme.put(kind, id, &bytes);
            Ok(Some(bytes))
        } else {
            Ok(None)
        }
    }

    fn read_segment(&self, id: &str) -> Result<SegmentReader> {
        let key = segment_key(id);
        let bytes = self
            .bucket
            .get(&key)
            .with_context(|| format!("read segment {key}"))?
            .ok_or_else(|| anyhow!("segment {key} is missing from the bucket"))?;
        let reader = SegmentReader::open(bytes).with_context(|| format!("open segment {key}"))?;
        anyhow::ensure!(
            reader.segment_id() == id,
            "segment content does not match {key}"
        );
        Ok(reader)
    }

    pub fn resolve_operation_prefix(&self, prefix: &HexPrefix) -> PrefixResolution<OperationId> {
        let hex_prefix = prefix.hex();
        let Ok(index) = self.index.read() else {
            return PrefixResolution::NoMatch;
        };
        let mut matched: Option<OperationId> = None;
        for (kind, id) in index.keys() {
            if *kind != KIND_OPERATION {
                continue;
            }
            if !id_hex_starts_with(id, &hex_prefix) {
                continue;
            }
            let candidate = OperationId::new(id.clone());
            match &matched {
                None => matched = Some(candidate),
                Some(existing) if existing == &candidate => {}
                Some(_) => return PrefixResolution::AmbiguousMatch,
            }
        }
        match matched {
            Some(id) => PrefixResolution::SingleMatch(id),
            None => PrefixResolution::NoMatch,
        }
    }

    pub fn operation_ids_with_prefix(&self, hex_prefix: &str) -> Vec<String> {
        let Ok(index) = self.index.read() else {
            return Vec::new();
        };
        let prefix = hex_prefix.to_ascii_lowercase();
        index
            .keys()
            .filter(|(kind, id)| *kind == KIND_OPERATION && id_hex_starts_with(id, &prefix))
            .map(|(_, id)| to_hex(id))
            .collect()
    }
}

fn id_hex_starts_with(id: &[u8], hex_prefix: &str) -> bool {
    let full = to_hex(id);
    full.starts_with(hex_prefix)
}

// ─── Demand-paged jj backend ──────────────────────────────────────────────────

pub struct DemandPagedBackend {
    inner: jj_lib::git_backend::GitBackend,
    /// How to write a commit without a sync, if that is permitted.
    metadata: Option<CommitMetadata>,
    catalog: Arc<SegmentCatalog>,
}

impl fmt::Debug for DemandPagedBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DemandPagedBackend")
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

impl DemandPagedBackend {
    fn load(
        settings: &jj_lib::settings::UserSettings,
        store_path: &Path,
        catalog: Arc<SegmentCatalog>,
        directory: Directory,
    ) -> Result<Self, jj_lib::backend::BackendLoadError> {
        let settings = jj_lib::default_backend_factories::git_backend_settings(settings)
            .map_err(jj_lib::backend::BackendLoadError::new)?;
        Ok(Self {
            inner: jj_lib::git_backend::GitBackend::load(&settings, store_path)?,
            metadata: (directory == Directory::Cache).then(|| CommitMetadata::load(store_path)),
            catalog,
        })
    }

    pub(crate) fn git_backend(&self) -> &jj_lib::git_backend::GitBackend {
        &self.inner
    }

    fn read_error(object_type: &'static str, hash: String, err: anyhow::Error) -> BackendError {
        BackendError::ReadObject {
            object_type: object_type.to_string(),
            hash,
            source: err.into(),
        }
    }

    /// A raw tree goes to the local Git repository, where jj reads it.
    async fn decode_tree_payload(&self, id: &TreeId, bytes: &[u8]) -> BackendResult<Tree> {
        let read_error = |err| Self::read_error("tree", id.hex(), err);
        let Some(raw) = git_object::raw_contents(Kind::Tree, bytes) else {
            let proto = protos::simple_store::Tree::decode(bytes)
                .with_context(|| format!("decode tree proto {}", id.hex()))
                .map_err(read_error)?;
            return Ok(proto_convert::tree_from_proto(proto));
        };
        match self.inner.read_tree(RepoPath::root(), id).await {
            Err(BackendError::ObjectNotFound { .. }) => {
                self.write_raw(Kind::Tree, id.as_bytes(), raw)
                    .map_err(read_error)?;
                self.inner.read_tree(RepoPath::root(), id).await
            }
            result => result,
        }
    }

    /// Put an object from the bucket into the local Git repository.
    fn write_raw(&self, kind: Kind, id: &[u8], raw: &[u8]) -> Result<()> {
        let written = git_object::write_raw(&self.inner.git_repo(), kind, raw)?;
        anyhow::ensure!(
            written.as_bytes() == id,
            "raw Git {kind} replayed as {written}"
        );
        Ok(())
    }

    fn commit_error(id: &CommitId, err: anyhow::Error) -> BackendError {
        Self::read_error("commit", id.hex(), err)
    }

    fn decode_commit_proto(id: &CommitId, bytes: &[u8]) -> BackendResult<Commit> {
        let proto = protos::simple_store::Commit::decode(bytes)
            .with_context(|| format!("decode commit proto {}", id.hex()))
            .map_err(|err| Self::commit_error(id, err))?;
        Ok(proto_convert::commit_from_proto(proto))
    }

    async fn decode_commit_payload(&self, id: &CommitId, bytes: &[u8]) -> BackendResult<Commit> {
        let Some(raw) = git_object::raw_contents(Kind::Commit, bytes) else {
            return Self::decode_commit_proto(id, bytes);
        };
        match self.inner.read_commit(id).await {
            Err(BackendError::ObjectNotFound { .. }) => {
                self.write_raw_history(id, raw.to_vec()).await?;
                self.inner.read_commit(id).await
            }
            result => result,
        }
    }

    /// Put a raw commit into the local Git repository, with as much of its
    /// history as jj needs to read it.
    ///
    /// For a commit without its own metadata, jj goes down the Git parents
    /// until it finds commits that have metadata, and records all on the way.
    /// So the walk here ends at commits that the backend writes itself.
    async fn write_raw_history(&self, id: &CommitId, raw: Vec<u8>) -> BackendResult<()> {
        let mut pending = vec![(id.clone(), raw)];
        let mut seen: HashSet<CommitId> = HashSet::from([id.clone()]);
        while let Some((id, raw)) = pending.pop() {
            self.write_raw(Kind::Commit, id.as_bytes(), &raw)
                .map_err(|err| Self::commit_error(&id, err))?;
            let parents =
                git_object::raw_commit_parents(&raw).map_err(|err| Self::commit_error(&id, err))?;
            for parent in parents {
                if parent == *self.inner.root_commit_id() || !seen.insert(parent.clone()) {
                    continue;
                }
                let payload = self
                    .catalog
                    .fetch(KIND_COMMIT, parent.as_bytes())
                    .map_err(|err| Self::commit_error(&parent, err))?;
                match payload {
                    Some(payload) => match git_object::raw_contents(Kind::Commit, &payload) {
                        Some(raw) => pending.push((parent, raw.to_vec())),
                        None => {
                            let raw = self.materialize(&parent, &payload).await?;
                            pending.extend(raw.map(|raw| (parent, raw)));
                        }
                    },
                    // Not compacted yet, or lost. A replay that has only the
                    // Git object still has to go on below it.
                    None => {
                        let local = local_git_object(&self.inner, Kind::Commit, parent.as_bytes());
                        if let Some(raw) = local {
                            pending.push((parent, raw));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// The id that jj gives `commit` when it writes it, or `None` if it cannot.
    pub(super) async fn id_when_written(&self, commit: &Commit) -> BackendResult<Option<CommitId>> {
        Ok(self.git_form(commit).await?.map(|(id, _)| id))
    }

    /// The Git object that jj makes from `commit`, or `None` if it cannot.
    /// This asks jj itself, and leaves no commit behind: jj shows the bytes to
    /// the signer before it stores anything, and this signer refuses.
    async fn git_form(&self, commit: &Commit) -> BackendResult<Option<(CommitId, Vec<u8>)>> {
        if !has_git_form(commit) {
            return Ok(None);
        }
        self.bring_first_side(commit).await?;
        let mut bytes = None;
        let mut signer = |data: &[u8]| {
            bytes = Some(data.to_vec());
            Err(SignError::InvalidSignatureFormat)
        };
        let result = self.inner.write_commit(commit.clone(), Some(&mut signer));
        let result = result.await;
        let Some(bytes) = bytes else {
            let unsigned = || BackendError::Other("jj wrote a commit without its signature".into());
            return Err(result.err().unwrap_or_else(unsigned));
        };
        let id = git_object::id(Kind::Commit, &bytes).map_err(other_error)?;
        Ok(Some((CommitId::from_bytes(id.as_bytes()), bytes)))
    }

    /// Git stores a conflicted commit under a tree that copies the entries of
    /// the first side, and jj looks for that side only on the local disk. It
    /// may still be only in the bucket.
    async fn bring_first_side(&self, commit: &Commit) -> BackendResult<()> {
        if commit.root_tree.is_resolved() {
            return Ok(());
        }
        let side = commit.root_tree.first();
        let is_there = || local_git_object(&self.inner, Kind::Tree, side.as_bytes()).is_some();
        let tree = self.read_tree(RepoPath::root(), side).await?;
        // A raw tree is there now. jj would write it under another id.
        if is_there() || self.inner.write_tree(RepoPath::root(), &tree).await? == *side {
            return Ok(());
        }
        // The cache can have the record of an old segment, and a newer segment
        // the original.
        let packed = self
            .catalog
            .fetch_from_segment(KIND_TREE, side.as_bytes())
            .map_err(|err| Self::read_error("tree", side.hex(), err))?;
        if let Some(bytes) = packed {
            self.decode_tree_payload(side, &bytes).await?;
        }
        if is_there() {
            return Ok(());
        }
        Err(Self::only_as_read("tree", side.hex()))
    }

    /// An old segment has the object as jj reads it, and nobody has the
    /// original.
    fn only_as_read(object_type: &str, hash: String) -> BackendError {
        BackendError::ObjectNotFound {
            object_type: object_type.to_string(),
            hash,
            source: Some("only what jj reads in it is left".into()),
        }
    }

    /// Move the time of a new commit, as jj does, while its id is the one of a
    /// commit with other predecessors: an id does not cover them. jj looks only
    /// at the local disk, and the other commit can be in a segment.
    async fn avoid_packed_ids(&self, commit: &mut Commit) -> BackendResult<()> {
        while let Some(id) = self.id_when_written(commit).await? {
            let payload = self
                .catalog
                .fetch(KIND_COMMIT, id.as_bytes())
                .map_err(|err| Self::commit_error(&id, err))?;
            let Some(payload) = payload else {
                break;
            };
            let predecessors = match git_object::raw_contents(Kind::Commit, &payload) {
                Some(_) => Vec::new(),
                None => Self::decode_commit_proto(&id, &payload)?.predecessors,
            };
            if predecessors == commit.predecessors {
                break;
            }
            commit.committer.timestamp.timestamp.0 -= 1000;
        }
        Ok(())
    }

    /// Write a commit as jj does, but without a sync of its metadata.
    async fn write_unsigned_commit(
        &self,
        metadata: &CommitMetadata,
        mut commit: Commit,
    ) -> BackendResult<(CommitId, Commit)> {
        loop {
            let form = self.git_form(&commit).await?;
            let (id, bytes) = form.expect("the caller checked the signatures");
            // A Git commit has no root commit as a parent, and full seconds.
            // The result says what jj reads later.
            let root = self.root_commit_id();
            commit.parents.retain(|parent| parent != root);
            if commit.parents.is_empty() {
                commit.parents.push(root.clone());
            }
            let time = &mut commit.committer.timestamp.timestamp.0;
            *time = time.div_euclid(1000) * 1000;

            self.write_raw(Kind::Commit, id.as_bytes(), &bytes)
                .map_err(other_error)?;
            // Git must not collect the commit. An operation can name it, and
            // Git does not know that.
            let git_dir = self.inner.git_repo_path();
            let keep = git_dir.join("refs/jj/keep").join(id.hex());
            write_bytes_if_missing(&keep, format!("{}\n", id.hex()).as_bytes())
                .map_err(other_error)?;
            if metadata.add(&id, &commit).map_err(other_error)? {
                return Ok((id, commit));
            }
            // The id does not cover the predecessors, and another commit has
            // it. jj then moves the time of the new commit.
            commit.committer.timestamp.timestamp.0 -= 1000;
        }
    }

    /// Make sure that jj can read a commit which a segment has in jj's form. The
    /// result is the local Git object if the commit is not jj's own: an old
    /// segment has the form that jj read, and a WAL entry gave the original.
    /// jj has recorded nothing about that one, so its parents matter too.
    async fn materialize(&self, id: &CommitId, payload: &[u8]) -> BackendResult<Option<Vec<u8>>> {
        let commit = Self::decode_commit_proto(id, payload)?;
        if let Some(raw) = local_git_object(&self.inner, Kind::Commit, id.as_bytes()) {
            let is_own = matches!(self.id_when_written(&commit).await, Ok(Some(own)) if own == *id);
            return Ok((!is_own).then_some(raw));
        }
        let (written, _) = self.write_commit(commit, None).await?;
        if written != *id {
            return Err(Self::only_as_read("commit", id.hex()));
        }
        Ok(None)
    }
}

fn other_error(error: anyhow::Error) -> BackendError {
    BackendError::Other(error.into())
}

/// Whether jj has a Git form for the signatures of a commit. It panics on some
/// of the others when it signs a commit.
fn has_git_form(commit: &Commit) -> bool {
    let is_header = |text: &String| !text.contains(['<', '>', '\n']);
    let mut signatures = [&commit.author, &commit.committer].into_iter();
    signatures.all(|signature| {
        is_header(&signature.name)
            && is_header(&signature.email)
            && signature.timestamp.tz_offset.unsigned_abs() < 100 * 60
    })
}

/// The bytes of an object that the local Git repository has.
pub(super) fn local_git_object(
    backend: &jj_lib::git_backend::GitBackend,
    kind: Kind,
    id: &[u8],
) -> Option<Vec<u8>> {
    let oid = gix_hash::ObjectId::try_from(id).ok()?;
    let git_repo = backend.git_repo();
    let object = git_repo.try_find_object(oid).ok()??;
    (object.kind == kind).then(|| object.data.clone())
}

#[async_trait]
impl Backend for DemandPagedBackend {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn commit_id_length(&self) -> usize {
        self.inner.commit_id_length()
    }

    fn change_id_length(&self) -> usize {
        self.inner.change_id_length()
    }

    fn root_commit_id(&self) -> &CommitId {
        self.inner.root_commit_id()
    }

    fn root_change_id(&self) -> &ChangeId {
        self.inner.root_change_id()
    }

    fn empty_tree_id(&self) -> &TreeId {
        self.inner.empty_tree_id()
    }

    fn concurrency(&self) -> usize {
        self.inner.concurrency()
    }

    async fn read_file(
        &self,
        path: &RepoPath,
        id: &FileId,
    ) -> BackendResult<Pin<Box<dyn AsyncRead + Send>>> {
        if let Some(bytes) = self.catalog.nvme.get(KIND_FILE, id.as_bytes()) {
            return Ok(Box::pin(Cursor::new(bytes)));
        }
        match self.inner.read_file(path, id).await {
            Ok(reader) => Ok(reader),
            Err(err @ BackendError::ObjectNotFound { .. }) => {
                let Some(bytes) = self
                    .catalog
                    .fetch(KIND_FILE, id.as_bytes())
                    .map_err(|e| Self::read_error("file", id.hex(), e))?
                else {
                    return Err(err);
                };
                Ok(Box::pin(Cursor::new(bytes)))
            }
            Err(err) => Err(err),
        }
    }

    async fn write_file(
        &self,
        path: &RepoPath,
        contents: &mut (dyn AsyncRead + Send + Unpin),
    ) -> BackendResult<FileId> {
        use futures::io::AsyncReadExt as _;
        let mut bytes = Vec::new();
        contents
            .read_to_end(&mut bytes)
            .await
            .map_err(|err| BackendError::WriteObject {
                object_type: "file",
                source: Box::new(err),
            })?;
        let mut cursor = Cursor::new(bytes.clone());
        let id = self.inner.write_file(path, &mut cursor).await?;
        self.catalog.nvme.put(KIND_FILE, id.as_bytes(), &bytes);
        Ok(id)
    }

    async fn read_symlink(&self, path: &RepoPath, id: &SymlinkId) -> BackendResult<String> {
        if let Some(bytes) = self.catalog.nvme.get(KIND_SYMLINK, id.as_bytes()) {
            let target = String::from_utf8(bytes).map_err(|err| BackendError::InvalidUtf8 {
                object_type: "symlink".to_string(),
                hash: id.hex(),
                source: err.utf8_error(),
            })?;
            return Ok(target);
        }
        match self.inner.read_symlink(path, id).await {
            Ok(target) => Ok(target),
            Err(err @ BackendError::ObjectNotFound { .. }) => {
                let Some(bytes) = self
                    .catalog
                    .fetch(KIND_SYMLINK, id.as_bytes())
                    .map_err(|e| Self::read_error("symlink", id.hex(), e))?
                else {
                    return Err(err);
                };
                let target = String::from_utf8(bytes).map_err(|err| BackendError::InvalidUtf8 {
                    object_type: "symlink".to_string(),
                    hash: id.hex(),
                    source: err.utf8_error(),
                })?;
                Ok(target)
            }
            Err(err) => Err(err),
        }
    }

    async fn write_symlink(&self, path: &RepoPath, target: &str) -> BackendResult<SymlinkId> {
        let id = self.inner.write_symlink(path, target).await?;
        self.catalog
            .nvme
            .put(KIND_SYMLINK, id.as_bytes(), target.as_bytes());
        Ok(id)
    }

    async fn read_copy(&self, id: &CopyId) -> BackendResult<CopyHistory> {
        self.inner.read_copy(id).await
    }

    async fn write_copy(&self, copy: &CopyHistory) -> BackendResult<CopyId> {
        self.inner.write_copy(copy).await
    }

    async fn get_related_copies(&self, copy_id: &CopyId) -> BackendResult<Vec<RelatedCopy>> {
        self.inner.get_related_copies(copy_id).await
    }

    async fn read_tree(&self, path: &RepoPath, id: &TreeId) -> BackendResult<Tree> {
        if let Some(bytes) = self.catalog.nvme.get(KIND_TREE, id.as_bytes()) {
            return self.decode_tree_payload(id, &bytes).await;
        }
        match self.inner.read_tree(path, id).await {
            Ok(tree) => Ok(tree),
            Err(err @ BackendError::ObjectNotFound { .. }) => {
                let Some(bytes) = self
                    .catalog
                    .fetch(KIND_TREE, id.as_bytes())
                    .map_err(|e| Self::read_error("tree", id.hex(), e))?
                else {
                    return Err(err);
                };
                self.decode_tree_payload(id, &bytes).await
            }
            Err(err) => Err(err),
        }
    }

    async fn write_tree(&self, path: &RepoPath, contents: &Tree) -> BackendResult<TreeId> {
        let id = self.inner.write_tree(path, contents).await?;
        let encoded = proto_convert::tree_to_proto(contents).encode_to_vec();
        self.catalog.nvme.put(KIND_TREE, id.as_bytes(), &encoded);
        Ok(id)
    }

    async fn read_commit(&self, id: &CommitId) -> BackendResult<Commit> {
        if let Some(bytes) = self.catalog.nvme.get(KIND_COMMIT, id.as_bytes()) {
            return self.decode_commit_payload(id, &bytes).await;
        }
        match self.inner.read_commit(id).await {
            Ok(commit) => Ok(commit),
            Err(err @ BackendError::ObjectNotFound { .. }) => {
                let payload = self
                    .catalog
                    .fetch(KIND_COMMIT, id.as_bytes())
                    .map_err(|e| Self::commit_error(id, e))?;
                if let Some(bytes) = payload {
                    return self.decode_commit_payload(id, &bytes).await;
                }
                // The object that jj did not find can be an ancestor.
                let local = local_git_object(&self.inner, Kind::Commit, id.as_bytes());
                let Some(raw) = local else {
                    return Err(err);
                };
                self.write_raw_history(id, raw).await?;
                self.inner.read_commit(id).await
            }
            Err(err) => Err(err),
        }
    }

    async fn write_commit(
        &self,
        mut contents: Commit,
        sign_with: Option<&mut SigningFn>,
    ) -> BackendResult<(CommitId, Commit)> {
        self.bring_first_side(&contents).await?;
        let unsigned = sign_with.is_none() && has_git_form(&contents);
        if unsigned {
            self.avoid_packed_ids(&mut contents).await?;
        }
        let (id, stored) = match &self.metadata {
            Some(metadata) if unsigned => self.write_unsigned_commit(metadata, contents).await?,
            _ => self.inner.write_commit(contents, sign_with).await?,
        };
        let encoded = proto_convert::commit_to_proto(&stored).encode_to_vec();
        self.catalog.nvme.put(KIND_COMMIT, id.as_bytes(), &encoded);
        Ok((id, stored))
    }

    fn get_copy_records(
        &self,
        paths: Option<&[RepoPathBuf]>,
        root: &CommitId,
        head: &CommitId,
    ) -> BackendResult<BoxStream<'_, BackendResult<jj_lib::backend::CopyRecord>>> {
        self.inner.get_copy_records(paths, root, head)
    }

    async fn gc(&self, heads: &[CommitId], keep_newer: SystemTime) -> BackendResult<()> {
        self.inner.gc(heads, keep_newer).await
    }
}

// ─── Demand-paged jj operation store ──────────────────────────────────────────

pub struct DemandPagedOpStore {
    dir: PathBuf,
    directory: Directory,
    inner: jj_lib::simple_op_store::SimpleOpStore,
    catalog: Arc<SegmentCatalog>,
}

impl fmt::Debug for DemandPagedOpStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DemandPagedOpStore")
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

impl DemandPagedOpStore {
    fn load(
        dir: &Path,
        root_data: RootOperationData,
        catalog: Arc<SegmentCatalog>,
        directory: Directory,
    ) -> Self {
        Self {
            dir: dir.to_owned(),
            directory,
            inner: jj_lib::simple_op_store::SimpleOpStore::load(dir, root_data),
            catalog,
        }
    }

    /// Write a file as jj does, but without a sync.
    fn write(&self, kind: &'static str, dir: &str, id: &[u8], bytes: &[u8]) -> OpStoreResult<()> {
        write_bytes_if_missing(&self.dir.join(dir).join(to_hex(id)), bytes).map_err(|source| {
            OpStoreError::WriteObject {
                object_type: kind,
                source: source.into(),
            }
        })
    }

    fn decode_view_bytes(bytes: &[u8]) -> Result<View> {
        let proto = protos::simple_op_store::View::decode(bytes).context("decode view proto")?;
        proto_convert::view_from_proto(proto).context("convert view from proto")
    }

    fn decode_operation_bytes(bytes: &[u8]) -> Result<Operation> {
        let proto =
            protos::simple_op_store::Operation::decode(bytes).context("decode operation proto")?;
        proto_convert::operation_from_proto(proto).context("convert operation from proto")
    }

    fn op_read_error(object_type: &'static str, hash: String, err: anyhow::Error) -> OpStoreError {
        OpStoreError::ReadObject {
            object_type: object_type.to_string(),
            hash,
            source: err.into(),
        }
    }
}

#[async_trait]
impl OpStore for DemandPagedOpStore {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn root_operation_id(&self) -> &OperationId {
        self.inner.root_operation_id()
    }

    async fn read_view(&self, id: &ViewId) -> OpStoreResult<View> {
        if let Some(bytes) = self.catalog.nvme.get(KIND_VIEW, id.as_bytes()) {
            return Self::decode_view_bytes(&bytes)
                .map_err(|err| Self::op_read_error("view", id.hex(), err));
        }
        match self.inner.read_view(id).await {
            Ok(view) => Ok(view),
            Err(err @ OpStoreError::ObjectNotFound { .. }) => {
                let Some(bytes) = self
                    .catalog
                    .fetch(KIND_VIEW, id.as_bytes())
                    .map_err(|e| Self::op_read_error("view", id.hex(), e))?
                else {
                    return Err(err);
                };
                Self::decode_view_bytes(&bytes)
                    .map_err(|e| Self::op_read_error("view", id.hex(), e))
            }
            Err(err) => Err(err),
        }
    }

    async fn write_view(&self, view: &View) -> OpStoreResult<ViewId> {
        if self.directory == Directory::Workspace {
            return self.inner.write_view(view).await;
        }
        let id = ViewId::new(blake2b_hash(view).to_vec());
        let bytes = proto_convert::view_to_proto(view).encode_to_vec();
        self.write("view", "views", id.as_bytes(), &bytes)?;
        Ok(id)
    }

    async fn read_operation(&self, id: &OperationId) -> OpStoreResult<Operation> {
        if let Some(bytes) = self.catalog.nvme.get(KIND_OPERATION, id.as_bytes()) {
            let mut operation = Self::decode_operation_bytes(&bytes)
                .map_err(|err| Self::op_read_error("operation", id.hex(), err))?;
            if operation.parents.is_empty() {
                operation
                    .parents
                    .push(self.inner.root_operation_id().clone());
            }
            return Ok(operation);
        }
        match self.inner.read_operation(id).await {
            Ok(operation) => Ok(operation),
            Err(err @ OpStoreError::ObjectNotFound { .. }) => {
                let Some(bytes) = self
                    .catalog
                    .fetch(KIND_OPERATION, id.as_bytes())
                    .map_err(|e| Self::op_read_error("operation", id.hex(), e))?
                else {
                    return Err(err);
                };
                let mut operation = Self::decode_operation_bytes(&bytes)
                    .map_err(|e| Self::op_read_error("operation", id.hex(), e))?;
                if operation.parents.is_empty() {
                    operation
                        .parents
                        .push(self.inner.root_operation_id().clone());
                }
                Ok(operation)
            }
            Err(err) => Err(err),
        }
    }

    async fn write_operation(&self, operation: &Operation) -> OpStoreResult<OperationId> {
        if self.directory == Directory::Workspace {
            return self.inner.write_operation(operation).await;
        }
        assert!(!operation.parents.is_empty());
        let id = OperationId::new(blake2b_hash(operation).to_vec());
        let bytes = proto_convert::operation_to_proto(operation).encode_to_vec();
        self.write("operation", "operations", id.as_bytes(), &bytes)?;
        Ok(id)
    }

    async fn resolve_operation_id_prefix(
        &self,
        prefix: &HexPrefix,
    ) -> OpStoreResult<PrefixResolution<OperationId>> {
        let local = self.inner.resolve_operation_id_prefix(prefix).await?;
        if matches!(local, PrefixResolution::AmbiguousMatch) {
            return Ok(local);
        }
        Ok(local.plus(&self.catalog.resolve_operation_prefix(prefix)))
    }

    async fn gc(&self, head_ids: &[OperationId], keep_newer: SystemTime) -> OpStoreResult<()> {
        self.inner.gc(head_ids, keep_newer).await
    }
}

// ─── Store factory wiring ─────────────────────────────────────────────────────

pub(crate) fn store_factories(
    catalog: Arc<SegmentCatalog>,
    directory: Directory,
) -> jj_lib::store_factories::StoreFactories {
    let mut factories = jj_lib::default_backend_factories::default_backend_factories();
    let backend_catalog = catalog.clone();
    factories.add_backend(
        jj_lib::git_backend::GitBackend::NAME,
        Box::new(move |settings, store_path| {
            let backend =
                DemandPagedBackend::load(settings, store_path, backend_catalog.clone(), directory)?;
            Ok(Box::new(backend))
        }),
    );
    factories.add_op_store(
        jj_lib::simple_op_store::SimpleOpStore::NAME,
        Box::new(move |_settings, store_path, root_data| {
            let store = DemandPagedOpStore::load(store_path, root_data, catalog.clone(), directory);
            Ok(Box::new(store))
        }),
    );
    if directory == Directory::Cache {
        factories.add_index_store(
            DefaultIndexStore::NAME,
            Box::new(|_settings, store_path| Ok(Box::new(CacheIndexStore::load(store_path)))),
        );
    }
    factories
}

// ─── Checkpoint restoration and compaction ────────────────────────────────────

pub(super) fn write_bytes_overwrite(path: &Path, bytes: &[u8]) -> Result<()> {
    let Some(parent) = path.parent() else {
        bail!(
            "cannot write {} — it has no parent directory",
            path.display()
        );
    };
    fs::create_dir_all(parent)?;
    static SCRATCH_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let scratch = parent.join(format!(
        ".{}.{}.{}.tmp",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id(),
        SCRATCH_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    fs::write(&scratch, bytes)
        .with_context(|| format!("write scratch file {}", scratch.display()))?;
    match fs::rename(&scratch, path) {
        Ok(()) => Ok(()),
        Err(err) => {
            let _ = fs::remove_file(&scratch);
            Err(err).with_context(|| format!("rename into {}", path.display()))
        }
    }
}

fn collect_index_files(root: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) -> Result<()> {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err).with_context(|| format!("read {}", dir.display())),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                walk(root, &path, out)?;
            } else if file_type.is_file() {
                let relative = path
                    .strip_prefix(root)
                    .with_context(|| format!("relative path for {}", path.display()))?;
                let name = relative
                    .components()
                    .map(|component| component.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                let bytes = fs::read(&path)
                    .with_context(|| format!("read index file {}", path.display()))?;
                out.push((name, bytes));
            }
        }
        Ok(())
    }

    let mut files = Vec::new();
    walk(root, root, &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(files)
}

/// What a checkpoint adds to the segments.
#[derive(Default)]
struct CheckpointContents {
    segment: SegmentBuilder,
    /// Objects that the segments then hold with all that they name.
    complete: HashSet<ObjectKey>,
    /// Objects that nobody can give a better record than the lossy one that
    /// the segments have.
    lossy: Vec<ObjectKey>,
    /// Keys of the WAL entries that no replay needs after the checkpoint.
    superseded_entries: Vec<String>,
}

impl Repository {
    /// Read the checkpoint that the bucket names now, unless the catalog has it
    /// already.
    pub(super) fn load_new_checkpoint(&self) -> Result<Option<CheckpointPayload>> {
        let Some(bytes) = self
            .bucket
            .get(MANIFEST_KEY)
            .context("read Storage v2 manifest")?
        else {
            return Ok(None);
        };
        let manifest = StorageManifest::decode(&bytes)?;
        if self.catalog.checkpoint_id().as_ref() == Some(&manifest.checkpoint_id) {
            return Ok(None);
        }
        self.load_checkpoint_catalog(&manifest).map(Some)
    }

    fn load_checkpoint_catalog(&self, manifest: &StorageManifest) -> Result<CheckpointPayload> {
        let key = checkpoint_key(&manifest.checkpoint_id);
        let compressed = self
            .bucket
            .get(&key)
            .with_context(|| format!("read checkpoint {key}"))?
            .ok_or_else(|| anyhow!("checkpoint {key} is missing from the bucket"))?;
        anyhow::ensure!(
            blake2b_256_hex(&compressed) == manifest.checkpoint_id,
            "checkpoint content does not match {key}"
        );
        let json = zstd::stream::decode_all(compressed.as_slice())
            .context("decompress checkpoint payload")?;
        let payload: CheckpointPayload =
            serde_json::from_slice(&json).context("decode checkpoint payload")?;

        let segments = if manifest.live_segments.is_empty() {
            payload.segments.clone()
        } else {
            manifest.live_segments.clone()
        };
        self.catalog
            .install_from_checkpoint(manifest.checkpoint_id.clone(), segments, &payload)?;

        Ok(payload)
    }

    pub(super) fn restore_from_checkpoint(&self, payload: &CheckpointPayload) -> Result<()> {
        let index_dir = self.repo_dir.join("index");
        for (relative, bytes) in &payload.jj_index_files {
            let relative_path = Path::new(relative);
            if relative.is_empty()
                || relative_path.is_absolute()
                || relative_path.components().any(|component| {
                    matches!(
                        component,
                        Component::ParentDir | Component::RootDir | Component::Prefix(_)
                    )
                })
            {
                bail!("invalid checkpoint index path: {relative}");
            }
            // The other operations get their link to the shared index below.
            if relative
                .strip_prefix(OP_LINKS)
                .is_some_and(|operation| !payload.op_heads.iter().any(|head| head == operation))
            {
                continue;
            }
            write_bytes_overwrite(&index_dir.join(relative_path), bytes)?;
        }

        for (kind, hex_id, bytes) in &payload.head_ops_and_views {
            let id_bytes = from_hex(hex_id)
                .with_context(|| format!("decode checkpoint record id {hex_id}"))?;
            anyhow::ensure!(
                to_hex(&id_bytes) == *hex_id,
                "checkpoint record id is not canonical lowercase hex: {hex_id}"
            );
            let subdir = match *kind {
                KIND_OPERATION => "operations",
                KIND_VIEW => "views",
                other => bail!("unknown checkpoint record kind {other}"),
            };
            let path = self.op_store_path.join(subdir).join(hex_id);
            write_bytes_if_missing(&path, bytes)?;
        }
        self.share_checkpoint_index(&index_dir, payload)?;

        self.set_op_heads_exact(&payload.op_heads)?;
        self.clear_bootstrap_heads()?;
        self.write_heads_metadata(&HeadsMetadata {
            version: payload.version,
            workspace_heads: payload.workspace_heads.clone(),
        })?;
        Ok(())
    }

    /// Give all operations of the checkpoint one index with the commits of all
    /// its heads.
    ///
    /// jj builds the index of a later operation from only one operation below
    /// it, and reads the commits of the others again. An old release may have
    /// lost one that only an operation names. Then the index is all that is left
    /// of it, and no later operation would load. So jj's own store writes the
    /// index from the indexes, without the commits.
    fn share_checkpoint_index(&self, index_dir: &Path, payload: &CheckpointPayload) -> Result<()> {
        let links: BTreeMap<&str, &[u8]> = payload
            .jj_index_files
            .iter()
            .filter_map(|(path, link)| Some((path.strip_prefix(OP_LINKS)?, &link[..])))
            .collect();
        let (index_store, store) = (DefaultIndexStore::load(index_dir), self.repo_loader.store());
        let mut shared: Option<(jj_lib::operation::Operation, Box<dyn MutableIndex>)> = None;
        for head in &payload.op_heads {
            if !links.contains_key(&head[..]) {
                continue;
            }
            let id = OperationId::new(from_hex(head)?);
            let operation = pollster::block_on(self.repo_loader.load_operation(&id))
                .with_context(|| format!("read checkpoint operation {head}"))?;
            let index = pollster::block_on(index_store.get_index_at_op(&operation, store))
                .with_context(|| format!("read the index of checkpoint operation {head}"))?;
            match &mut shared {
                None => shared = Some((operation, index.start_modification())),
                Some((_, shared)) => shared.merge_in(&*index)?,
            }
        }
        let links_dir = index_dir.join(OP_LINKS);
        let new_link = match shared {
            Some((operation, index)) => {
                index_store.write_index(index, &operation)?;
                Some(fs::read(links_dir.join(operation.id().hex()))?)
            }
            None => None,
        };
        for (operation, link) in links {
            let link = new_link.as_deref().unwrap_or(link);
            write_bytes_overwrite(&links_dir.join(operation), link)?;
        }
        Ok(())
    }

    pub(super) fn set_op_heads_exact(&self, target_hex: &[String]) -> Result<()> {
        let mut target: Vec<String> = target_hex.to_vec();
        target.sort();
        target.dedup();
        if target.is_empty() {
            target.push(self.repo_loader.op_store().root_operation_id().hex());
        }
        let current = self.read_jj_op_heads()?;
        if current == target {
            return Ok(());
        }
        let current_set: HashSet<String> = current.iter().cloned().collect();
        let target_set: HashSet<String> = target.iter().cloned().collect();
        let old_ids: Vec<OperationId> = current
            .iter()
            .filter(|head| !target_set.contains(*head))
            .map(|head| from_hex(head).map(OperationId::new))
            .collect::<Result<Vec<_>>>()?;
        let anchor = target
            .first()
            .context("checkpoint has no operation heads")?;
        let anchor_id = OperationId::new(from_hex(anchor)?);
        pollster::block_on(self.op_heads_store.update_op_heads(&old_ids, &anchor_id))
            .map_err(|e| anyhow!("set restored op heads: {e}"))?;
        for head in target.iter().skip(1) {
            if current_set.contains(head) {
                continue;
            }
            let id = OperationId::new(from_hex(head)?);
            pollster::block_on(self.op_heads_store.update_op_heads(&[], &id))
                .map_err(|e| anyhow!("add restored op head {head}: {e}"))?;
        }
        let after = self.read_jj_op_heads()?;
        anyhow::ensure!(
            after == target,
            "restored op heads {after:?} do not match checkpoint {target:?}"
        );
        Ok(())
    }

    fn write_storage_manifest(&self, bytes: &[u8], expected: Option<&str>) -> Result<()> {
        if self.bucket_conditional_put {
            // Retrying these same bytes against a newer etag would discard
            // the other compactor's checkpoint and live segments.
            match self.bucket.compare_and_put(MANIFEST_KEY, bytes, expected) {
                Ok(_) => {}
                Err(CasError::Conflict) => {
                    bail!("storage manifest changed during compaction; retry")
                }
                Err(CasError::Other(err)) => return Err(err.context("update storage manifest")),
            }
        } else {
            self.bucket.put_overwrite(MANIFEST_KEY, bytes)?;
        }
        Ok(())
    }

    /// Pack what the segments do not have yet, and write a checkpoint of the
    /// indexed heads. With `gc`, remove the WAL entries and the checkpoint that
    /// the new one makes unnecessary.
    pub fn compact_sync(&self, gc: bool) -> Result<CompactResponse> {
        let _guard = self.begin_publish("compact")?;
        // Read before the index, like in `follow_index`.
        let previous = self.bucket.get_with_etag(MANIFEST_KEY)?;
        let (previous, previous_etag) = match previous {
            Some((bytes, etag)) => (Some(StorageManifest::decode(&bytes)?), Some(etag)),
            None => (None, None),
        };
        if let Some(manifest) = &previous {
            if self.catalog.checkpoint_id().as_ref() != Some(&manifest.checkpoint_id) {
                self.load_checkpoint_catalog(manifest)?;
            }
        }
        let index = self.follow_new_index()?;

        let mut contents = self.collect_contents(&index.op_heads)?;
        let packed_objects = contents.segment.len();
        let packed_raw_bytes = contents.segment.raw_bytes();
        let mut live_segments = self.catalog.live_segments();
        let mut new_segment_id = None;
        let mut packed_compressed_bytes = 0;
        let segment = std::mem::take(&mut contents.segment);
        if !segment.is_empty() {
            let (segment_id, segment_bytes, _) = segment.finish()?;
            packed_compressed_bytes = segment_bytes.len() as u64;
            let key = segment_key(&segment_id);
            self.bucket
                .put_immutable(&key, &segment_bytes)
                .with_context(|| format!("write segment {key}"))?;
            if !live_segments.contains(&segment_id) {
                live_segments.push(segment_id.clone());
            }
            new_segment_id = Some(segment_id);
        }

        let payload = self.checkpoint_payload(&index, live_segments, &contents)?;
        let checkpoint_id = self.write_checkpoint(&payload, previous_etag.as_deref())?;

        let mut swept_wal_entries = 0;
        let mut swept_checkpoints = 0;
        if gc {
            // All previously live segments are retained by incremental packing.
            // Unlisted objects may be staged by another compactor before its
            // manifest CAS. Only the superseded checkpoint is ours to delete.
            if let Some(previous) = previous.filter(|old| old.checkpoint_id != checkpoint_id) {
                let key = checkpoint_key(&previous.checkpoint_id);
                self.bucket
                    .delete(&key)
                    .with_context(|| format!("delete stale checkpoint {key}"))?;
                swept_checkpoints = 1;
            }
            self.bucket
                .delete_all(&contents.superseded_entries)
                .context("delete stale WAL entries")?;
            swept_wal_entries = contents.superseded_entries.len();
        }

        Ok(CompactResponse {
            checkpoint_id,
            new_segment_id,
            packed_objects,
            packed_raw_bytes,
            packed_compressed_bytes,
            live_segments: payload.segments.len(),
            swept_wal_entries,
            swept_segments: 0,
            swept_checkpoints,
        })
    }

    /// Read what a checkpoint of `heads` has to add to the segments.
    fn collect_contents(&self, heads: &[String]) -> Result<CheckpointContents> {
        let mut contents = CheckpointContents::default();
        let mut seen: HashSet<OperationId> = HashSet::new();
        let mut shown: Vec<CommitId> = Vec::new();
        let mut others: BTreeSet<CommitId> = BTreeSet::new();
        for head in heads {
            if is_root_operation_hex(head) {
                continue;
            }
            let head = OperationId::new(from_hex(head)?);
            for operation in self.operations_below(&head, |id| seen.contains(id))? {
                let id = operation.id();
                if !self.catalog.contains(KIND_OPERATION, id.as_bytes()) {
                    let data = self.get_operation_sync(id.as_bytes())?;
                    contents.segment.insert(KIND_OPERATION, id.to_bytes(), data);
                }
                let view_id = operation.view_id();
                if !self.catalog.contains(KIND_VIEW, view_id.as_bytes()) {
                    if let Some(data) = self.view_data(view_id)? {
                        contents.segment.insert(KIND_VIEW, view_id.to_bytes(), data);
                    }
                }
                let view = pollster::block_on(operation.view())
                    .map_err(|e| anyhow!("read view {} for compaction: {e}", view_id.hex()))?;
                shown.extend(view.store_view().head_ids.iter().cloned());
                others.extend(self.commits_named_by(&operation)?);
                seen.insert(id.clone());
            }
        }

        self.collect_commits(shown, &mut contents)
            .context("read the history for compaction")?;
        // The heads of a view have all commits that jj shows below them. For the
        // others, such as predecessors, the old side of a conflicted bookmark
        // and saved workspaces, a loss in an old bucket is tolerated.
        others.extend(self.workspace_commits()?);
        for commit in others {
            match self.collect_commits([commit.clone()], &mut contents) {
                Err(error) if is_loss(&error) => {
                    tracing::warn!(
                        commit = %commit.hex(),
                        error = format!("{error:#}"),
                        "a commit that is below no head of a view has lost an object"
                    );
                }
                result => result?,
            }
        }

        // An entry can hold more: what is left of a commit that has lost a
        // part, and in old entries the uploads of other clients, which a later
        // operation may refer to.
        for key in self.bucket.list_prefix("wal/")? {
            let Some(op_hex) = key.strip_prefix("wal/") else {
                continue;
            };
            if !from_hex(op_hex).is_ok_and(|id| seen.contains(&OperationId::new(id))) {
                continue;
            }
            let Some(entry) = self.read_wal_entry(&key, op_hex)? else {
                continue;
            };
            for record in entry.records {
                let kind = catalog_kind(record.kind);
                let key = (record.kind, record.id);
                if contents.segment.contains(kind, &key.1) || self.is_packed(&key) {
                    continue;
                }
                let record = wal::WalRecord {
                    kind: key.0,
                    id: key.1,
                    data: record.data,
                };
                if let Some(record) = self.usable_form(record)? {
                    contents.segment.insert(kind, record.id, record.data);
                }
            }
            if !heads.iter().any(|head| head == op_hex) {
                contents.superseded_entries.push(key);
            }
        }
        let lossy = self.lossy_objects()?;
        for key in self.repairable(&lossy, |_| true)? {
            let record = self.read_record(&key)?.ok_or_else(|| missing(&key))?;
            let kind = catalog_kind(key.0);
            contents.segment.insert(kind, record.id, record.data);
        }
        let is_left = |key: &&ObjectKey| !contents.segment.contains(catalog_kind(key.0), &key.1);
        contents.lossy = lossy.iter().filter(is_left).cloned().collect();
        contents.lossy.sort_by(|a, b| a.1.cmp(&b.1));
        Ok(contents)
    }

    /// `None` for the view of the root operation, which is in no store.
    fn view_data(&self, id: &ViewId) -> Result<Option<Vec<u8>>> {
        if id.as_bytes().iter().all(|&byte| byte == 0) {
            return Ok(None);
        }
        self.get_view_sync(id.as_bytes()).map(Some)
    }

    /// Add `roots` with all that they need. What can be read is added also when
    /// this fails with the first object that is lost.
    fn collect_commits(
        &self,
        roots: impl IntoIterator<Item = CommitId>,
        contents: &mut CheckpointContents,
    ) -> Result<()> {
        let complete = &contents.complete;
        let delta = Walk::new(self, |key: &ObjectKey| {
            Ok(complete.contains(key) || self.is_complete(key))
        })
        .extend(roots)?;
        let mut lost = delta.missing.first().map(missing);
        for key in delta.objects.iter().filter(|key| !self.is_packed(key)) {
            match self.read_record(key) {
                Ok(Some(record)) => {
                    let kind = catalog_kind(key.0);
                    contents.segment.insert(kind, record.id, record.data);
                }
                Ok(None) => {
                    lost.get_or_insert_with(|| missing(key));
                }
                Err(error) if is_loss(&error) => {
                    lost.get_or_insert(error);
                }
                Err(error) => return Err(error),
            }
        }
        match lost {
            Some(error) => Err(error),
            None => {
                contents.complete.extend(delta.objects);
                Ok(())
            }
        }
    }

    /// The checkpoint of the indexed heads over these segments.
    fn checkpoint_payload(
        &self,
        index: &wal::IndexObject,
        segments: Vec<String>,
        contents: &CheckpointContents,
    ) -> Result<CheckpointPayload> {
        let mut head_ops_and_views = BTreeSet::new();
        for head in index.op_heads.iter().filter(|h| !is_root_operation_hex(h)) {
            let id = OperationId::new(from_hex(head)?);
            let operation = pollster::block_on(self.repo_loader.load_operation(&id))
                .map_err(|e| anyhow!("read operation {head} for compaction: {e}"))?;
            let data = self.get_operation_sync(id.as_bytes())?;
            head_ops_and_views.insert((KIND_OPERATION, head.clone(), data));
            let view_id = operation.view_id();
            if let Some(data) = self.view_data(view_id)? {
                head_ops_and_views.insert((KIND_VIEW, view_id.hex(), data));
            }
        }

        // Loading brings the index files up to the heads.
        self.load_head_repo()?;
        let jj_index_files = collect_index_files(&self.repo_dir.join("index"))?;

        let mut segment_of: BTreeMap<(u8, Vec<u8>), &String> = BTreeMap::new();
        for segment_id in &segments {
            for (kind, id) in self.catalog.read_segment(segment_id)?.iter_keys() {
                segment_of.insert((kind, id.to_vec()), segment_id);
            }
        }
        let mut incomplete = Vec::new();
        for (kind, id) in segment_of.keys() {
            let record_kind = match *kind {
                KIND_COMMIT => wal::RecordKind::Commit,
                KIND_TREE => wal::RecordKind::Tree,
                _ => continue,
            };
            let key = (record_kind, id.clone());
            if !contents.complete.contains(&key) && !self.catalog.is_complete(&key) {
                incomplete.push((*kind, to_hex(id)));
            }
        }
        let lossy = contents.lossy.iter();
        let lossy = lossy.map(|(kind, id)| (catalog_kind(*kind), to_hex(id)));
        let object_index = segment_of
            .iter()
            .map(|((kind, id), segment_id)| ObjectSegmentRef {
                kind: *kind,
                id_hex: to_hex(id),
                segment_id: segment_id.to_string(),
            })
            .collect();
        Ok(CheckpointPayload {
            version: index.version,
            op_heads: index.op_heads.clone(),
            workspace_heads: index.workspace_heads.clone(),
            segments,
            object_index,
            incomplete: Some(incomplete),
            lossy: Some(lossy.collect()),
            jj_index_files,
            head_ops_and_views: head_ops_and_views.into_iter().collect(),
        })
    }

    /// Write the checkpoint, let the manifest name it, and serve from it.
    fn write_checkpoint(
        &self,
        payload: &CheckpointPayload,
        previous_etag: Option<&str>,
    ) -> Result<String> {
        let json = serde_json::to_vec(payload).context("encode checkpoint payload JSON")?;
        let bytes = zstd::bulk::compress(&json, 3).context("compress checkpoint payload")?;
        let checkpoint_id = blake2b_256_hex(&bytes);
        let key = checkpoint_key(&checkpoint_id);
        self.bucket
            .put_immutable(&key, &bytes)
            .with_context(|| format!("write checkpoint {key}"))?;
        let updated_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        let manifest = StorageManifest {
            version: payload.version,
            checkpoint_id: checkpoint_id.clone(),
            checkpoint_op_heads: payload.op_heads.clone(),
            live_segments: payload.segments.clone(),
            updated_at,
        };
        self.write_storage_manifest(&manifest.encode()?, previous_etag)?;
        self.catalog.install_from_checkpoint(
            checkpoint_id.clone(),
            payload.segments.clone(),
            payload,
        )?;
        Ok(checkpoint_id)
    }

    pub fn needs_background_compaction(&self) -> Result<bool> {
        let manifest = match self.bucket.get(MANIFEST_KEY)? {
            Some(bytes) => Some(StorageManifest::decode(&bytes)?),
            None => None,
        };
        let index = match self.bucket.get(wal::INDEX_KEY)? {
            Some(bytes) => Some(wal::IndexObject::decode(&bytes).context("decode bucket index")?),
            None => None,
        };

        let Some(manifest) = manifest else {
            return Ok(index.is_some()
                || !self.bucket.list_prefix("wal/")?.is_empty()
                || !self.bucket.list_prefix("workspaces/")?.is_empty());
        };

        if let Some(index) = &index {
            if manifest.version != index.version || manifest.checkpoint_op_heads != index.op_heads {
                return Ok(true);
            }
        }

        let checkpoint_heads: HashSet<&str> = manifest
            .checkpoint_op_heads
            .iter()
            .map(String::as_str)
            .collect();
        for key in self.bucket.list_prefix("wal/")? {
            if let Some(op_hex) = key.strip_prefix("wal/") {
                if !checkpoint_heads.contains(op_hex)
                    && self.catalog.contains(KIND_OPERATION, &from_hex(op_hex)?)
                {
                    return Ok(true);
                }
            }
        }

        self.has_unpacked_workspace()
    }

    pub fn storage_stats_sync(&self) -> Result<StorageStatsResponse> {
        let replay = self.boot_replay();
        let stats = self.nvme.stats();
        Ok(StorageStatsResponse {
            backend: self.bucket.backend_name().to_string(),
            location: self.bucket.describe(),
            checkpoint_loaded: replay.checkpoint_loaded,
            checkpoint_id: self.catalog.checkpoint_id(),
            segment_count: self.catalog.segment_count(),
            indexed_objects: self.catalog.indexed_objects(),
            replayed_entries: replay.entries,
            nvme_cache_used_bytes: stats.used_bytes,
            nvme_cache_max_bytes: self.nvme_cache_max_bytes,
            nvme_cache_entries: stats.entries,
            nvme_cache_hits: stats.hits,
            nvme_cache_misses: stats.misses,
            nvme_cache_evictions: stats.evictions,
        })
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use jj_lib::backend::TreeValue;
    use jj_lib::settings::UserSettings;
    use jj_tandem_protocol::forge::{
        DiffFileStatus, FileChange, FileChangeAction, NewCommitRequest, SnapshotRequest,
        TreeEntryKind,
    };
    use std::path::PathBuf;

    struct TestTempDir {
        path: PathBuf,
    }

    impl TestTempDir {
        fn new(label: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "tandem-storage-v2-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn test_settings() -> UserSettings {
        UserSettings::from_config_and_home_dir(jj_lib::config::StackedConfig::with_defaults(), None)
            .expect("test settings")
    }

    fn bucket_spec(root: &Path) -> String {
        let bucket = root.join("bucket");
        fs::create_dir_all(&bucket).expect("create bucket dir");
        bucket.to_string_lossy().into_owned()
    }

    fn pseudo_random(len: usize, seed: u64) -> Vec<u8> {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            out.push((state >> 24) as u8);
        }
        out
    }

    fn upsert(path: &str, bytes: &[u8]) -> FileChange {
        use base64::Engine as _;
        FileChange {
            path: path.to_string(),
            action: FileChangeAction::Upsert,
            content_base64: Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
            file_id: None,
            executable: Some(false),
            symlink_target: None,
        }
    }

    fn delete(path: &str) -> FileChange {
        FileChange {
            path: path.to_string(),
            action: FileChangeAction::Delete,
            content_base64: None,
            file_id: None,
            executable: None,
            symlink_target: None,
        }
    }

    fn symlink(path: &str, target: &str) -> FileChange {
        FileChange {
            path: path.to_string(),
            action: FileChangeAction::Symlink,
            content_base64: None,
            file_id: None,
            executable: None,
            symlink_target: Some(target.to_string()),
        }
    }

    fn snapshot_request(
        expected_version: Option<u64>,
        description: Option<&str>,
        changes: Vec<FileChange>,
    ) -> SnapshotRequest {
        SnapshotRequest {
            expected_version,
            base_rev: None,
            description: description.map(str::to_string),
            sparse_paths: None,
            changes,
        }
    }

    #[test]
    fn a_directory_with_a_workspace_keeps_the_syncs_of_jj() {
        for (directory, ours) in [(Directory::Cache, true), (Directory::Workspace, false)] {
            let root = TestTempDir::new("directory");
            let host = super::super::HostResources::new(directory);
            let path = root.path().join("repo");
            let faults = super::super::FaultPoints::from_environment();
            let spec = bucket_spec(root.path());
            let repo = Repository::new_with_faults_and_budget(
                &test_settings(),
                path.clone(),
                Some(&spec),
                faults,
                host,
            )
            .unwrap();
            let index_store = repo.repo_loader.index_store();
            assert_eq!(
                index_store.downcast_ref::<CacheIndexStore>().is_some(),
                ours
            );
            let op_store = repo
                .repo_loader
                .op_store()
                .downcast_ref::<DemandPagedOpStore>();
            assert_eq!(op_store.unwrap().directory, directory);
            let backend = repo.store.backend_impl::<DemandPagedBackend>().unwrap();
            assert_eq!(backend.metadata.is_some(), ours);
            assert_eq!(path.join(jj_tandem_storage::CACHE_MARK).exists(), ours);
        }
    }

    #[test]
    fn compact_sync_and_o1_cold_recovery_with_bounded_nvme_cache() {
        let settings = test_settings();
        let root = TestTempDir::new("compact-cold");
        let spec = bucket_spec(root.path());
        let cache_dir = root.path().join("cache");
        let cache_limit = 64 * 1024;

        let repo = Repository::new_with_cache_limit(
            &settings,
            cache_dir.clone(),
            Some(&spec),
            cache_limit,
        )
        .expect("open repository");
        let admin = crate::PublishAuthority::Admin;

        let files: Vec<Vec<u8>> = (0..6).map(|i| pseudo_random(16 * 1024, i + 10)).collect();
        let note_v1 = b"needle one\noriginal line\n".to_vec();
        let first = repo
            .snapshot_workspace_sync(
                "ws",
                &snapshot_request(
                    Some(0),
                    Some("first commit"),
                    vec![
                        upsert("f0.bin", &files[0]),
                        upsert("f1.bin", &files[1]),
                        upsert("f2.bin", &files[2]),
                        upsert("f3.bin", &files[3]),
                        upsert("f4.bin", &files[4]),
                        upsert("f5.bin", &files[5]),
                        upsert("src/note.txt", &note_v1),
                        symlink("src/link", "note.txt"),
                    ],
                ),
                &admin,
            )
            .expect("first snapshot");

        repo.new_workspace_commit_sync(
            "ws",
            &NewCommitRequest {
                expected_version: Some(1),
                parents: None,
                description: Some("second base".to_string()),
            },
            &admin,
        )
        .expect("new commit before amended snapshot");

        let note_v2 = b"needle two\nupdated line\n".to_vec();
        let added = pseudo_random(16 * 1024, 99);
        let second = repo
            .snapshot_workspace_sync(
                "ws",
                &snapshot_request(
                    Some(2),
                    None,
                    vec![
                        delete("f0.bin"),
                        upsert("f6.bin", &added),
                        upsert("src/note.txt", &note_v2),
                    ],
                ),
                &admin,
            )
            .expect("amended snapshot");
        let third = repo
            .new_workspace_commit_sync(
                "ws",
                &NewCommitRequest {
                    expected_version: Some(3),
                    parents: None,
                    description: Some("third commit".to_string()),
                },
                &admin,
            )
            .expect("third commit");

        repo.set_bookmark_sync("main", "workspace:ws", &admin)
            .expect("set bookmark");

        let compact = repo.compact_sync(false).expect("compact");
        assert!(compact.new_segment_id.is_some());
        assert!(compact.packed_objects > 0);
        assert!(compact.packed_raw_bytes > 0);
        assert!(compact.packed_compressed_bytes > 0);
        assert_eq!(compact.swept_wal_entries, 0);
        assert!(compact.live_segments >= 1);
        let before_stats = repo.storage_stats_sync().expect("stats before");
        assert_eq!(
            before_stats.checkpoint_id.as_deref(),
            Some(compact.checkpoint_id.as_str())
        );
        drop(repo);

        fs::remove_dir_all(&cache_dir).expect("wipe entire cache directory");

        let cold = Repository::new_with_cache_limit(
            &settings,
            cache_dir.clone(),
            Some(&spec),
            cache_limit,
        )
        .expect("cold open after cache wipe");
        let stats = cold.storage_stats_sync().expect("stats after cold open");
        assert!(stats.checkpoint_loaded, "checkpoint must load on cold boot");
        assert_eq!(
            stats.checkpoint_id.as_deref(),
            Some(compact.checkpoint_id.as_str())
        );
        assert_eq!(stats.replayed_entries, 0, "checkpoint boot replays no WAL");
        assert_eq!(stats.segment_count, compact.live_segments);
        assert!(stats.indexed_objects > 0);

        // Workspace shard metadata and exact file bytes for every commit.
        let workspace = cold.get_workspace_sync("ws").expect("workspace");
        assert_eq!(workspace.commit_id, third.commit_id);
        assert_eq!(workspace.shard_version, Some(4));

        let (_, _, _, bytes) = cold
            .read_file_sync(&first.commit_id, "f0.bin")
            .expect("first f0");
        assert_eq!(bytes, files[0]);
        let (_, _, _, bytes) = cold
            .read_file_sync(&first.commit_id, "src/note.txt")
            .expect("first note");
        assert_eq!(bytes, note_v1);
        let (_, _, _, bytes) = cold
            .read_file_sync(&second.commit_id, "f1.bin")
            .expect("second f1");
        assert_eq!(bytes, files[1]);
        let (_, _, _, bytes) = cold
            .read_file_sync(&third.commit_id, "f6.bin")
            .expect("third f6");
        assert_eq!(bytes, added);
        let (_, _, _, bytes) = cold
            .read_file_sync(&third.commit_id, "src/note.txt")
            .expect("third note");
        assert_eq!(bytes, note_v2);
        let paths = cold
            .list_tree_sync(&third.commit_id, None, &[])
            .expect("list tree")
            .entries
            .into_iter()
            .map(|entry| (entry.path, entry.kind))
            .collect::<Vec<_>>();
        assert!(paths.contains(&("src/link".to_string(), TreeEntryKind::Symlink)));
        assert!(!paths.iter().any(|(path, _)| path == "f0.bin"));
        assert!(paths.contains(&("f6.bin".to_string(), TreeEntryKind::File)));

        let log = cold
            .log_sync(Some("workspace:ws"), 10)
            .expect("log sharded workspace");
        let commit_ids: Vec<&str> = log
            .commits
            .iter()
            .map(|commit| commit.commit_id.as_str())
            .collect();
        assert_eq!(commit_ids[0], third.commit_id);
        assert_eq!(commit_ids[1], second.commit_id);
        assert_eq!(commit_ids[2], first.commit_id);

        let search = cold
            .search_sync("workspace:ws", "needle", None, false, 10)
            .expect("search");
        assert!(search
            .matches
            .iter()
            .any(|found| found.path == "src/note.txt" && found.line == "needle two"));
        assert!(search.matches.iter().all(|found| found.path != "f6.bin"));

        let diff = cold
            .diff_sync(Some(&first.commit_id), &third.commit_id, None)
            .expect("diff");
        let by_path: BTreeMap<&str, &jj_tandem_protocol::forge::DiffFileEntry> = diff
            .files
            .iter()
            .map(|entry| (entry.path.as_str(), entry))
            .collect();
        assert_eq!(by_path["f0.bin"].status, DiffFileStatus::Removed);
        assert_eq!(by_path["f6.bin"].status, DiffFileStatus::Added);
        assert_eq!(by_path["src/note.txt"].status, DiffFileStatus::Modified);
        assert!(by_path["src/note.txt"]
            .patch
            .as_deref()
            .unwrap_or_default()
            .contains("+needle two"));

        // Read a small object twice back-to-back to guarantee a cache hit, and
        // touch enough large blobs to force bounded-cache eviction.
        let _ = cold
            .read_file_sync(&third.commit_id, "src/note.txt")
            .expect("repeat note read one");
        let _ = cold
            .read_file_sync(&third.commit_id, "src/note.txt")
            .expect("repeat note read two");
        let _ = cold
            .search_sync("workspace:ws", "needle", None, false, 10)
            .expect("second search");

        let after = cold.storage_stats_sync().expect("stats after reads");
        assert!(
            after.nvme_cache_used_bytes <= cache_limit,
            "used {} bytes exceeds cap {cache_limit}",
            after.nvme_cache_used_bytes
        );
        assert_eq!(after.nvme_cache_max_bytes, cache_limit);
        assert!(after.nvme_cache_hits > 0, "expected NVMe cache hits");
        assert!(
            after.nvme_cache_evictions > 0,
            "expected bounded cache evictions, stats: {after:?}"
        );
    }

    fn test_repo(label: &str) -> (TestTempDir, Repository) {
        let root = TestTempDir::new(label);
        let spec = bucket_spec(root.path());
        let repo = Repository::new_with_cache_limit(
            &test_settings(),
            root.path().join("cache"),
            Some(&spec),
            0,
        )
        .unwrap();
        (root, repo)
    }

    #[test]
    fn gc_preserves_file_uploaded_before_an_unrelated_publish() {
        let (root, repo) = test_repo("gc-staged");
        let bytes = b"delayed file\x00\xff";
        let (file, _) = repo.put_object_sync("file", bytes).unwrap();
        let (other, _) = repo.put_object_sync("file", b"unrelated").unwrap();
        let initial = repo.read_jj_op_heads().unwrap().remove(0);
        let (b1, _) = publish_file(&repo, &initial, &other);
        let key = wal::wal_key(&b1);
        let (b2, _) = publish_file(&repo, &b1, &other);
        repo.compact_sync(true).unwrap();
        assert!(!repo.bucket.exists(&key).unwrap());

        let (_, commit) = publish_file(&repo, &b2, &file);
        drop(repo);
        let cold = cold_repo(&root);
        assert_eq!(cold.read_file_sync(&commit, "note").unwrap().3, bytes);
    }

    #[test]
    fn compact_preserves_file_and_symlink_with_identical_bytes() {
        let (root, repo) = test_repo("compact-file-symlink");
        let bytes = b"shared/target/bytes";
        let (file_id, _) = repo.put_object_sync("file", bytes).unwrap();
        let (symlink_id, _) = repo.put_object_sync("symlink", bytes).unwrap();
        assert_eq!(file_id, symlink_id);
        let (other, _) = repo.put_object_sync("file", b"unrelated").unwrap();
        let initial = repo.read_jj_op_heads().unwrap().remove(0);
        let (b1, _) = publish_file(&repo, &initial, &other);
        let (b2, _) = publish_file(&repo, &b1, &other);
        repo.compact_sync(true).unwrap();

        let tree = Tree::from_sorted_entries(vec![
            (
                jj_lib::repo_path::RepoPathComponentBuf::new("file".to_owned()).unwrap(),
                TreeValue::File {
                    id: FileId::new(file_id.clone()),
                    executable: false,
                    copy_id: CopyId::new(vec![]),
                },
            ),
            (
                jj_lib::repo_path::RepoPathComponentBuf::new("link".to_owned()).unwrap(),
                TreeValue::Symlink(SymlinkId::new(symlink_id.clone())),
            ),
        ]);
        let (tree_id, _) = repo
            .put_object_sync("tree", &proto_convert::tree_to_proto(&tree).encode_to_vec())
            .unwrap();
        let commit = protos::simple_store::Commit {
            parents: vec![repo.store.root_commit_id().as_bytes().to_vec()],
            root_tree: vec![tree_id],
            change_id: file_id[..16].to_vec(),
            ..Default::default()
        };
        let (commit_id, _) = repo
            .put_object_sync("commit", &commit.encode_to_vec())
            .unwrap();
        let view = protos::simple_op_store::View {
            head_ids: vec![commit_id.clone()],
            ..Default::default()
        };
        let operation = protos::simple_op_store::Operation {
            view_id: repo.put_view_sync(&view.encode_to_vec()).unwrap(),
            parents: vec![from_hex(&b2).unwrap()],
            ..Default::default()
        };
        let op_id = repo.put_operation_sync(&operation.encode_to_vec()).unwrap();
        let result = repo
            .update_op_heads_sync(
                op_id,
                repo.get_heads_sync().unwrap().version,
                None,
                &crate::PublishAuthority::Admin,
            )
            .unwrap();
        assert!(result.ok);
        let commit_hex = to_hex(&commit_id);
        drop(repo);

        let cold = cold_repo(&root);
        assert_eq!(cold.read_file_sync(&commit_hex, "file").unwrap().3, bytes);
        assert_eq!(cold.get_object_sync("symlink", &symlink_id).unwrap(), bytes);
    }

    #[test]
    fn compaction_refuses_to_lose_a_tree() {
        let (_root, repo) = test_repo("compact-lost-tree");
        let (file, _) = repo.put_object_sync("file", b"kept").unwrap();
        let initial = repo.read_jj_op_heads().unwrap().remove(0);
        let (_, commit) = publish_file(&repo, &initial, &file);
        let before = repo.bucket.get(MANIFEST_KEY).unwrap();
        let commit = CommitId::new(from_hex(&commit).unwrap());
        let commit = pollster::block_on(repo.store.backend().read_commit(&commit)).unwrap();
        let tree = commit.root_tree.iter().next().unwrap().hex();
        let git = repo.git_backend().unwrap().git_repo_path().to_owned();
        fs::remove_file(git.join("objects").join(&tree[..2]).join(&tree[2..])).unwrap();

        let error = repo.compact_sync(true).unwrap_err();
        assert!(format!("{error:#}").contains(&tree), "{error:#}");
        assert_eq!(repo.bucket.get(MANIFEST_KEY).unwrap(), before);
    }

    fn cold_repo(root: &TestTempDir) -> Repository {
        Repository::new_with_cache_limit(
            &test_settings(),
            root.path().join("cold"),
            Some(&bucket_spec(root.path())),
            0,
        )
        .unwrap()
    }

    // Publish a reference to a previously uploaded file.
    fn publish_file(repo: &Repository, parent: &str, file: &[u8]) -> (String, String) {
        let tree = Tree::from_sorted_entries(vec![(
            jj_lib::repo_path::RepoPathComponentBuf::new("note".to_owned()).unwrap(),
            TreeValue::File {
                id: FileId::new(file.to_vec()),
                executable: false,
                copy_id: CopyId::new(vec![]),
            },
        )]);
        let (tree_id, _) = repo
            .put_object_sync("tree", &proto_convert::tree_to_proto(&tree).encode_to_vec())
            .unwrap();
        let commit = protos::simple_store::Commit {
            parents: vec![repo.store.root_commit_id().as_bytes().to_vec()],
            root_tree: vec![tree_id],
            change_id: file[..16].to_vec(),
            ..Default::default()
        };
        let (commit_id, _) = repo
            .put_object_sync("commit", &commit.encode_to_vec())
            .unwrap();
        let view = protos::simple_op_store::View {
            head_ids: vec![commit_id.clone()],
            ..Default::default()
        };
        let operation = protos::simple_op_store::Operation {
            view_id: repo.put_view_sync(&view.encode_to_vec()).unwrap(),
            parents: vec![from_hex(parent).unwrap()],
            ..Default::default()
        };
        let id = repo.put_operation_sync(&operation.encode_to_vec()).unwrap();
        let result = repo
            .update_op_heads_sync(
                id.clone(),
                repo.get_heads_sync().unwrap().version,
                None,
                &crate::PublishAuthority::Admin,
            )
            .unwrap();
        assert!(result.ok);
        (to_hex(&id), to_hex(&commit_id))
    }

    #[test]
    fn cold_replay_stops_at_compacted_non_head_parent() {
        let (root, repo) = test_repo("gc-delayed");
        let initial = repo.read_jj_op_heads().unwrap().remove(0);
        let (base, _) = repo.put_object_sync("file", b"base").unwrap();
        let (o1, base_commit) = publish_file(&repo, &initial, &base);
        let (left, _) = repo.put_object_sync("file", b"left\x00").unwrap();
        let (o2, left_commit) = publish_file(&repo, &o1, &left);
        repo.compact_sync(true).unwrap();
        assert!(!repo.bucket.exists(&wal::wal_key(&o1)).unwrap());

        // Keep both heads visible until recovery instead of merging them on publish.
        repo.faults.fail_reconciles(1);
        let (right, _) = repo.put_object_sync("file", b"right\xff").unwrap();
        let (o3, right_commit) = publish_file(&repo, &o1, &right);
        assert!(!repo.bucket.exists(&wal::wal_key(&o1)).unwrap());
        drop(repo);

        let cold = cold_repo(&root);
        let mut expected = [o2, o3.clone()];
        expected.sort();
        assert_eq!(cold.read_jj_op_heads().unwrap(), expected);
        let op = pollster::block_on(
            cold.repo_loader
                .load_operation(&OperationId::new(from_hex(&o3).unwrap())),
        )
        .unwrap();
        let parents = pollster::block_on(op.parents()).unwrap();
        assert_eq!(parents[0].id().hex(), o1);
        let view = pollster::block_on(parents[0].view()).unwrap();
        assert!(view
            .heads()
            .contains(&CommitId::new(from_hex(&base_commit).unwrap())));
        assert_eq!(
            cold.read_file_sync(&left_commit, "note").unwrap().3,
            b"left\x00"
        );
        assert_eq!(
            cold.read_file_sync(&right_commit, "note").unwrap().3,
            b"right\xff"
        );
    }

    #[test]
    fn manifest_conflict_preserves_the_other_compactors_checkpoint() {
        let (_root, repo) = test_repo("compact-cas");
        repo.bucket.put_overwrite(MANIFEST_KEY, b"winner").unwrap();
        assert!(repo.write_storage_manifest(b"stale", None).is_err());
        assert_eq!(repo.bucket.get(MANIFEST_KEY).unwrap().unwrap(), b"winner");
    }

    #[test]
    fn gc_does_not_remove_another_compactors_staged_objects() {
        let (_root, repo) = test_repo("compact-concurrent");
        repo.durably_initialize().unwrap();
        let keys = [
            segment_key(&"ab".repeat(32)),
            checkpoint_key(&"cd".repeat(32)),
        ];
        for key in &keys {
            repo.bucket.put_immutable(key, b"staged").unwrap();
        }
        repo.compact_sync(true).unwrap();
        for key in &keys {
            assert_eq!(repo.bucket.get(key).unwrap().unwrap(), b"staged");
        }
    }

    #[test]
    fn segment_identity_is_verified_before_read_or_compaction() {
        let (_root, repo) = test_repo("compact-integrity");
        repo.durably_initialize().unwrap();
        let compact = repo.compact_sync(false).unwrap();
        let segment = compact.new_segment_id.unwrap();
        let head = from_hex(&repo.read_jj_op_heads().unwrap()[0]).unwrap();
        let mut builder = SegmentBuilder::new();
        builder.insert(KIND_OPERATION, head.clone(), b"wrong bytes".to_vec());
        let (_, wrong, _) = builder.finish().unwrap();
        repo.bucket
            .put_overwrite(&segment_key(&segment), &wrong)
            .unwrap();
        assert!(repo.catalog.fetch(KIND_OPERATION, &head).is_err());
        assert!(repo.compact_sync(true).is_err());
    }

    #[test]
    fn malformed_tree_upload_returns_an_error() {
        let (_root, repo) = test_repo("tree-upload");
        let tree = protos::simple_store::Tree {
            entries: vec![protos::simple_store::tree::Entry {
                name: "missing-value".into(),
                value: None,
            }],
        };
        assert!(repo.put_object_sync("tree", &tree.encode_to_vec()).is_err());
    }

    #[test]
    fn malformed_commit_upload_returns_an_error() {
        let (_root, repo) = test_repo("commit-upload");
        assert!(repo.put_object_sync("commit", &[]).is_err());
    }

    #[test]
    fn gc_only_sweeps_wal_covered_by_the_checkpoint() {
        let (_root, repo) = test_repo("compact-pending");
        repo.durably_initialize().unwrap();
        let key = wal::wal_key(&"ab".repeat(64));
        repo.bucket.put_immutable(&key, b"in flight").unwrap();
        repo.compact_sync(true).unwrap();
        assert_eq!(repo.bucket.get(&key).unwrap().unwrap(), b"in flight");
        assert!(!repo.needs_background_compaction().unwrap());
    }

    #[test]
    fn rejects_checkpoint_stored_under_the_wrong_id() {
        let (_root, repo) = test_repo("checkpoint-identity");
        repo.durably_initialize().unwrap();
        let compact = repo.compact_sync(true).unwrap();
        let bytes = repo
            .bucket
            .get(&checkpoint_key(&compact.checkpoint_id))
            .unwrap()
            .unwrap();
        let mut manifest =
            StorageManifest::decode(&repo.bucket.get(MANIFEST_KEY).unwrap().unwrap()).unwrap();
        manifest.checkpoint_id = "ab".repeat(32);
        repo.bucket
            .put_immutable(&checkpoint_key(&manifest.checkpoint_id), &bytes)
            .unwrap();
        assert!(repo.load_checkpoint_catalog(&manifest).is_err());
    }

    #[test]
    fn warm_restart_loads_catalog_without_rewinding_post_checkpoint_heads() {
        let settings = test_settings();
        let root = TestTempDir::new("compact-warm");
        let spec = bucket_spec(root.path());
        let cache = root.path().join("cache");
        let open =
            || Repository::new_with_cache_limit(&settings, cache.clone(), Some(&spec), 0).unwrap();
        let admin = crate::PublishAuthority::Admin;
        let repo = open();
        let bytes = b"before checkpoint\x00\xff";
        let snapshot = repo
            .snapshot_workspace_sync(
                "ws",
                &snapshot_request(Some(0), None, vec![upsert("note", bytes)]),
                &admin,
            )
            .unwrap();
        repo.set_bookmark_sync("main", "workspace:ws", &admin)
            .unwrap();
        let compact = repo.compact_sync(true).unwrap();
        drop(repo);
        fs::remove_dir_all(&cache).unwrap();
        let cold = open();
        let indexed = cold.storage_stats_sync().unwrap().indexed_objects;
        cold.set_bookmark_sync("after", &snapshot.commit_id, &admin)
            .unwrap();
        let heads = cold.read_jj_op_heads().unwrap();
        drop(cold);

        let warm = open();
        let stats = warm.storage_stats_sync().unwrap();
        assert!(stats.checkpoint_loaded);
        assert_eq!(stats.checkpoint_id, Some(compact.checkpoint_id));
        assert_eq!(stats.segment_count, compact.live_segments);
        assert_eq!(stats.indexed_objects, indexed);
        assert_eq!(stats.replayed_entries, 0);
        assert_eq!(warm.read_jj_op_heads().unwrap(), heads);
        assert_eq!(
            warm.read_file_sync(&snapshot.commit_id, "note").unwrap().3,
            bytes
        );
        let next = warm.compact_sync(true).unwrap();
        assert_eq!(
            warm.storage_stats_sync().unwrap().checkpoint_id,
            Some(next.checkpoint_id)
        );
        assert!(!warm.needs_background_compaction().unwrap());
    }

    #[test]
    fn compact_sync_gc_and_incremental_wal_delta_recovery() {
        let settings = test_settings();
        let root = TestTempDir::new("compact-gc");
        let spec = bucket_spec(root.path());
        let cache_dir = root.path().join("cache");
        let cache_limit = 4 * 1024 * 1024;

        let repo = Repository::new_with_cache_limit(
            &settings,
            cache_dir.clone(),
            Some(&spec),
            cache_limit,
        )
        .expect("open repository");
        let admin = crate::PublishAuthority::Admin;
        let pre_bytes = b"pre gc bytes \x00\xff\n";

        let pre = repo
            .snapshot_workspace_sync(
                "ws",
                &snapshot_request(Some(0), Some("pre gc"), vec![upsert("pre.txt", pre_bytes)]),
                &admin,
            )
            .expect("pre gc snapshot");
        repo.set_bookmark_sync("main", "workspace:ws", &admin)
            .expect("set main");
        repo.set_bookmark_sync("dev", &pre.commit_id, &admin)
            .expect("set dev");

        let compact = repo.compact_sync(true).expect("compact with gc");
        assert!(compact.new_segment_id.is_some());
        assert!(compact.packed_objects > 0);
        assert!(
            compact.swept_wal_entries > 0,
            "expected WAL entries swept, response: {compact:?}"
        );
        let swept_checkpoint_id = compact.checkpoint_id.clone();

        // One more commit and exactly one global operation after GC.
        let post_bytes = b"post gc bytes \x00\xfe\n";
        repo.new_workspace_commit_sync(
            "ws",
            &NewCommitRequest {
                expected_version: Some(1),
                parents: None,
                description: Some("post gc commit".to_string()),
            },
            &admin,
        )
        .expect("post gc commit");
        let post = repo
            .snapshot_workspace_sync(
                "ws",
                &snapshot_request(Some(2), None, vec![upsert("post.txt", post_bytes)]),
                &admin,
            )
            .expect("post gc snapshot");
        repo.set_bookmark_sync("feature", "workspace:ws", &admin)
            .expect("one global op after gc");
        drop(repo);

        fs::remove_dir_all(&cache_dir).expect("wipe cache");
        let cold = Repository::new_with_cache_limit(
            &settings,
            cache_dir.clone(),
            Some(&spec),
            cache_limit,
        )
        .expect("cold open");
        let stats = cold.storage_stats_sync().expect("stats");
        assert!(stats.checkpoint_loaded);
        assert_eq!(
            stats.checkpoint_id.as_deref(),
            Some(swept_checkpoint_id.as_str())
        );
        assert_eq!(
            stats.replayed_entries, 1,
            "only the one post-checkpoint WAL delta entry replays"
        );

        let (_, _, _, pre_read) = cold
            .read_file_sync(&pre.commit_id, "pre.txt")
            .expect("read pre-gc commit file");
        assert_eq!(pre_read, pre_bytes);
        let (_, _, _, post_read) = cold
            .read_file_sync(&post.commit_id, "post.txt")
            .expect("read post-gc commit file");
        assert_eq!(post_read, post_bytes);
        let (_, _, _, post_pre_read) = cold
            .read_file_sync(&post.commit_id, "pre.txt")
            .expect("post-gc commit inherits pre file");
        assert_eq!(post_pre_read, pre_bytes);
    }

    fn run_git(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).expect("git stdout is UTF-8")
    }

    fn git_source(root: &TestTempDir) -> PathBuf {
        let source = root.path().join("source-git");
        fs::create_dir_all(&source).expect("create source dir");
        run_git(&source, &["init", "-q", "-b", "main"]);
        run_git(&source, &["config", "user.name", "Test User"]);
        run_git(&source, &["config", "user.email", "test@example.com"]);
        run_git(&source, &["config", "commit.gpgsign", "false"]);
        source
    }

    fn check_interrupted_version_zero_import(checkpoint: bool) {
        let settings = test_settings();
        let root = TestTempDir::new("interrupted-import");
        let source = git_source(&root);
        let bytes = b"imported\x00\xff";
        fs::write(source.join("note"), bytes).unwrap();
        run_git(&source, &["add", "note"]);
        run_git(&source, &["commit", "-q", "-m", "import"]);
        let spec = bucket_spec(root.path());
        let (imported, _) = Repository::import_local_git(
            &settings,
            root.path().join("import"),
            Some(&spec),
            &source,
            None,
        )
        .unwrap();
        let index =
            wal::IndexObject::decode(&imported.bucket.get(wal::INDEX_KEY).unwrap().unwrap())
                .unwrap();
        assert_eq!(index.version, 0);
        if checkpoint {
            imported.compact_sync(true).unwrap();
        }
        drop(imported);

        // Stop between initializing the local jj repo and replaying the bucket.
        let cache = root.path().join("cold");
        let interrupted = Repository::open_with_faults_and_budget_and_cache_limit(
            &settings,
            cache.clone(),
            Some(&spec),
            crate::FaultPoints::inert(),
            super::super::HostResources::new(Directory::Cache),
            0,
        )
        .unwrap();
        let marker = interrupted.tandem_dir.join("bootstrap-heads.json");
        assert!(marker.exists());
        assert!(!cache.join(".tandem-initializing").exists());
        drop(interrupted);

        let recovered = cold_repo(&root);
        assert_eq!(recovered.read_jj_op_heads().unwrap(), index.op_heads);
        assert!(!marker.exists());
        let replay = recovered.boot_replay();
        assert_eq!(replay.checkpoint_loaded, checkpoint);
        assert_eq!(replay.entries == 0, checkpoint);
        assert_eq!(recovered.read_file_sync("main", "note").unwrap().3, bytes);
    }

    #[test]
    fn interrupted_version_zero_import_restores_checkpoint() {
        check_interrupted_version_zero_import(true);
    }

    #[test]
    fn interrupted_version_zero_import_replays_wal() {
        check_interrupted_version_zero_import(false);
    }

    #[test]
    fn imported_git_repo_survives_compact_gc_and_cold_boot() {
        let settings = test_settings();
        let root = TestTempDir::new("import-compact");
        let source = git_source(&root);

        let first_hello = b"hello v1\x00\xff\n";
        let first_root = b"root v1\n";
        fs::create_dir_all(source.join("dir")).expect("nested dir");
        fs::write(source.join("dir/hello.txt"), first_hello).expect("write hello");
        fs::write(source.join("root.txt"), first_root).expect("write root");
        run_git(&source, &["add", "--all"]);
        run_git(&source, &["commit", "-q", "-m", "first commit"]);
        run_git(&source, &["branch", "feature"]);
        let feature_tip = run_git(&source, &["rev-parse", "feature"])
            .trim()
            .to_string();

        let second_hello = b"hello v2 \x00\xfe\n";
        let second_only = b"second only\n";
        fs::write(source.join("dir/hello.txt"), second_hello).expect("write hello v2");
        fs::write(source.join("dir/second.txt"), second_only).expect("write second");
        run_git(&source, &["add", "--all"]);
        run_git(&source, &["commit", "-q", "-m", "second commit"]);
        let main_tip = run_git(&source, &["rev-parse", "main"]).trim().to_string();

        let spec = bucket_spec(root.path());
        let (imported, summary) = Repository::import_local_git(
            &settings,
            root.path().join("imported-repo"),
            Some(&spec),
            &source,
            None,
        )
        .expect("import local git");
        assert_eq!(summary.imported_bookmarks, vec!["feature", "main"]);
        assert_eq!(summary.head_commit_id.as_deref(), Some(main_tip.as_str()));

        let compact = imported.compact_sync(true).expect("compact imported");
        assert!(compact.new_segment_id.is_some());
        assert!(compact.packed_objects > 0);
        assert!(compact.swept_wal_entries > 0);
        drop(imported);

        let cold = Repository::new(&settings, root.path().join("cold-cache"), Some(&spec))
            .expect("cold boot imported checkpoint");
        let stats = cold.storage_stats_sync().expect("stats");
        assert!(stats.checkpoint_loaded);
        assert_eq!(stats.replayed_entries, 0);

        let cold_repo = pollster::block_on(cold.repo_loader.load_at_head(None))
            .expect("load cold repo at head");
        let bookmarks: BTreeMap<String, String> = cold_repo
            .view()
            .local_bookmarks()
            .filter(|(_, target)| target.is_present())
            .map(|(name, target)| {
                (
                    name.as_str().to_string(),
                    target.as_normal().expect("normal bookmark").hex(),
                )
            })
            .collect();
        assert_eq!(bookmarks["feature"], feature_tip);
        assert_eq!(bookmarks["main"], main_tip);

        let (commit_id, _, _, hello) = cold
            .read_file_sync("main", "dir/hello.txt")
            .expect("read main hello");
        assert_eq!(commit_id, main_tip);
        assert_eq!(hello, second_hello);
        let (_, _, _, second) = cold
            .read_file_sync("main", "dir/second.txt")
            .expect("read main second");
        assert_eq!(second, second_only);
        let (commit_id, _, _, feature_root) = cold
            .read_file_sync("feature", "root.txt")
            .expect("read feature root");
        assert_eq!(commit_id, feature_tip);
        assert_eq!(feature_root, first_root);
        let (_, _, _, feature_hello) = cold
            .read_file_sync("feature", "dir/hello.txt")
            .expect("read feature hello");
        assert_eq!(feature_hello, first_hello);

        // Reading the raw imported commit back must preserve its exact Git id.
        let main_commit_bytes = cold
            .get_object_sync("commit", &from_hex(&main_tip).unwrap())
            .expect("read imported commit object");
        let commit_proto = protos::simple_store::Commit::decode(main_commit_bytes.as_slice())
            .expect("decode commit proto");
        assert_eq!(
            proto_convert::commit_from_proto(commit_proto).change_id,
            cold.store
                .get_commit(&CommitId::new(from_hex(&main_tip).unwrap()))
                .expect("read commit")
                .change_id()
                .clone()
        );
        let (_, _, _, root_bytes) = cold
            .read_file_sync("main", "root.txt")
            .expect("read main root");
        assert_eq!(root_bytes, first_root);
    }

    #[test]
    fn an_imported_tree_with_an_old_file_mode_stays_readable() {
        use std::io::Write as _;
        let settings = test_settings();
        let root = TestTempDir::new("import-old-mode");
        let source = git_source(&root);
        fs::write(source.join("note"), b"old mode\x00\n").unwrap();
        let blob = run_git(&source, &["hash-object", "-w", "note"]);
        let blob = from_hex(blob.trim()).unwrap();
        // Git itself no longer writes this mode, but old repositories have it.
        let raw = root.path().join("tree");
        let mut file = fs::File::create(&raw).unwrap();
        file.write_all(&[b"100664 note\0", blob.as_slice()].concat())
            .unwrap();
        let raw = raw.to_str().unwrap();
        let tree = run_git(
            &source,
            &["hash-object", "-w", "-t", "tree", "--literally", raw],
        );
        let tree = tree.trim();
        let commit = run_git(&source, &["commit-tree", tree, "-m", "old"]);
        run_git(&source, &["update-ref", "refs/heads/main", commit.trim()]);

        let spec = bucket_spec(root.path());
        let (imported, _) = Repository::import_local_git(
            &settings,
            root.path().join("imported"),
            Some(&spec),
            &source,
            None,
        )
        .unwrap();
        let id = from_hex(tree).unwrap();
        let warm = imported.read_object("tree", &id).unwrap();
        assert!(matches!(
            warm,
            jj_tandem_protocol::object_stream::Answer::NormalizedTree(_)
        ));
        imported.compact_sync(true).unwrap();
        drop(imported);

        // Only the checkpoint is left, which holds what jj reads.
        let cold = cold_repo(&root);
        assert!(cold.boot_replay().checkpoint_loaded);
        let read = cold.read_object("tree", &id).unwrap();
        assert_eq!(read, warm);
        assert_eq!(
            cold.read_file_sync("main", "note").unwrap().3,
            b"old mode\x00\n"
        );
    }

    #[test]
    fn needs_background_compaction_tracks_writes_and_shards() {
        let root = TestTempDir::new("bg-compact");
        let bucket = root.path().join("bucket");
        fs::create_dir_all(&bucket).unwrap();
        let spec = bucket.to_string_lossy().into_owned();
        let settings = UserSettings::from_config_and_home_dir(
            jj_lib::config::StackedConfig::with_defaults(),
            None,
        )
        .expect("settings");

        let repo = Repository::new(&settings, root.path().join("cache"), Some(&spec)).unwrap();
        repo.durably_initialize().unwrap();
        assert!(repo.needs_background_compaction().unwrap());

        repo.compact_sync(true).unwrap();
        assert!(!repo.needs_background_compaction().unwrap());

        let snap = repo
            .snapshot_workspace_sync(
                "agent-a",
                &SnapshotRequest {
                    expected_version: None,
                    base_rev: None,
                    description: Some("dirty shard".to_string()),
                    changes: vec![FileChange {
                        path: "note.txt".to_string(),
                        action: FileChangeAction::Upsert,
                        content_base64: Some(base64::Engine::encode(
                            &base64::engine::general_purpose::STANDARD,
                            b"hello\n",
                        )),
                        file_id: None,
                        executable: Some(false),
                        symlink_target: None,
                    }],
                    sparse_paths: None,
                },
                &crate::PublishAuthority::Admin,
            )
            .unwrap();
        assert!(repo.needs_background_compaction().unwrap());

        repo.compact_sync(true).unwrap();
        assert!(!repo.needs_background_compaction().unwrap());

        repo.land_sync(
            jj_tandem_protocol::forge::LandRequest {
                source: snap.commit_id,
                target_bookmark: Some("main".to_string()),
                allow_conflicts: Some(false),
                message: None,
            },
            &crate::PublishAuthority::Admin,
        )
        .unwrap();
        assert!(repo.needs_background_compaction().unwrap());

        repo.compact_sync(true).unwrap();
        assert!(!repo.needs_background_compaction().unwrap());
    }
}
