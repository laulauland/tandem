//! The object catalog, and jj's stores that read through it.
//!
//! The newest checkpoint says in which segment each object is. A cold boot reads
//! only that, and single objects come from the segments when something needs
//! them, through a bounded cache of segments on the disk.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::SystemTime;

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
use jj_lib::object_id::{HexPrefix, ObjectId as _, PrefixResolution};
use jj_lib::op_store::{
    OpStore, OpStoreError, OpStoreResult, Operation, OperationId, RootOperationData, View, ViewId,
};
use jj_lib::repo_path::RepoPath;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::signing::SignError;
use jj_tandem_jj::git_object::{self, Kind};
use jj_tandem_jj::{proto_convert, protos};
use jj_tandem_protocol::forge::StorageStatsResponse;
use jj_tandem_storage::nvme_cache::NvmeCache;
use jj_tandem_storage::segment_cache::SegmentCache;
use jj_tandem_wal as wal;
use prost::Message as _;
use serde::{Deserialize, Serialize};

use super::checkpoint::Checkpoint;
use super::closure::ObjectKey;
use super::commit_metadata::CommitMetadata;
use super::record::{is_as_read, replay_of, Replay};
use super::shared_index::CheckpointIndexStore;
use super::{from_hex, to_hex, write_bytes_if_missing, Directory, Repository};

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

// ─── Segment catalog ──────────────────────────────────────────────────────────

/// Finds the objects of the installed checkpoint.
pub struct SegmentCatalog {
    segments: SegmentCache,
    /// Objects that this host wrote. Packed ones come from `segments`.
    nvme: Arc<NvmeCache>,
    checkpoint: RwLock<Arc<Checkpoint>>,
}

impl fmt::Debug for SegmentCatalog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SegmentCatalog")
            .field("checkpoint", &self.checkpoint_id())
            .field("objects", &self.indexed_objects())
            .finish_non_exhaustive()
    }
}

impl SegmentCatalog {
    pub fn new(segments: SegmentCache, nvme: Arc<NvmeCache>) -> Self {
        Self {
            segments,
            nvme,
            checkpoint: RwLock::default(),
        }
    }

