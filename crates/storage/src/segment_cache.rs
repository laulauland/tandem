//! Reads single objects of the segments in the bucket, and downloads each
//! segment once.
//!
//! A segment never changes, and its own index says where each object is. So the
//! local copy is the segment itself, and an object is one short read of it.
//!
//! No wrong bytes: the hash of the whole contents must give the ID when a
//! segment arrives, and again when a file is opened later, because nobody syncs
//! these files. Each object also has a checksum in the index, for a file that
//! changes after that. A copy that fails goes away and is downloaded again.
//!
//! None of these say that the segment was right when somebody wrote it. The
//! caller knows what an object ID means, so it checks each [`Packed`] object
//! once, and that is remembered while the index of the segment is open.

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::FileExt as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::SystemTime;

use anyhow::{anyhow, ensure, Context, Result};

use crate::metrics::CacheMetrics;
use crate::nvme_cache::NVME_CACHE_MAX_BYTES_ENV;
use crate::segments::{segment_key, SegmentIndex, SegmentReader};
use crate::{BucketUnavailable, ObjectStore};

mod book;

use book::Book;

/// The objects that the open indexes name: 20 full segments, in about 100 MB.
/// The newest index stays open whatever its size. Above the limit, a read can
/// have to read and hash a whole segment file.
const MAX_OPEN_ENTRIES: usize = 1_000_000;
/// Each one has a whole segment in memory.
const MAX_DOWNLOADS: usize = 8;
/// Each one has a whole segment in memory. They do not wait for the downloads,
/// because those can take long.
const MAX_FILE_READS: usize = 8;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SegmentCacheStats {
    pub max_bytes: u64,
    pub used_bytes: u64,
    pub entries: usize,
    /// Reads that needed no download.
    pub hits: u64,
    /// Downloads.
    pub misses: u64,
    pub evictions: u64,
}

pub struct SegmentCache {
    bucket: Arc<dyn ObjectStore>,
    root: PathBuf,
    max_bytes: u64,
    /// Held for a deletion, but never for a read or a write of a file.
    book: Mutex<Book<Slot>>,
    downloads: Gate,
    file_reads: Gate,
    /// Reads that needed no download.
    hits: AtomicU64,
    /// Downloads.
    misses: AtomicU64,
    evictions: AtomicU64,
    metrics: CacheMetrics,
}

/// Those who come while a segment loads wait here for the result.
type Slot = Arc<OnceLock<Result<Arc<OpenSegment>, LoadError>>>;

struct OpenSegment {
    index: SegmentIndex,
    contents: Contents,
}

enum Contents {
    File(PathBuf),
    /// The disk has no room for it, or refused it.
    Memory(Vec<u8>),
}

impl OpenSegment {
    fn read(self: Arc<Self>, kind: u8, id: &[u8]) -> Result<Option<Packed>> {
        let Some(position) = self.index.position(kind, id) else {
            return Ok(None);
        };
        let entry = self.index.at(position);
        let data = match &self.contents {
            Contents::Memory(bytes) => entry.read_from(bytes)?,
            // A file that stays open would cost each repository many descriptors.
            Contents::File(path) => {
                let mut compressed = vec![0; entry.compressed_len()];
                File::open(path)?.read_exact_at(&mut compressed, entry.offset())?;
                entry.decode(&compressed)?
            }
        };
        Ok(Some(Packed {
            data,
            segment: self,
            position,
        }))
    }
}

/// An object as its segment has it.
pub struct Packed {
    data: Vec<u8>,
    segment: Arc<OpenSegment>,
    position: usize,
}

impl Packed {
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    pub fn into_data(self) -> Vec<u8> {
        self.data
    }

    /// Whether a reader of the open segment has called [`Self::set_checked`].
    pub fn is_checked(&self) -> bool {
        self.segment.index.at(self.position).is_checked()
    }

    /// Say that the data is the object that its ID names.
    pub fn set_checked(&self) {
        self.segment.index.at(self.position).set_checked();
    }
}

/// An error that all who wait can have.
#[derive(Clone)]
struct LoadError {
    message: String,
    is_bucket_away: bool,
}

impl From<anyhow::Error> for LoadError {
    fn from(error: anyhow::Error) -> Self {
        Self {
            message: format!("{error:#}"),
            is_bucket_away: error.is::<BucketUnavailable>(),
        }
    }
}

impl From<LoadError> for anyhow::Error {
    fn from(error: LoadError) -> Self {
        match error.is_bucket_away {
            true => anyhow!(error.message).context(BucketUnavailable),
            false => anyhow!(error.message),
        }
    }
}

