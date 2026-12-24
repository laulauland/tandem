//! What the segments hold, as the manifest in the bucket says it.
//!
//! The manifest is the checkpoint: it names immutable runs, which say where each
//! object is, and immutable files of jj's commit index. A new checkpoint repeats
//! the names that stay, so it costs what is new. In memory a [`Checkpoint`] never
//! changes either; the catalog replaces one with the next.
//!
//! Up to v0.5.0 the manifest named one file with everything in it. That form is
//! read here into one run that is in no bucket, and the next compaction writes it
//! in the new form.

use anyhow::{anyhow, bail, ensure, Context as _, Result};
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::OperationId;
use jj_tandem_jj::ids::{self, is_root_operation_hex};
use jj_tandem_storage::runs::{encode_run, run_key, Location, Run};
use jj_tandem_storage::segments::blake2b_256_hex;
use jj_tandem_wal::{self as wal, RecordKind};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::{Arc, Mutex};

use super::bucket::is_metadata;
use super::closure::ObjectKey;
use super::shared_index::{IndexFiles, SharedIndex};
use super::storage_v2::{
    catalog_kind, checkpoint_key, CheckpointPayload, StorageManifest, KIND_COMMIT, KIND_OPERATION,
    KIND_TREE, KIND_VIEW, MANIFEST_KEY,
};
use super::{from_hex, to_hex, write_bytes_if_missing, Repository};

const FORMAT: u32 = 3;

/// The checkpoint as it is stored under [`MANIFEST_KEY`].
///
/// It must never get a `checkpoint_id`: v0.5.0 needs that field, so without it
/// that release refuses to open the repository, before it changes anything.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    /// The index that the checkpoint was made from.
    pub version: u64,
    pub op_heads: Vec<String>,
    pub workspace_heads: BTreeMap<String, String>,
    /// How many objects the runs have together.
    pub objects: usize,
    /// The ids of the runs, the newest first.
    pub runs: Vec<String>,
    /// jj's index of all commits of the checkpoint. A repository without a
    /// commit has none.
    pub index: Option<IndexFiles>,
    /// Keys that the checkpoints before this one needed. The next compaction
    /// deletes them, so a host that still opens an old checkpoint finds them for
    /// as long as this one is the newest.
    pub retired: Vec<String>,
}

impl Manifest {
    pub fn new(index: wal::IndexObject) -> Self {
        Self {
            format: FORMAT,
            version: index.version,
            op_heads: index.op_heads,
            workspace_heads: index.workspace_heads,
            objects: 0,
            runs: Vec::new(),
            index: None,
            retired: Vec::new(),
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        serde_json::to_vec_pretty(self).context("encode storage manifest")
    }

    /// The index that the checkpoint was made from.
    pub fn cut(&self) -> wal::IndexObject {
        wal::IndexObject {
            version: self.version,
            op_heads: self.op_heads.clone(),
            workspace_heads: self.workspace_heads.clone(),
        }
    }
}

/// The two forms of a manifest that a bucket can have.
#[derive(Debug)]
pub(super) enum StoredManifest {
    Current(Manifest),
    Legacy(StorageManifest),
}

impl StoredManifest {
    pub(super) fn decode(bytes: &[u8]) -> Result<Self> {
        #[derive(Deserialize)]
        struct Header {
            format: Option<u32>,
        }

        let header: Header = serde_json::from_slice(bytes).context("decode storage manifest")?;
        match header.format {
            None => StorageManifest::decode(bytes).map(Self::Legacy),
            Some(FORMAT) => serde_json::from_slice(bytes)
                .context("decode storage manifest")
                .map(Self::Current),
            Some(other) => bail!(
                "this release cannot read the storage manifest of format {other}; a newer \
                 release wrote it"
            ),
        }
    }

    /// The id of the checkpoint that `bytes`, the stored form of this, stands for.
    pub(super) fn id(&self, bytes: &[u8]) -> String {
        match self {
            Self::Current(_) => blake2b_256_hex(bytes),
            Self::Legacy(manifest) => manifest.checkpoint_id.clone(),
        }
    }