    /// The checkpoint of this moment. A caller that asks it more than once gets
    /// answers that fit together.
    pub fn checkpoint(&self) -> Arc<Checkpoint> {
        self.checkpoint
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn install(&self, checkpoint: Checkpoint) {
        *self
            .checkpoint
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Arc::new(checkpoint);
    }

    pub fn contains(&self, kind: u8, id: &[u8]) -> bool {
        self.checkpoint().find(kind, id).is_some()
    }

    pub fn segment_count(&self) -> usize {
        self.checkpoint().segments().len()
    }

    pub fn indexed_objects(&self) -> usize {
        self.checkpoint()
            .manifest()
            .map_or(0, |manifest| manifest.objects)
    }

    pub fn checkpoint_id(&self) -> Option<String> {
        self.checkpoint().id().map(str::to_owned)
    }

    /// Give `visit` each packed object of these kinds, segment by segment.
    pub(super) fn visit(
        &self,
        kinds: &[wal::RecordKind],
        mut visit: impl FnMut(wal::WalRecord) -> Result<()>,
    ) -> Result<()> {
        let checkpoint = self.checkpoint();
        let mut by_segment: BTreeMap<&str, Vec<ObjectKey>> = BTreeMap::new();
        for (kind, id, location) in checkpoint.objects() {
            let kind = kinds.iter().find(|wanted| catalog_kind(**wanted) == kind);
            if let Some(kind) = kind {
                let objects = by_segment.entry(location.segment).or_default();
                objects.push((*kind, id.to_vec()));
            }
        }
        for (segment, objects) in by_segment {
            for (kind, id) in objects {
                let data = self
                    .segments
                    .get(segment, catalog_kind(kind), &id)?
                    .with_context(|| {
                        format!("segment {segment} does not hold object {}", to_hex(&id))
                    })?;
                visit(wal::WalRecord { kind, id, data })?;
            }
        }
        Ok(())
    }

    /// The packed object, or `None` if no segment has it. A segment with other
    /// bytes under the id does not have it: the object is as lost as one that is
    /// in no segment. For a commit, see [`DemandPagedBackend::fetch_commit`].
    pub fn fetch(&self, kind: wal::RecordKind, id: &[u8]) -> Result<Option<Vec<u8>>> {
        self.fetch_if(kind, id, |data| match replay_of(kind, data) {
            Ok(Replay::Object(found)) => Ok(found == id),
            Ok(Replay::Commit(_)) => bail!("only the backend knows the id of a commit"),
            Err(_) => Ok(false),
        })
    }

    /// `is_it` says whether the bytes give the id. It runs until it has said so
    /// once for the open segment, because a segment does not change.
    fn fetch_if(
        &self,
        kind: wal::RecordKind,
        id: &[u8],
        is_it: impl FnOnce(&[u8]) -> Result<bool>,
    ) -> Result<Option<Vec<u8>>> {
        let checkpoint = self.checkpoint();
        let Some(location) = checkpoint.find(catalog_kind(kind), id) else {
            return Ok(None);
        };
        let segment = location.segment;
        let packed = self
            .segments
            .read(segment, catalog_kind(kind), id)
            .with_context(|| format!("read {kind:?} from segment {segment}"))?;
        let Some(packed) = packed else {
            return Ok(None);
        };
        if !packed.is_checked() {
            // An old checkpoint does not say which records are lossy.
            let may_be_lossy = location.lossy || checkpoint.legacy_key().is_some();
            if !is_it(packed.data())? && !(may_be_lossy && is_as_read(kind, packed.data())) {
                tracing::error!(
                    segment,
                    ?kind,
                    id = %to_hex(id),
                    "a segment has other bytes for this object, so it counts as lost"
                );
                return Ok(None);
            }
            packed.set_checked();
        }
        Ok(Some(packed.into_data()))
    }

    /// For those who check the bytes themselves, or look for wrong ones.
    pub(super) fn fetch_unchecked(&self, kind: u8, id: &[u8]) -> Result<Option<Vec<u8>>> {
        match self.checkpoint().find(kind, id) {
            Some(location) => self.fetch_from(location.segment, kind, id),
            None => Ok(None),
        }
    }

    pub(super) fn fetch_from(&self, segment: &str, kind: u8, id: &[u8]) -> Result<Option<Vec<u8>>> {
        self.segments
            .get(segment, kind, id)
            .with_context(|| format!("read object kind={kind} from segment {segment}"))
    }

    pub(super) fn segments(&self) -> &SegmentCache {
        &self.segments
    }

    pub fn resolve_operation_prefix(&self, prefix: &HexPrefix) -> PrefixResolution<OperationId> {
        let mut matches = self.operation_ids_with_prefix(&prefix.hex()).into_iter();
        match (matches.next(), matches.next()) {
            (None, _) => PrefixResolution::NoMatch,
            (Some(id), None) => PrefixResolution::SingleMatch(OperationId::new(id)),
            (Some(_), Some(_)) => PrefixResolution::AmbiguousMatch,
        }
    }

    pub fn operation_ids_with_prefix(&self, hex_prefix: &str) -> BTreeSet<Vec<u8>> {
        let prefix = hex_prefix.to_ascii_lowercase();
        let checkpoint = self.checkpoint();
        let runs = checkpoint.runs().iter();
        runs.flat_map(|run| run.ids_with_prefix(KIND_OPERATION, &prefix))
            .map(<[u8]>::to_vec)
            .collect()
    }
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
                match self.fetch_commit(&parent)? {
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

    /// As [`SegmentCatalog::fetch`], for a commit.
    fn fetch_commit(&self, id: &CommitId) -> BackendResult<Option<Vec<u8>>> {
        let is_it = |data: &[u8]| match replay_of(wal::RecordKind::Commit, data) {
            Ok(Replay::Object(found)) => Ok(found == id.as_bytes()),
            Ok(Replay::Commit(commit)) => {
                match pollster::block_on(self.id_when_written(&commit)) {
                    Ok(found) => Ok(found.as_ref() == Some(id)),
                    // Nobody can write it without its first side.
                    Err(BackendError::ObjectNotFound { .. }) => Ok(false),
                    Err(error) => Err(error.into()),
                }
            }
            Err(_) => Ok(false),
        };
        self.catalog
            .fetch_if(wal::RecordKind::Commit, id.as_bytes(), is_it)
            .map_err(|err| Self::commit_error(id, err))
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
        // The cache can have the tree as jj writes it, and a segment the original.
        let packed = self
            .catalog
            .fetch(wal::RecordKind::Tree, side.as_bytes())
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
            let Some(payload) = self.fetch_commit(&id)? else {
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
                    .fetch(wal::RecordKind::File, id.as_bytes())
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
                    .fetch(wal::RecordKind::Symlink, id.as_bytes())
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
                    .fetch(wal::RecordKind::Tree, id.as_bytes())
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
                if let Some(bytes) = self.fetch_commit(id)? {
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
            // The disk has no file, or one that jj cannot read.
            Err(err) => {
                let Some(bytes) = self
                    .catalog
                    .fetch(wal::RecordKind::View, id.as_bytes())
                    .map_err(|e| Self::op_read_error("view", id.hex(), e))?
                else {
                    return Err(err);
                };
                Self::decode_view_bytes(&bytes)
                    .map_err(|e| Self::op_read_error("view", id.hex(), e))
            }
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
            // The disk has no file, or one that jj cannot read.
            Err(err) => {
                let Some(bytes) = self
                    .catalog
                    .fetch(wal::RecordKind::Operation, id.as_bytes())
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
    let op_catalog = catalog.clone();
    factories.add_op_store(
        jj_lib::simple_op_store::SimpleOpStore::NAME,
        Box::new(move |_settings, store_path, root_data| {
            let store =
                DemandPagedOpStore::load(store_path, root_data, op_catalog.clone(), directory);
            Ok(Box::new(store))
        }),
    );
    factories.add_index_store(
        DefaultIndexStore::NAME,
        Box::new(move |_settings, store_path| {
            let store = CheckpointIndexStore::load(store_path, catalog.clone(), directory);
            Ok(Box::new(store))
        }),
    );
    factories
}

// ─── Local files and statistics ────────────────────────────────────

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

impl Repository {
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

    pub fn storage_stats_sync(&self) -> Result<StorageStatsResponse> {
        let replay = self.boot_replay();
        let objects = self.nvme.stats();
        let segments = self.catalog.segments().stats();
        Ok(StorageStatsResponse {
            backend: self.bucket.backend_name().to_string(),
            location: self.bucket.describe(),
            checkpoint_loaded: replay.checkpoint_loaded,
            checkpoint_id: self.catalog.checkpoint_id(),
            segment_count: self.catalog.segment_count(),
            indexed_objects: self.catalog.indexed_objects(),
            replayed_entries: replay.entries,
            nvme_cache_used_bytes: objects.used_bytes + segments.used_bytes,
            nvme_cache_max_bytes: self.nvme_cache_max_bytes,
            nvme_cache_entries: objects.entries + segments.entries,
            nvme_cache_hits: objects.hits + segments.hits,
            nvme_cache_misses: segments.misses,
            nvme_cache_evictions: objects.evictions + segments.evictions,
        })
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index_store::CacheIndexStore;
    use jj_lib::backend::TreeValue;
    use jj_lib::settings::UserSettings;
    use jj_tandem_protocol::forge::{
        DiffFileStatus, FileChange, FileChangeAction, NewCommitRequest, SnapshotRequest,
        TreeEntryKind,
    };
    use jj_tandem_storage::segments::{segment_key, SegmentBuilder};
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
            let index_store = index_store.downcast_ref::<CheckpointIndexStore>().unwrap();
            let is_ours = index_store.inner.downcast_ref::<CacheIndexStore>();
            assert_eq!(is_ours.is_some(), ours);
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
        assert_eq!(compact.new_segment_ids.len(), 1);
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

        // Read a small object twice back-to-back to guarantee a cache hit.
        let _ = cold
            .read_file_sync(&third.commit_id, "src/note.txt")
            .expect("repeat note read one");
        let _ = cold
            .read_file_sync(&third.commit_id, "src/note.txt")
            .expect("repeat note read two");
        let _ = cold
            .search_sync("workspace:ws", "needle", None, false, 10)
            .expect("second search");

        // What this host writes itself is in the cache of single objects.
        for seed in 200..204 {
            cold.put_object_sync("file", &pseudo_random(16 * 1024, seed))
                .expect("upload");
        }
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
    fn segment_identity_is_verified_before_a_read() {
        let (_root, repo) = test_repo("compact-integrity");
        repo.durably_initialize().unwrap();
        let compact = repo.compact_sync(false).unwrap();
        let segment = compact.new_segment_ids[0].clone();
        let head = from_hex(&repo.read_jj_op_heads().unwrap()[0]).unwrap();
        let mut builder = SegmentBuilder::new();
        builder.insert(KIND_OPERATION, head.clone(), b"wrong bytes".to_vec());
        let (_, wrong, _) = builder.finish().unwrap();
        repo.bucket
            .put_overwrite(&segment_key(&segment), &wrong)
            .unwrap();
        assert!(repo
            .catalog
            .fetch(wal::RecordKind::Operation, &head)
            .is_err());
    }

    /// A second read does not hash the bytes again.
    #[test]
    fn a_packed_object_is_checked_by_its_first_reader() {
        let (_root, repo) = test_repo("checked-once");
        repo.durably_initialize().unwrap();
        repo.compact_sync(false).unwrap();
        let head = from_hex(&repo.read_jj_op_heads().unwrap()[0]).unwrap();
        let (kind, checks) = (wal::RecordKind::Operation, std::cell::Cell::new(0));
        let read = |is_good| {
            let check = |_: &[u8]| {
                checks.set(checks.get() + 1);
                Ok(is_good)
            };
            repo.catalog.fetch_if(kind, &head, check).unwrap()
        };

        assert_eq!(read(false), None);
        assert_eq!(read(false), None);
        let found = read(true);
        assert_eq!(
            found,
            repo.catalog.fetch_unchecked(KIND_OPERATION, &head).unwrap()
        );
        assert_eq!(read(false), found);
        assert_eq!(checks.get(), 3);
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

    /// Each file that a checkpoint names has its hash in its key.
    #[test]
    fn rejects_checkpoint_files_with_the_wrong_content() {
        let (_root, repo) = test_repo("checkpoint-identity");
        repo.durably_initialize().unwrap();
        repo.snapshot_workspace_sync(
            "ws",
            &snapshot_request(Some(0), None, vec![upsert("note", b"note")]),
            &crate::PublishAuthority::Admin,
        )
        .unwrap();
        repo.set_bookmark_sync("main", "workspace:ws", &crate::PublishAuthority::Admin)
            .unwrap();
        repo.compact_sync(true).unwrap();
        fs::remove_dir_all(repo.repo_dir.join("index").join("segments")).unwrap();
        let mut keys = repo.bucket.list_prefix("runs/").unwrap();
        keys.extend(repo.bucket.list_prefix("jj-index/").unwrap());
        assert_eq!(keys.len(), 2);
        for key in keys {
            let good = repo.bucket.get(&key).unwrap().unwrap();
            repo.catalog.install(Checkpoint::default());
            repo.bucket.put_overwrite(&key, b"wrong").unwrap();
            assert!(repo.load_new_checkpoint().is_err(), "{key}");
            assert_eq!(repo.catalog.checkpoint_id(), None);
            repo.bucket.put_overwrite(&key, &good).unwrap();
        }
        assert!(repo.load_new_checkpoint().unwrap());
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
        assert_eq!(compact.new_segment_ids.len(), 1);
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
        assert_eq!(compact.new_segment_ids.len(), 1);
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
