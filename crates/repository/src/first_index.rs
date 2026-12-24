//! The index of a repository that has none.
//!
//! A new repository gets an index before any other object, and that index names
//! only the root operation of jj. So a bucket that has objects and no index has
//! lost it, however an earlier create ended. Nothing else says which heads were
//! acknowledged, so only a disk that is not behind the bucket may put them back.

use anyhow::Result;
use jj_lib::object_id::ObjectId as _;

use super::compaction::WAL_PREFIX;
use super::{HeadsMetadata, Repository};
use jj_tandem_storage::CasError;
use jj_tandem_wal as wal;

/// The objects of the host start with `_`. In single-repository mode they are
/// beside those of the repository.
const AFTER_THE_HOST: &str = "_z";

/// The bucket has the data of a repository, and no index of its heads.
#[derive(Debug)]
pub struct LostIndex {
    bucket: String,
    /// A key that is there.
    found: String,
}

impl std::fmt::Display for LostIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the repository in {} has lost {}: the bucket has {}, and this host does not have \
             all heads; restore the missing object from an old version or a backup of the bucket",
            self.bucket,
            wal::INDEX_KEY,
            self.found
        )
    }
}

impl std::error::Error for LostIndex {}

impl Repository {
    /// The index that this host has to follow. None if this call has just
    /// written the heads of this disk into it.
    pub(super) fn open_index(&self, local: &HeadsMetadata) -> Result<Option<wal::IndexObject>> {
        loop {
            match self.reload_index()? {
                Some(index) if !self.is_unused(&index) => return Ok(Some(index)),
                Some(_) => {}
                None => match self.any_object()? {
                    None => {
                        self.write_first_index()?;
                        continue;
                    }
                    // Another host can have made the repository since the read.
                    Some(_) if self.bucket.exists(wal::INDEX_KEY)? => continue,
                    Some(found) => self.check_disk_is_not_behind(local, found)?,
                },
            }
            if self.publish_disk(local)? {
                return Ok(None);
            }
            tracing::warn!("another writer put its repository into the bucket first");
        }
    }

    /// Put the imported history of this disk into a bucket that has none.
    /// Returns false if it has one.
    pub(super) fn seed_index(&self, local: &HeadsMetadata) -> Result<bool> {
        loop {
            match self.reload_index()? {
                Some(index) if !self.is_unused(&index) => return Ok(false),
                Some(_) => return self.publish_disk(local),
                None if self.any_object()?.is_some() => return Ok(false),
                None => self.write_first_index()?,
            }
        }
    }

    /// Whether nothing was ever published here. All operations descend from the
    /// root, so any head may take its place.
    fn is_unused(&self, index: &wal::IndexObject) -> bool {
        index.version == 0 && index.op_heads == [self.root_head()]
    }

    pub(super) fn root_head(&self) -> String {
        self.repo_loader.op_store().root_operation_id().hex()
    }

    fn any_object(&self) -> Result<Option<String>> {
        self.bucket.any_key_after(AFTER_THE_HOST)
    }

    /// Another writer can be first, so the caller must read the index again.
    fn write_first_index(&self) -> Result<()> {
        let index = wal::IndexObject {
            version: 0,
            op_heads: vec![self.root_head()],
            workspace_heads: Default::default(),
        };
        let encoded = index.encode()?;
        match self.bucket.compare_and_put(wal::INDEX_KEY, &encoded, None) {
            Ok(_) | Err(CasError::Conflict) => Ok(()),
            Err(CasError::Other(error)) => Err(error.context("write the first index object")),
        }
    }

    fn publish_disk(&self, local: &HeadsMetadata) -> Result<bool> {
        self.set_local(super::publish::LocalHeads::InStep)?;
        let is_published = self.republish_local_heads(local)?;
        if is_published {
            self.clear_bootstrap_heads()?;
        }
        Ok(is_published)
    }

    /// The disk knows each operation that the bucket still names. The heads of
    /// a compaction keep their entries, so this also sees what it packed.
    fn check_disk_is_not_behind(&self, local: &HeadsMetadata, found: String) -> Result<()> {
        self.host.metrics.object_lost();
        let checkpoint = self.catalog.checkpoint();
        let is_older = |manifest: &super::checkpoint::Manifest| local.version < manifest.version;
        let entries = self.bucket.list_prefix(WAL_PREFIX)?;
        let is_unknown = |key: &&String| {
            let operation = key.trim_start_matches(WAL_PREFIX);
            !self
                .op_store_path
                .join("operations")
                .join(operation)
                .exists()
        };
        let unknown = entries.iter().find(is_unknown);
        let is_new_disk = entries.is_empty() && self.has_unretired_bootstrap_heads()?;
        if is_new_disk || unknown.is_some() || checkpoint.manifest().is_some_and(is_older) {
            return Err(anyhow::Error::new(LostIndex {
                bucket: self.bucket.describe(),
                found: unknown.cloned().unwrap_or(found),
            }));
        }
        tracing::error!(
            key = wal::INDEX_KEY,
            "the bucket has lost the index of this repository; writing the heads of this disk"
        );
        Ok(())
    }
}
