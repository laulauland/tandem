//! The one rule for stored objects: a replay of the record gives the object
//! back under its own id.
//!
//! Everything that writes a record, trusts one or replays one asks
//! [`Repository::check_record`]. So a publish cannot acknowledge what a later
//! start refuses, and the presence of an id alone proves nothing.

use anyhow::{Context as _, Result};
use jj_lib::backend::{BackendError, Commit, CommitId};
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::OperationId;
use jj_tandem_jj::git_object::{self, Kind};
use jj_tandem_jj::{ids, proto_convert, protos};
use jj_tandem_protocol::hex::to_hex;
use jj_tandem_wal::{RecordKind, WalRecord};
use prost::Message as _;
use std::collections::HashSet;
use std::sync::Arc;

use super::bucket::{commit_parents, commits_parents_first, object_kind_for_record};
use super::closure::ObjectKey;
use super::storage_v2::{catalog_kind, local_git_object, write_bytes_overwrite};
use super::{InvalidRequest, MissingObject, NotFound, Repository};

const TREES_AND_COMMITS: [RecordKind; 2] = [RecordKind::Tree, RecordKind::Commit];
const CONTENTS_AND_METADATA: [RecordKind; 4] = [
    RecordKind::File,
    RecordKind::Symlink,
    RecordKind::View,
    RecordKind::Operation,
];

/// What a replay makes from a record.
pub(super) enum Replay {
    /// The Git object, operation or view with this id.
    Object(Vec<u8>),
    /// The commit that jj writes from this.
    Commit(Commit),
}

pub(super) fn replay_of(kind: RecordKind, data: &[u8]) -> Result<Replay> {
    let object = |kind, contents| {
        let id = git_object::id(kind, contents)?;
        Ok(Replay::Object(id.as_bytes().to_vec()))
    };
    match kind {
        RecordKind::File => object(Kind::Blob, data),
        RecordKind::Symlink => {
            std::str::from_utf8(data).context("the target of a symlink is not UTF-8")?;
            object(Kind::Blob, data)
        }
        RecordKind::Tree => {
            if let Some(raw) = git_object::raw_contents(Kind::Tree, data) {
                git_object::check_raw_tree(raw)?;
                return object(Kind::Tree, raw);
            }
            let tree = protos::simple_store::Tree::decode(data).context("decode a tree")?;
            Ok(Replay::Object(ids::git_tree(&tree)?.to_bytes()))
        }
        RecordKind::Commit => {
            if let Some(raw) = git_object::raw_contents(Kind::Commit, data) {
                git_object::check_raw_commit(raw)?;
                return object(Kind::Commit, raw);
            }
            let commit = protos::simple_store::Commit::decode(data).context("decode a commit")?;
            proto_convert::validate_git_commit(&commit)?;
            Ok(Replay::Commit(proto_convert::commit_from_proto(commit)))
        }
        RecordKind::View => Ok(Replay::Object(ids::view_with_id(data)?.0)),
        RecordKind::Operation => Ok(Replay::Object(ids::operation_with_id(data)?.0)),
    }
}

/// Whether this can be what jj reads in a Git object that nobody can write back
/// from it, because of an old file mode or a signature. Which object that was,
/// the bytes do not say.
pub(super) fn is_as_read(kind: RecordKind, data: &[u8]) -> bool {
    match kind {
        RecordKind::Tree => protos::simple_store::Tree::decode(data).is_ok_and(|tree| {
            // The empty tree does come back under its id.
            !tree.entries.is_empty() && proto_convert::validate_git_tree(&tree).is_ok()
        }),
        RecordKind::Commit => protos::simple_store::Commit::decode(data)
            .is_ok_and(|commit| proto_convert::validate_commit(&commit).is_ok()),
        _ => false,
    }
}

/// The parents that Git has to have before jj can read the commit of this record.
/// jj reads a commit that it wrote itself without them.
pub(super) fn git_parents(record: &WalRecord) -> Result<Vec<ObjectKey>> {
    if git_object::raw_contents(Kind::Commit, &record.data).is_none() {
        return Ok(Vec::new());
    }
    let parents = commit_parents(record)?.into_iter();
    Ok(parents.map(|id| (RecordKind::Commit, id)).collect())
}

/// Whether nobody has an object any more. All that can still be done is to go
/// on without it; any other error can be gone at the next attempt.
pub(super) fn is_loss(error: &anyhow::Error) -> bool {
    error.is::<MissingObject>() || error.is::<InvalidRequest>()
}