    pub(super) fn op_heads(&self) -> &[String] {
        match self {
            Self::Current(manifest) => &manifest.op_heads,
            Self::Legacy(manifest) => &manifest.checkpoint_op_heads,
        }
    }
}

/// What only a checkpoint of an old release has.
#[derive(Debug)]
struct Legacy {
    /// Where the bucket has it.
    key: String,
    /// Whether it says which of its objects are complete.
    knows_completeness: bool,
    /// Its segments, also those that its runs do not name.
    segments: BTreeSet<String>,
}

/// An installed checkpoint, or the empty one of a bucket that has none.
#[derive(Default)]
pub struct Checkpoint {
    id: Option<String>,
    manifest: Option<Manifest>,
    runs: Vec<Arc<Run>>,
    legacy: Option<Legacy>,
    /// The objects with a lossy record. `None`: not known yet.
    lossy: Mutex<Option<Arc<HashSet<ObjectKey>>>>,
    pub(super) shared_index: Option<SharedIndex>,
}

impl Checkpoint {
    pub(super) fn new(
        id: String,
        manifest: Manifest,
        runs: Vec<Arc<Run>>,
        shared_index: Option<SharedIndex>,
    ) -> Self {
        Self {
            id: Some(id),
            manifest: Some(manifest),
            runs,
            legacy: None,
            lossy: Mutex::default(),
            shared_index,
        }
    }

    /// Read what an old release wrote into the form of today.
    fn from_payload(
        manifest: &StorageManifest,
        payload: &CheckpointPayload,
        shared_index: Option<SharedIndex>,
    ) -> Result<Self> {
        let decode = |keys: &Option<Vec<_>>| keys.as_deref().map(decode_keys).transpose();
        let incomplete =
            decode(&payload.incomplete).context("decode the incomplete objects of a checkpoint")?;
        let lossy = decode(&payload.lossy).context("decode the lossy objects of a checkpoint")?;
        let mut objects = BTreeMap::new();
        for object in &payload.object_index {
            let id = from_hex(&object.id_hex)
                .with_context(|| format!("decode checkpoint object id {}", object.id_hex))?;
            let is_in = |keys: &Option<HashSet<ObjectKey>>, unknown: bool| {
                object_key(object.kind, &id)
                    .is_some_and(|key| keys.as_ref().map_or(unknown, |keys| keys.contains(&key)))
            };
            let location = Location {
                segment: object.segment_id.clone(),
                incomplete: is_in(&incomplete, true),
                lossy: is_in(&lossy, false),
            };
            objects.insert((object.kind, id), location);
        }
        let run = Run::open(encode_run(&objects)?)?;
        let segments = match &manifest.live_segments[..] {
            [] => &payload.segments,
            live => live,
        };
        let index = wal::IndexObject {
            version: payload.version,
            op_heads: payload.op_heads.clone(),
            workspace_heads: payload.workspace_heads.clone(),
        };
        Ok(Self {
            id: Some(manifest.checkpoint_id.clone()),
            manifest: Some(Manifest {
                objects: run.len(),
                ..Manifest::new(index)
            }),
            runs: vec![Arc::new(run)],
            legacy: Some(Legacy {
                key: checkpoint_key(&manifest.checkpoint_id),
                knows_completeness: incomplete.is_some(),
                segments: segments.iter().cloned().collect(),
            }),
            lossy: Mutex::new(lossy.map(Arc::new)),
            shared_index,
        })
    }

    pub fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    pub fn manifest(&self) -> Option<&Manifest> {
        self.manifest.as_ref()
    }

    pub(super) fn runs(&self) -> &[Arc<Run>] {
        &self.runs
    }

    /// Where the bucket has this checkpoint if an old release wrote it.
    pub(super) fn legacy_key(&self) -> Option<&str> {
        self.legacy.as_ref().map(|legacy| &legacy.key[..])
    }

    /// Whether it says which of its objects are complete.
    pub fn knows_completeness(&self) -> bool {
        self.legacy
            .as_ref()
            .is_none_or(|old| old.knows_completeness)
    }

    pub fn segments(&self) -> BTreeSet<&str> {
        let named = self.runs.iter().flat_map(|run| run.segments());
        let old = self.legacy.iter().flat_map(|legacy| &legacy.segments);
        named.chain(old).map(|segment| &segment[..]).collect()
    }

    pub fn find(&self, kind: u8, id: &[u8]) -> Option<Location<&str>> {
        self.runs.iter().find_map(|run| run.get(kind, id))
    }

    /// Whether a compaction packed this operation and all that its entry has.
    pub(super) fn covers(&self, operation: &[u8]) -> bool {
        self.find(KIND_OPERATION, operation)
            .is_some_and(|location| !location.lossy)
    }

    /// The operations in the segments that [`Self::covers`] denies.
    pub(super) fn unfinished_operations(&self) -> impl Iterator<Item = OperationId> + '_ {
        let listed = self.runs.iter().flat_map(|run| run.lossy());
        listed
            .filter(|(kind, id)| *kind == KIND_OPERATION && !self.covers(id))
            .map(|(_, id)| OperationId::new(id.clone()))
    }