impl SegmentCache {
    /// `metrics` also counts hits, misses, and evictions for the whole host.
    pub fn open(
        bucket: Arc<dyn ObjectStore>,
        root: impl Into<PathBuf>,
        max_bytes: u64,
        metrics: CacheMetrics,
    ) -> Result<Self> {
        let root = root.into();
        let files = scan(&root).with_context(|| format!("open {}", root.display()))?;
        let cache = Self {
            bucket,
            root,
            max_bytes,
            book: Mutex::new(Book::new(max_bytes, MAX_OPEN_ENTRIES, files)),
            downloads: Gate::new(MAX_DOWNLOADS),
            file_reads: Gate::new(MAX_FILE_READS),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            metrics,
        };
        // The limit can be smaller than it was.
        let gone = cache.book().shrink();
        cache.evict(&gone);
        Ok(cache)
    }

    /// A caller found bytes in a segment that are not the object they are for.
    pub fn object_lost(&self) {
        self.metrics.lost_objects.inc();
    }

    /// The contents of an object, or `None` if the segment does not have it.
    /// Nobody may have checked that they are the object that the ID names.
    pub fn get(&self, segment: &str, kind: u8, id: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(self.read(segment, kind, id)?.map(Packed::into_data))
    }

    /// The object, or `None` if the segment does not have it.
    pub fn read(&self, segment: &str, kind: u8, id: &[u8]) -> Result<Option<Packed>> {
        // The first copy can be damaged, or make room for another segment
        // between the lookup and the read.
        let mut has_downloaded = false;
        for _ in 0..2 {
            let (slot, open) = self.open_segment(segment, &mut has_downloaded)?;
            match open.read(kind, id) {
                Ok(found) => {
                    if !has_downloaded {
                        self.hits.fetch_add(1, Ordering::Relaxed);
                        self.metrics.hits.inc();
                    }
                    return Ok(found);
                }
                Err(error) => self.discard(segment, &slot, &error),
            }
        }
        let _permit = self.downloads.enter();
        let (bytes, index) = self.download(segment)?.into_parts();
        let contents = Contents::Memory(bytes);
        Arc::new(OpenSegment { index, contents }).read(kind, id)
    }

    /// Those who only wait for the download of another reader do not set
    /// `has_downloaded`.
    fn open_segment(
        &self,
        id: &str,
        has_downloaded: &mut bool,
    ) -> Result<(Slot, Arc<OpenSegment>)> {
        let slot = self.book().slot(id, Slot::default);
        let loaded = slot.get_or_init(|| {
            let open = match self.read_file(id) {
                Some(open) => open,
                None => {
                    *has_downloaded = true;
                    let _permit = self.downloads.enter();
                    let segment = self.download(id)?;
                    self.keep(id, segment)
                }
            };
            self.book().opened(id, open.index.len());
            Ok(Arc::new(open))
        });
        match loaded {
            Ok(open) => Ok((slot.clone(), open.clone())),
            Err(error) => {
                // The next reader tries again.
                let is_same = |other: &Slot| Arc::ptr_eq(other, &slot);
                self.book().discard(id, is_same);
                Err(error.clone().into())
            }
        }
    }

    fn download(&self, id: &str) -> Result<SegmentReader> {
        self.misses.fetch_add(1, Ordering::Relaxed);
        self.metrics.misses.inc();
        let key = segment_key(id);
        let bytes = self
            .bucket
            .get(&key)
            .with_context(|| format!("read segment {key}"))?;
        let segment = bytes
            .ok_or_else(|| anyhow!("segment {key} is missing from the bucket"))
            .and_then(|bytes| check(id, bytes).with_context(|| format!("open segment {key}")))
            .inspect_err(|_| {
                self.metrics.lost_objects.inc();
            })?;
        if self.book().is_first_return(id) {
            tracing::warn!(
                segment = id,
                max_bytes = self.max_bytes,
                variable = NVME_CACHE_MAX_BYTES_ENV,
                "the packed data in use does not fit in the segment cache, which has half of the \
                 limit, so segments are downloaded again; a higher limit prevents this"
            );
        }
        Ok(segment)
    }

    /// The file of an earlier download, if it is still good.
    fn read_file(&self, id: &str) -> Option<OpenSegment> {
        if !self.book().has_file(id) {
            return None;
        }
        let _permit = self.file_reads.enter();
        let path = self.path(id);
        let segment = fs::read(&path).map_err(anyhow::Error::from);
        match segment.and_then(|bytes| check(id, bytes)) {
            Ok(segment) => Some(OpenSegment {
                index: segment.into_parts().1,
                contents: Contents::File(path),
            }),
            Err(error) => {
                warn_damaged(id, &error);
                let mut book = self.book();
                remove(&path);
                book.lose_file(id);
                None
            }
        }
    }