/// jj needs the first side of a conflicted commit to write it.
pub(super) fn commit_write_error(error: BackendError) -> anyhow::Error {
    let what = "write a commit";
    named_by_jj(&error).unwrap_or_else(|| anyhow::Error::new(error).context(what))
}

/// The object that jj did not find. It can be another one than the one that was
/// asked for.
fn named_by_jj(error: &BackendError) -> Option<anyhow::Error> {
    let BackendError::ObjectNotFound {
        object_type, hash, ..
    } = error
    else {
        return None;
    };
    let kind = match object_type.as_str() {
        "tree" => "tree",
        _ => "commit",
    };
    let id = hash.clone();
    Some(MissingObject { kind, id }.into())
}

impl Repository {
    /// Refuse a record that a replay would not store under its id.
    pub(super) fn check_record(&self, record: &WalRecord) -> Result<()> {
        let invalid = |reason: String| anyhow::Error::new(InvalidRequest(reason));
        let id = match replay_of(record.kind, &record.data) {
            Ok(Replay::Object(id)) => id,
            Ok(Replay::Commit(commit)) => {
                pollster::block_on(self.demand_paged()?.id_when_written(&commit))
                    .map_err(commit_write_error)?
                    .ok_or_else(|| invalid("jj cannot write this commit".to_string()))?
                    .to_bytes()
            }
            Err(error) => return Err(invalid(format!("{error:#}"))),
        };
        if id != record.id {
            return Err(invalid(format!("it would come back as {}", to_hex(&id))));
        }
        Ok(())
    }

    /// Store the object of a record, or fail as `check_record` does.
    pub(super) fn replay_record(&self, record: &WalRecord) -> Result<()> {
        self.check_record(record)?;
        let kind = object_kind_for_record(record.kind).context("not an object")?;
        self.write_object_sync(kind, &record.data)?;
        Ok(())
    }

    /// The objects of the checkpoint that do not replay from their segment.
    /// v0.5.0 packed the trees and commits of an import as jj reads them, under
    /// the id of the original. An old checkpoint does not list them, so this
    /// reads its segments once.
    pub(super) fn lossy_objects(&self) -> Result<Arc<HashSet<ObjectKey>>> {
        self.catalog.checkpoint().lossy_or_find(|| {
            let started = std::time::Instant::now();
            let mut checked = 0_usize;
            let mut lossy = HashSet::new();
            self.catalog.visit(&TREES_AND_COMMITS, |record| {
                checked += 1;
                if !self.replays(&record)? {
                    lossy.insert((record.kind, record.id));
                }
                Ok(())
            })?;
            tracing::info!(
                checked,
                lossy = lossy.len(),
                millis = started.elapsed().as_millis() as u64,
                "checked the trees and commits of an old checkpoint"
            );
            Ok(lossy)
        })
    }

    /// The files, symlinks, views and operations of the checkpoint with contents
    /// that do not give their id. v0.5.0 packed the views and operations of the
    /// disk without a check. This brings the good ones to the disk, because the
    /// first compaction needs them all.
    pub(super) fn damaged_objects(&self) -> Result<HashSet<ObjectKey>> {
        let mut damaged = HashSet::new();
        self.catalog.visit(&CONTENTS_AND_METADATA, |record| {
            if !self.replays(&record)? {
                damaged.insert((record.kind, record.id));
            } else if self.metadata_path(record.kind, &record.id).is_some() {
                self.store_metadata(&record)?;
            }
            Ok(())
        })?;
        Ok(damaged)
    }

    /// Where the disk has a view or an operation.
    fn metadata_path(&self, kind: RecordKind, id: &[u8]) -> Option<std::path::PathBuf> {
        let directory = match kind {
            RecordKind::View => "views",
            RecordKind::Operation => "operations",
            _ => return None,
        };
        Some(self.op_store_path.join(directory).join(to_hex(id)))
    }