    /// Whether the segments hold this object with all that it names.
    pub(super) fn is_complete(&self, key: &ObjectKey) -> bool {
        self.find(catalog_kind(key.0), &key.1)
            .is_some_and(|location| !location.incomplete)
    }

    /// Each object once, in no order.
    pub(super) fn objects(&self) -> impl Iterator<Item = (u8, &[u8], Location<&str>)> {
        self.runs.iter().enumerate().flat_map(move |(age, run)| {
            run.iter().filter(move |(kind, id, _)| {
                let newer = &self.runs[..age];
                !newer.iter().any(|run| run.get(*kind, id).is_some())
            })
        })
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
        let lossy = Arc::new(match &self.legacy {
            Some(_) => find()?,
            None => self.listed_lossy(),
        });
        *slot = Some(lossy.clone());
        Ok(lossy)
    }

    fn listed_lossy(&self) -> HashSet<ObjectKey> {
        let listed = self.runs.iter().flat_map(|run| run.lossy());
        listed
            .filter(|(kind, id)| self.find(*kind, id).is_some_and(|location| location.lossy))
            .filter_map(|(kind, id)| object_key(*kind, id))
            .collect()
    }
}

/// The key of an object that can name others.
pub(super) fn object_key(kind: u8, id: &[u8]) -> Option<ObjectKey> {
    let kind = match kind {
        KIND_TREE => RecordKind::Tree,
        KIND_COMMIT => RecordKind::Commit,
        _ => return None,
    };
    Some((kind, id.to_vec()))
}

fn decode_keys(keys: &[(u8, String)]) -> Result<HashSet<ObjectKey>> {
    let key = |(kind, id): &(u8, String)| {
        object_key(*kind, &from_hex(id)?)
            .with_context(|| format!("a checkpoint cannot list an object of kind {kind}"))
    };
    keys.iter().map(key).collect()
}

impl Repository {
    /// Serve from the checkpoint that the bucket names now. Returns whether that
    /// is another one than before.
    pub(super) fn load_new_checkpoint(&self) -> Result<bool> {
        let _installing = self.lock_checkpoint()?;
        let read = || {
            self.bucket
                .get(MANIFEST_KEY)
                .context("read the storage manifest")
        };
        let mut stored = read()?;
        loop {
            let Some(bytes) = stored else {
                return Ok(false);
            };
            let error = match self.load_checkpoint(&bytes) {
                Ok(is_new) => return Ok(is_new),
                Err(error) => error,
            };
            // Two compactions later, the files of a checkpoint are gone.
            stored = read()?;
            if stored.as_ref() == Some(&bytes) {
                return Err(error);
            }
            tracing::info!(
                error = format!("{error:#}"),
                "the checkpoint was replaced while it was read; reading the next one"
            );
        }
    }