    /// Write a downloaded segment to the disk. If that is not possible, it stays
    /// in memory until the next one like it.
    fn keep(&self, id: &str, segment: SegmentReader) -> OpenSegment {
        let (bytes, index) = segment.into_parts();
        let contents = match self.write_file(id, &bytes) {
            Ok(Some(path)) => Contents::File(path),
            Ok(None) => Contents::Memory(bytes),
            Err(error) => {
                tracing::warn!(segment = id, %error, "cannot keep a segment on the local disk");
                self.book().lose_file(id);
                Contents::Memory(bytes)
            }
        };
        OpenSegment { index, contents }
    }

    /// `None` if the limit has no room for it.
    fn write_file(&self, id: &str, bytes: &[u8]) -> io::Result<Option<PathBuf>> {
        {
            let mut book = self.book();
            let Some(gone) = book.make_room(id, bytes.len() as u64) else {
                return Ok(None);
            };
            self.evict(&gone);
        }
        let path = self.path(id);
        let scratch = self.root.join(format!("{id}.new"));
        // Tests and operators delete caches while a server runs.
        fs::create_dir_all(&self.root)?;
        let written = fs::write(&scratch, bytes).and_then(|()| fs::rename(&scratch, &path));
        if written.is_err() {
            remove(&scratch);
        }
        written.map(|()| Some(path))
    }

    /// The caller has the lock of the book, so nobody writes these files again
    /// before they are gone.
    fn evict(&self, gone: &[String]) {
        for id in gone {
            remove(&self.path(id));
            self.evictions.fetch_add(1, Ordering::Relaxed);
            self.metrics.evictions.inc();
        }
    }

    fn discard(&self, id: &str, slot: &Slot, error: &anyhow::Error) {
        let mut book = self.book();
        if book.discard(id, |other| Arc::ptr_eq(other, slot)) {
            warn_damaged(id, error);
            remove(&self.path(id));
        }
    }

    /// Local disk in use.
    pub fn used_bytes(&self) -> u64 {
        self.book().file_bytes()
    }

    pub fn stats(&self) -> SegmentCacheStats {
        let book = self.book();
        SegmentCacheStats {
            max_bytes: self.max_bytes,
            used_bytes: book.file_bytes(),
            entries: book.files(),
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
        }
    }

    fn book(&self) -> MutexGuard<'_, Book<Slot>> {
        self.book.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn path(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}{SUFFIX}"))
    }
}

const SUFFIX: &str = ".seg";

fn check(id: &str, bytes: Vec<u8>) -> Result<SegmentReader> {
    let segment = SegmentReader::open(bytes)?;
    ensure!(segment.segment_id() == id, "the contents have another ID");
    Ok(segment)
}

fn warn_damaged(id: &str, error: &anyhow::Error) {
    let error = format!("{error:#}");
    tracing::warn!(segment = id, %error, "the local copy of a segment is damaged");
}

fn remove(path: &std::path::Path) {
    if let Err(error) = fs::remove_file(path) {
        if error.kind() != io::ErrorKind::NotFound {
            tracing::warn!(file = %path.display(), %error, "cannot delete a cached segment");
        }
    }
}

/// The segments of an earlier process, the oldest first. What is not one goes.
fn scan(root: &std::path::Path) -> io::Result<Vec<(String, u64)>> {
    fs::create_dir_all(root)?;
    let mut found: Vec<(SystemTime, String, u64)> = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        match name.strip_suffix(SUFFIX) {
            Some(id) => {
                let metadata = entry.metadata()?;
                found.push((metadata.modified()?, id.to_owned(), metadata.len()));
            }
            None => remove(&entry.path()),
        }
    }
    found.sort();
    Ok(found.into_iter().map(|(_, id, len)| (id, len)).collect())
}

/// Lets only some in at a time.
struct Gate {
    free: Mutex<usize>,
    left: Condvar,
}

struct Permit<'a>(&'a Gate);

impl Gate {
    fn new(free: usize) -> Self {
        Self {
            free: Mutex::new(free),
            left: Condvar::new(),
        }
    }

    fn enter(&self) -> Permit<'_> {
        let free = self.free.lock().unwrap_or_else(PoisonError::into_inner);
        let free = self.left.wait_while(free, |free| *free == 0);
        *free.unwrap_or_else(PoisonError::into_inner) -= 1;
        Permit(self)
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        *self.0.free.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        self.0.left.notify_one();
    }
}

#[cfg(test)]
mod tests;