    /// The view or operation on the disk, or `None` if there is none that gives
    /// this id.
    pub(super) fn local_metadata(&self, (kind, id): &ObjectKey) -> Result<Option<WalRecord>> {
        let path = self.metadata_path(*kind, id).context("not metadata")?;
        let data = match std::fs::read(&path) {
            Ok(data) => data,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("read {}", path.display()));
            }
        };
        let (kind, id) = (*kind, id.clone());
        let record = WalRecord { kind, id, data };
        if self.replays(&record)? {
            return Ok(Some(record));
        }
        tracing::warn!(file = %path.display(), "the local copy is damaged");
        Ok(None)
    }

    /// Have a checked view or operation on the disk, also in the place of a
    /// damaged file.
    pub(super) fn store_metadata(&self, record: &WalRecord) -> Result<()> {
        let key = (record.kind, record.id.clone());
        if self.local_metadata(&key)?.is_none() {
            let path = self.metadata_path(record.kind, &record.id);
            write_bytes_overwrite(&path.context("not metadata")?, &record.data)?;
        }
        Ok(())
    }

    /// `operation` or its view, from the disk, a segment or the entry of the
    /// operation, or `None` if none of them has a record that gives this id. The
    /// disk has a good copy afterwards.
    pub(super) fn metadata_record(
        &self,
        key: &ObjectKey,
        operation: &OperationId,
    ) -> Result<Option<WalRecord>> {
        if let Some(record) = self.local_metadata(key)? {
            return Ok(Some(record));
        }
        let (kind, id) = key;
        let sound = |data: Vec<u8>| -> Result<Option<WalRecord>> {
            let (kind, id) = key.clone();
            let record = WalRecord { kind, id, data };
            Ok(self.replays(&record)?.then_some(record))
        };
        let packed = self.catalog.fetch_unchecked(catalog_kind(*kind), id)?;
        let mut found = packed.map(sound).transpose()?.flatten();
        if found.is_none() {
            if let Some(Ok(entry)) = self.unchecked_entry(operation)? {
                let mut records = entry.records.into_iter();
                let record = records.find(|record| (record.kind, &record.id) == (*kind, id));
                found = record
                    .map(|record| sound(record.data))
                    .transpose()?
                    .flatten();
            }
        }
        if let Some(record) = &found {
            self.store_metadata(record)?;
        }
        Ok(found)
    }

    /// Have the object of a record on the disk. Returns whether it was not
    /// there, or damaged, and now is.
    pub(super) fn restore_copy(&self, record: &WalRecord) -> Result<bool> {
        let key = (record.kind, record.id.clone());
        // A segment can have a good copy of an object that is damaged here.
        let is_good = || -> Result<bool> {
            Ok(!self.has_damaged_copy(&record.id) && self.usable_record(&key)?.is_some())
        };
        if is_good()? || !self.replays(record)? {
            return Ok(false);
        }
        // Git does not write an object again that it seems to have.
        if let Some(file) = self.local_file(&record.id).filter(|file| file.exists()) {
            std::fs::remove_file(&file)
                .with_context(|| format!("remove the damaged {}", file.display()))?;
        }
        self.replay_record(record)?;
        is_good()
    }

    fn replays(&self, record: &WalRecord) -> Result<bool> {
        match self.check_record(record) {
            Ok(()) => Ok(true),
            Err(error) if is_loss(&error) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// The `lossy` objects that somebody can still give a record that replays and
    /// `fits`: trees first, and parents before children. A commit that came from
    /// Git counts only with its parents, because jj cannot read it without them;
    /// the lossy record it can read.
    pub(super) fn repairable(
        &self,
        lossy: &HashSet<ObjectKey>,
        fits: impl Fn(&WalRecord) -> bool,
    ) -> Result<Vec<ObjectKey>> {
        let mut repairable = Vec::new();
        let mut commits = Vec::new();
        for key in lossy {
            match self.usable_record(key)? {
                Some(record) if !fits(&record) => {}
                Some(record) if key.0 == RecordKind::Commit => commits.push(record),
                Some(_) => repairable.push(key.clone()),
                None => {}
            }
        }
        // A repeated publish has to fill its entries in the same way.
        repairable.sort_by(|a, b| a.1.cmp(&b.1));
        let mut taken = HashSet::new();
        for record in commits_parents_first(&commits)? {
            let mut parents = git_parents(record)?.into_iter();
            if parents.all(|parent| taken.contains(&parent) || !lossy.contains(&parent)) {
                let key = (record.kind, record.id.clone());
                taken.insert(key.clone());
                repairable.push(key);
            }
        }
        Ok(repairable)
    }

    /// `record` if it replays, or else another record of its object that does.
    pub(super) fn usable_form(&self, record: WalRecord) -> Result<Option<WalRecord>> {
        if self.replays(&record)? {
            return Ok(Some(record));
        }
        if object_kind_for_record(record.kind).is_none() {
            // `metadata_record` finds the copies of views and operations.
            return Ok(None);
        }
        self.usable_record(&(record.kind, record.id))
    }

    /// The object as [`Self::read_record`] gives it, or `None` if nobody has it
    /// any more in a form that replays.
    pub(super) fn usable_record(&self, key: &ObjectKey) -> Result<Option<WalRecord>> {
        match self.read_record(key) {
            Err(error) if is_loss(&error) => Ok(None),
            result => result,
        }
    }

    /// One object from the local store or the segments, in the form that WAL
    /// entries, shards and segments hold: jj's own form if that replays, or
    /// else the raw Git bytes. `None` if there is no copy.
    pub(super) fn read_record(&self, key: &ObjectKey) -> Result<Option<WalRecord>> {
        self.read_checked(key)
            .map_err(|error| self.unusable(key, error))
    }

    fn read_checked(&self, (kind, id): &ObjectKey) -> Result<Option<WalRecord>> {
        let name = object_kind_for_record(*kind).context("not an object")?;
        let data = match self.get_object_sync(name, id) {
            Ok(data) => data,
            Err(error) if error.is::<NotFound>() => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut record = WalRecord {
            kind: *kind,
            id: id.clone(),
            data,
        };
        let refused = match self.check_record(&record) {
            Ok(()) => return Ok(Some(record)),
            Err(error) if is_loss(&error) => error,
            Err(error) => return Err(error),
        };
        // Git accepts more than jj's form keeps: old file modes, other headers,
        // signatures, unusual time zones.
        let kind = match kind {
            RecordKind::Tree => Kind::Tree,
            RecordKind::Commit => Kind::Commit,
            _ => return Err(refused),
        };
        let Some(raw) = local_git_object(self.git_backend()?, kind, id) else {
            return Err(refused);
        };
        record.data = git_object::raw_record(kind, &raw);
        self.check_record(&record)?;
        Ok(Some(record))
    }

    /// Say which object cannot be stored, and how to get rid of a bad copy.
    fn unusable(&self, (kind, id): &ObjectKey, error: anyhow::Error) -> anyhow::Error {
        let error = if self.has_damaged_copy(id) {
            InvalidRequest(format!("{error:#}")).into()
        } else {
            error
        };
        let repair = match self.local_file(id) {
            Some(file) if file.exists() => format!(
                ". Its local copy is {}. If this error stays, delete that file: the server then \
                 takes the object from the bucket, or a client uploads it again",
                file.display()
            ),
            _ => String::new(),
        };
        error.context(format!("cannot store {kind:?} {}{repair}", to_hex(id)))
    }

    /// Where the local Git repository keeps an object that is in no pack.
    fn local_file(&self, id: &[u8]) -> Option<std::path::PathBuf> {
        let hex = to_hex(id);
        let objects = self.git_backend().ok()?.git_repo_path().join("objects");
        Some(objects.join(hex.get(..2)?).join(hex.get(2..)?))
    }

    /// Whether the disk gives back a file for this object that does not hold
    /// it, as after a power failure. That is a loss; a disk that cannot be read
    /// is not.
    pub(super) fn has_damaged_copy(&self, id: &[u8]) -> bool {
        let is_readable = self
            .local_file(id)
            .is_some_and(|file| std::fs::read(file).is_ok());
        is_readable && !self.has_sound_copy(id).unwrap_or(false)
    }

    pub(super) fn has_sound_copy(&self, id: &[u8]) -> Result<bool> {
        let git = self.git_backend()?.git_repo();
        let object = git.find_object(gix_hash::ObjectId::try_from(id)?)?;
        Ok(git_object::id(object.kind, &object.data)?.as_bytes() == id)
    }

    /// Why the object is not there: its damaged copy, or nothing at all.
    pub(super) fn why_missing(&self, key: &ObjectKey) -> anyhow::Error {
        if let Err(error) = self.read_record(key) {
            return error;
        }
        // jj reads a commit that came from Git only with its Git parents.
        let read = match key.0 {
            RecordKind::Commit => self.store.get_commit(&CommitId::new(key.1.clone())).err(),
            _ => None,
        };
        let named = read.as_ref().and_then(named_by_jj);
        named.unwrap_or_else(|| missing(key))
    }

    /// Fail unless each of `refused`, objects with a record that does not
    /// replay, can be read from somewhere else.
    pub(super) fn find_elsewhere(&self, refused: &[ObjectKey]) -> Result<()> {
        for key in refused {
            if self.is_packed(key) {
                continue;
            }
            match self.read_record(key) {
                Ok(Some(_)) => {}
                Ok(None) => return Err(missing(key)),
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

pub(super) fn missing((kind, id): &ObjectKey) -> anyhow::Error {
    anyhow::Error::new(MissingObject {
        kind: match kind {
            RecordKind::File => "file",
            RecordKind::Symlink => "symlink",
            RecordKind::Tree => "tree",
            RecordKind::Commit => "commit",
            RecordKind::View => "view",
            RecordKind::Operation => "operation",
        },
        id: to_hex(id),
    })
}