    /// Whoever installs a checkpoint holds this lock from its read or write of
    /// the manifest on, so the catalog never goes back to an older one.
    pub(super) fn lock_checkpoint(&self) -> Result<std::sync::MutexGuard<'_, ()>> {
        self.checkpoint_lock
            .lock()
            .map_err(|e| anyhow!("checkpoint lock: {e}"))
    }

    fn load_checkpoint(&self, bytes: &[u8]) -> Result<bool> {
        let current = self.catalog.checkpoint();
        let manifest = StoredManifest::decode(bytes)?;
        let id = manifest.id(bytes);
        if current.id() == Some(&id) {
            return Ok(false);
        }
        let checkpoint = match manifest {
            StoredManifest::Current(manifest) => self.read_checkpoint(id, manifest, &current)?,
            StoredManifest::Legacy(manifest) => self.read_legacy_checkpoint(&manifest)?,
        };
        self.catalog.install(checkpoint);
        Ok(true)
    }

    /// Read the files that `current` does not have.
    fn read_checkpoint(
        &self,
        id: String,
        manifest: Manifest,
        current: &Checkpoint,
    ) -> Result<Checkpoint> {
        let mut runs = Vec::new();
        for run_id in &manifest.runs {
            let run = match current.runs.iter().find(|run| run.id() == run_id) {
                Some(run) => run.clone(),
                None => Arc::new(self.read_run(run_id)?),
            };
            runs.push(run);
        }
        let mut checkpoint = Checkpoint::new(id, manifest, runs, None);
        let manifest = checkpoint
            .manifest()
            .context("a checkpoint has a manifest")?;
        for head in &manifest.op_heads {
            self.store_checkpoint_head(head, &checkpoint)
                .with_context(|| format!("read checkpoint operation {head}"))?;
        }
        checkpoint.shared_index = match (&manifest.index, manifest.op_heads.first()) {
            (Some(files), Some(head)) => self.fetch_shared_index(files, head)?,
            _ => None,
        };
        Ok(checkpoint)
    }

    fn read_run(&self, id: &str) -> Result<Run> {
        let key = run_key(id);
        let bytes = self
            .bucket
            .get(&key)
            .with_context(|| format!("read run {key}"))?
            .with_context(|| format!("run {key} is missing from the bucket"))?;
        let run = Run::open(bytes).with_context(|| format!("open run {key}"))?;
        ensure!(run.id() == id, "run content does not match {key}");
        Ok(run)
    }

    /// Have the operation and the view of a head on the disk, where every request
    /// needs them. The WAL entry of a head stays in the bucket, and it is smaller
    /// than the segment.
    fn store_checkpoint_head(&self, hex: &str, checkpoint: &Checkpoint) -> Result<()> {
        if is_root_operation_hex(hex) {
            return Ok(());
        }
        if let Some(record) = self.local_metadata(&(RecordKind::Operation, from_hex(hex)?))? {
            let (_, operation) = ids::operation_with_id(&record.data)?;
            let view = (RecordKind::View, operation.view_id.to_bytes());
            if self.local_metadata(&view)?.is_some() {
                return Ok(());
            }
        }
        let records = match self.read_wal_entry(&wal::wal_key(hex), hex)? {
            Some(entry) => {
                let mut records = entry.records;
                records.retain(|record| is_metadata(record.kind));
                records
            }
            None => self.checkpoint_head_records(hex, checkpoint)?,
        };
        for record in records {
            self.store_metadata(&record)?;
        }
        Ok(())
    }

    fn checkpoint_head_records(
        &self,
        hex: &str,
        checkpoint: &Checkpoint,
    ) -> Result<Vec<wal::WalRecord>> {
        let read = |kind: RecordKind, id: &[u8]| {
            let location = checkpoint.find(catalog_kind(kind), id);
            let location = location.with_context(|| format!("no segment has {}", to_hex(id)))?;
            let segment = location.segment;
            let data = self.catalog.fetch_from(segment, catalog_kind(kind), id)?;
            Ok::<_, anyhow::Error>(wal::WalRecord {
                kind,
                id: id.to_vec(),
                data: data.with_context(|| format!("a segment has lost {}", to_hex(id)))?,
            })
        };
        let operation = read(RecordKind::Operation, &from_hex(hex)?)?;
        let (id, contents) = ids::operation_with_id(&operation.data)?;
        ensure!(id == operation.id, "the segment has another operation");
        let view = read(RecordKind::View, contents.view_id.as_bytes())?;
        let (id, _) = ids::view_with_id(&view.data)?;
        ensure!(id == view.id, "the segment has another view");
        Ok(vec![view, operation])
    }

    fn read_legacy_checkpoint(&self, manifest: &StorageManifest) -> Result<Checkpoint> {
        let key = checkpoint_key(&manifest.checkpoint_id);
        let compressed = self
            .bucket
            .get(&key)
            .with_context(|| format!("read checkpoint {key}"))?
            .with_context(|| format!("checkpoint {key} is missing from the bucket"))?;
        ensure!(
            blake2b_256_hex(&compressed) == manifest.checkpoint_id,
            "checkpoint content does not match {key}"
        );
        let json = zstd::stream::decode_all(compressed.as_slice())
            .context("decompress checkpoint payload")?;
        let payload: CheckpointPayload =
            serde_json::from_slice(&json).context("decode checkpoint payload")?;
        for (kind, hex_id, bytes) in &payload.head_ops_and_views {
            let id = from_hex(hex_id)
                .with_context(|| format!("decode checkpoint record id {hex_id}"))?;
            ensure!(
                to_hex(&id) == *hex_id,
                "checkpoint record id is not canonical lowercase hex: {hex_id}"
            );
            let directory = match *kind {
                KIND_OPERATION => "operations",
                KIND_VIEW => "views",
                other => bail!("unknown checkpoint record kind {other}"),
            };
            let path = self.op_store_path.join(directory).join(hex_id);
            write_bytes_if_missing(&path, bytes)?;
        }
        let shared_index = self.unpack_legacy_index(&payload)?;
        Checkpoint::from_payload(manifest, &payload, shared_index)
    }
}
