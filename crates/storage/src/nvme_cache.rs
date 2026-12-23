//! Bounded local NVMe LRU cache for immutable objects.
//!
//! File work is done without a lock, so one slow read does not stop the others.
//! The files take no more than [`book`] counts, and that is within the limit but
//! for the files that are being removed. On disk this can add one file for each
//! thread that removes files at that moment. A file that cannot be removed goes
//! on to count, and what needed its room is not cached.

mod book;

use anyhow::{Context, Result};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use self::book::{Book, Key};
use crate::metrics::CacheMetrics;

pub const NVME_CACHE_MAX_BYTES_ENV: &str = "TANDEM_NVME_CACHE_MAX_BYTES";
pub const DEFAULT_NVME_CACHE_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;

const NVME_CACHE_MAGIC: &[u8; 8] = b"TDMNVM02";
const HEADER_LEN: usize = 8 + 16;

pub fn max_bytes_from_env() -> u64 {
    match std::env::var(NVME_CACHE_MAX_BYTES_ENV) {
        Ok(raw) => match raw.trim().parse::<u64>() {
            Ok(value) => value,
            Err(err) => {
                tracing::warn!(
                    variable = NVME_CACHE_MAX_BYTES_ENV,
                    value = %raw,
                    error = %err,
                    default = DEFAULT_NVME_CACHE_MAX_BYTES,
                    "invalid NVMe cache max bytes; using default"
                );
                DEFAULT_NVME_CACHE_MAX_BYTES
            }
        },
        Err(std::env::VarError::NotPresent) => DEFAULT_NVME_CACHE_MAX_BYTES,
        Err(err) => {
            tracing::warn!(
                variable = NVME_CACHE_MAX_BYTES_ENV,
                error = %err,
                default = DEFAULT_NVME_CACHE_MAX_BYTES,
                "unreadable NVMe cache max bytes; using default"
            );
            DEFAULT_NVME_CACHE_MAX_BYTES
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NvmeCacheStats {
    pub max_bytes: u64,
    pub used_bytes: u64,
    pub entries: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
}

pub struct NvmeCache {
    root: PathBuf,
    max_bytes: u64,
    /// Never held during file work.
    book: Mutex<Book>,
    hits: AtomicU64,
    misses: AtomicU64,
    evictions: AtomicU64,
    metrics: CacheMetrics,
}

fn checksum(kind: u8, id: &[u8], data: &[u8]) -> [u8; 16] {
    use blake2::Digest as _;
    let mut hasher = blake2::Blake2b512::new();
    hasher.update([kind]);
    hasher.update((id.len() as u64).to_le_bytes());
    hasher.update(id);
    hasher.update(data);
    let digest = hasher.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    out
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut out, "{byte:02x}").expect("writing to a String cannot fail");
    }
    out
}

fn hex_decode(hex: &str) -> Option<Vec<u8>> {
    if hex.is_empty() || hex.len() % 2 != 0 {
        return None;
    }
    let bytes = hex.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let nibble = |byte: u8| -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            _ => None,
        }
    };
    for pair in bytes.chunks_exact(2) {
        out.push((nibble(pair[0])? << 4) | nibble(pair[1])?);
    }
    Some(out)
}

fn path_for(root: &Path, kind: u8, id: &[u8]) -> PathBuf {
    let hex = hex_encode(id);
    let (shard, name) = if hex.len() > 2 {
        (&hex[..2], &hex[2..])
    } else {
        (hex.as_str(), "blob")
    };
    root.join(kind.to_string()).join(shard).join(name)
}

fn validate_file<'a>(kind: u8, id: &[u8], bytes: &'a [u8]) -> Option<&'a [u8]> {
    if bytes.len() < HEADER_LEN {
        return None;
    }
    if &bytes[..8] != NVME_CACHE_MAGIC {
        return None;
    }
    let payload = &bytes[HEADER_LEN..];
    let checksum = checksum(kind, id, payload);
    if checksum.as_slice() != &bytes[8..HEADER_LEN] {
        return None;
    }
    Some(payload)
}

impl NvmeCache {
    /// `metrics` also counts hits, misses, and evictions for the whole host.
    pub fn open(root: impl Into<PathBuf>, max_bytes: u64, metrics: CacheMetrics) -> Result<Self> {
        let root = root.into();
        fs::create_dir_all(&root)
            .with_context(|| format!("create NVMe cache directory {}", root.display()))?;

        let mut found: Vec<(PathBuf, Key, u64, SystemTime)> = Vec::new();
        let kind_dirs = match fs::read_dir(&root) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Self::finish_open(root, max_bytes, Vec::new(), metrics)
            }
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("read NVMe cache directory {}", root.display()))
            }
        };
        for kind_entry in kind_dirs {
            let Ok(kind_entry) = kind_entry else { continue };
            let kind_path = kind_entry.path();
            if !kind_entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let kind_name = kind_entry.file_name().to_string_lossy().into_owned();
            let Ok(kind) = kind_name.parse::<u8>() else {
                continue;
            };
            let shard_dirs = match fs::read_dir(&kind_path) {
                Ok(entries) => entries,
                Err(_) => continue,
            };
            for shard_entry in shard_dirs {
                let Ok(shard_entry) = shard_entry else {
                    continue;
                };
                let shard_path = shard_entry.path();
                if !shard_entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    continue;
                }
                let shard_name = shard_entry.file_name().to_string_lossy().into_owned();
                let files = match fs::read_dir(&shard_path) {
                    Ok(entries) => entries,
                    Err(_) => continue,
                };
                for file_entry in files {
                    let Ok(file_entry) = file_entry else { continue };
                    let path = file_entry.path();
                    let file_name = file_entry.file_name().to_string_lossy().into_owned();
                    if !file_entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                        continue;
                    }
                    if file_name.contains(".tmp-") {
                        let _ = fs::remove_file(&path);
                        continue;
                    }
                    let hex = if file_name == "blob" && shard_name.len() <= 2 {
                        shard_name.clone()
                    } else {
                        format!("{shard_name}{file_name}")
                    };
                    let Some(id) = hex_decode(&hex) else {
                        let _ = fs::remove_file(&path);
                        continue;
                    };
                    if path_for(&root, kind, &id) != path {
                        let _ = fs::remove_file(&path);
                        continue;
                    }
                    let bytes = match fs::read(&path) {
                        Ok(bytes) => bytes,
                        Err(_) => {
                            let _ = fs::remove_file(&path);
                            continue;
                        }
                    };
                    if validate_file(kind, &id, &bytes).is_none() {
                        let _ = fs::remove_file(&path);
                        continue;
                    }
                    let modified = file_entry
                        .metadata()
                        .ok()
                        .and_then(|meta| meta.modified().ok())
                        .unwrap_or(SystemTime::UNIX_EPOCH);
                    let size = bytes.len() as u64;
                    found.push((path, (kind, id), size, modified));
                }
            }
        }

        found.sort_by(|a, b| a.3.cmp(&b.3).then_with(|| a.1.cmp(&b.1)));
        Self::finish_open(root, max_bytes, found, metrics)
    }

    fn finish_open(
        root: PathBuf,
        max_bytes: u64,
        found: Vec<(PathBuf, Key, u64, SystemTime)>,
        metrics: CacheMetrics,
    ) -> Result<Self> {
        let mut book = Book::new(max_bytes);
        for (_path, key, size, _modified) in found {
            book.found(key, size);
        }
        let victims = book.shrink();
        let cache = Self {
            root,
            max_bytes,
            book: Mutex::new(book),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            metrics,
        };
        for victim in &victims {
            cache.evict(cache.busy(victim));
        }
        Ok(cache)
    }

    fn book(&self) -> MutexGuard<'_, Book> {
        self.book.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Local disk in use.
    pub fn used_bytes(&self) -> u64 {
        self.book().used_bytes()
    }

    pub fn get(&self, kind: u8, id: &[u8]) -> Option<Vec<u8>> {
        let payload = self.read(kind, id);
        let (count, metric) = match &payload {
            Some(_) => (&self.hits, &self.metrics.hits),
            None => (&self.misses, &self.metrics.misses),
        };
        count.fetch_add(1, Ordering::Relaxed);
        metric.inc();
        payload
    }

    fn read(&self, kind: u8, id: &[u8]) -> Option<Vec<u8>> {
        let key = (kind, id.to_vec());
        let edition = self.book().find(&key)?;
        // An eviction can remove the file now, and a put can write it again. An
        // id has only one content, so whatever passes the check is right.
        if let Ok(mut bytes) = fs::read(path_for(&self.root, kind, id)) {
            if validate_file(kind, id, &bytes).is_some() {
                bytes.drain(..HEADER_LEN);
                return Some(bytes);
            }
        }
        let is_mine = self.book().reject(&key, edition);
        if is_mine {
            self.remove(self.busy(&key));
        }
        None
    }

    pub fn put(&self, kind: u8, id: &[u8], data: &[u8]) {
        if id.is_empty() {
            return;
        }
        let key = (kind, id.to_vec());
        let size = (HEADER_LEN + data.len()) as u64;
        let Some(victims) = self.book().begin_write(&key, size) else {
            return;
        };
        let writing = self.busy(&key);
        let victims: Vec<_> = victims.iter().map(|key| self.busy(key)).collect();
        if !victims.into_iter().all(|victim| self.evict(victim)) {
            return;
        }
        let path = path_for(&self.root, kind, id);
        let written = write_file(&path, kind, id, data);
        writing.finish(written.is_ok());
        if let Err(err) = &written {
            tracing::warn!(
                path = %path.display(),
                error = %format!("{err:#}"),
                "failed to write NVMe cache file"
            );
        }
    }

    /// The book said that the caller has to work on the file of `key`.
    fn busy<'a>(&'a self, key: &'a Key) -> Busy<'a> {
        Busy {
            cache: self,
            key,
            ok: false,
        }
    }

    fn evict(&self, victim: Busy) -> bool {
        let is_gone = self.remove(victim);
        if is_gone {
            self.evictions.fetch_add(1, Ordering::Relaxed);
            self.metrics.evictions.inc();
        }
        is_gone
    }

    /// Remove a file that the book gave up. `false` if it is still there.
    fn remove(&self, file: Busy) -> bool {
        let path = path_for(&self.root, file.key.0, &file.key.1);
        let error = match fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Some(error),
            _ => None,
        };
        file.finish(error.is_none());
        if let Some(error) = &error {
            tracing::warn!(
                path = %path.display(),
                %error,
                "failed to remove NVMe cache file"
            );
        }
        error.is_none()
    }

    pub fn stats(&self) -> NvmeCacheStats {
        let book = self.book();
        NvmeCacheStats {
            max_bytes: self.max_bytes,
            used_bytes: book.used_bytes(),
            entries: book.entries(),
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
        }
    }
}

/// Work on the file of a key. It failed if nobody says how it ended, so that
/// neither an early return nor a panic leaves the key busy.
struct Busy<'a> {
    cache: &'a NvmeCache,
    key: &'a Key,
    ok: bool,
}

impl Busy<'_> {
    fn finish(mut self, ok: bool) {
        self.ok = ok;
    }
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.cache.book().finish(self.key, self.ok);
    }
}

/// A reader sees the whole file or none.
fn write_file(path: &Path, kind: u8, id: &[u8], data: &[u8]) -> Result<()> {
    let mut encoded = Vec::with_capacity(HEADER_LEN + data.len());
    encoded.extend_from_slice(NVME_CACHE_MAGIC);
    encoded.extend_from_slice(&checksum(kind, id, data));
    encoded.extend_from_slice(data);

    let parent = path.parent().context("a cache file has a directory")?;
    let file_name = path.file_name().context("a cache file has a name")?;
    fs::create_dir_all(parent).context("create the shard directory")?;
    static NEXT_TMP: AtomicU64 = AtomicU64::new(0);
    let serial = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(
        "{}.tmp-{}-{serial}",
        file_name.to_string_lossy(),
        std::process::id()
    ));
    let written = fs::write(&tmp, &encoded).and_then(|()| fs::rename(&tmp, path));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written.context("write the file")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoded_size(data_len: usize) -> u64 {
        (HEADER_LEN + data_len) as u64
    }

    #[test]
    fn caches_of_one_host_share_their_counters() {
        let host = CacheMetrics::default();
        for _ in 0..2 {
            let tmp = tempfile::tempdir().unwrap();
            let cache = NvmeCache::open(tmp.path(), encoded_size(100), host.clone()).unwrap();
            assert!(cache.get(1, b"a").is_none());
            cache.put(1, b"a", &[b'a'; 100]);
            assert!(cache.get(1, b"a").is_some());
            cache.put(1, b"b", &[b'b'; 100]);
            std::fs::remove_file(path_for(tmp.path(), 1, b"b")).unwrap();
            assert!(cache.get(1, b"b").is_none(), "the file is gone");
        }
        assert_eq!(host.hits.get(), 2);
        assert_eq!(host.misses.get(), 4);
        assert_eq!(host.evictions.get(), 2);
    }

    /// A pipe stands for a file on a slow disk: the read lasts until somebody
    /// writes into it.
    #[cfg(unix)]
    #[test]
    fn a_slow_read_does_not_stop_other_work() {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        use std::sync::mpsc;
        use std::time::Duration;

        let tmp = tempfile::tempdir().unwrap();
        let limit = encoded_size(100) * 2;
        let cache = NvmeCache::open(tmp.path(), limit, CacheMetrics::default()).unwrap();
        cache.put(1, b"slow", &[b's'; 100]);
        let path = path_for(tmp.path(), 1, b"slow");
        let bytes = fs::read(&path).unwrap();
        fs::remove_file(&path).unwrap();
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `name` is a C string that lives until the call returns.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);

        std::thread::scope(|scope| {
            let slow = scope.spawn(|| cache.get(1, b"slow"));
            // Opens only when the reader is there. Do not block on that: a cache
            // that reads no file must fail this test, not hang it.
            let mut open = fs::OpenOptions::new();
            open.write(true).custom_flags(libc::O_NONBLOCK);
            let mut pipe = loop {
                match open.open(&path) {
                    Ok(pipe) => break pipe,
                    Err(err) => assert_eq!(err.raw_os_error(), Some(libc::ENXIO)),
                }
                assert!(!slow.is_finished(), "nobody reads the file");
                std::thread::yield_now();
            };
            let (done, finished) = mpsc::channel();
            let cache = &cache;
            scope.spawn(move || {
                cache.put(1, b"other", &[b'o'; 100]);
                let other = cache.get(1, b"other");
                // This one evicts the file that is being read.
                cache.put(1, b"third", &[b't'; 100]);
                let _ = done.send((other, cache.used_bytes()));
            });
            let others = finished.recv_timeout(Duration::from_secs(20));
            std::io::Write::write_all(&mut pipe, &bytes).unwrap();
            drop(pipe);
            assert_eq!(slow.join().unwrap().unwrap(), [b's'; 100]);
            let (other, used) = others.expect("the other work waited for the slow read");
            assert_eq!(other.unwrap(), [b'o'; 100]);
            assert_eq!(used, limit);
        });
        assert!(!path.exists(), "a read of the pipe would never end");
        assert!(cache.get(1, b"slow").is_none());
    }

    #[test]
    fn threads_get_the_right_bytes_and_leave_no_unknown_file() {
        const IDS: u8 = 40;
        let data = |id: u8| vec![id; 50 + 7 * usize::from(id)];
        let tmp = tempfile::tempdir().unwrap();
        let limit = 3000;
        let cache = NvmeCache::open(tmp.path(), limit, CacheMetrics::default()).unwrap();
        std::thread::scope(|scope| {
            for thread in 0..8u32 {
                let cache = &cache;
                scope.spawn(move || {
                    let mut random = 0x9e37_79b9 + thread;
                    for _ in 0..2000 {
                        random ^= random << 13;
                        random ^= random >> 17;
                        random ^= random << 5;
                        let id = (random >> 8) as u8 % IDS;
                        match cache.get(1, &[id, id]) {
                            Some(bytes) => assert_eq!(bytes, data(id)),
                            None => cache.put(1, &[id, id], &data(id)),
                        }
                        // Each of the others can be removing files.
                        assert!(cache.used_bytes() <= limit + 8 * encoded_size(323));
                    }
                });
            }
        });
        let stats = cache.stats();
        assert!(stats.evictions > 0 && stats.hits > 0);
        assert!(stats.used_bytes <= limit);
        let shards = fs::read_dir(tmp.path().join("1")).unwrap();
        let files: Vec<u64> = shards
            .flat_map(|shard| fs::read_dir(shard.unwrap().path()).unwrap())
            .map(|file| file.unwrap().metadata().unwrap().len())
            .collect();
        assert_eq!(files.len(), stats.entries);
        assert_eq!(files.iter().sum::<u64>(), stats.used_bytes);
    }

    /// The directory lets nobody remove a file, but it takes a new one: the
    /// file is a directory with something in it.
    #[test]
    fn a_file_that_cannot_be_removed_goes_on_to_count() {
        let tmp = tempfile::tempdir().unwrap();
        let limit = encoded_size(1) * 2;
        let cache = NvmeCache::open(tmp.path(), limit, CacheMetrics::default()).unwrap();
        cache.put(1, b"a", b"a");
        cache.put(1, b"b", b"b");
        let stuck = path_for(tmp.path(), 1, b"a");
        fs::remove_file(&stuck).unwrap();
        fs::create_dir_all(stuck.join("in the way")).unwrap();

        cache.put(1, b"c", b"c");
        assert!(!path_for(tmp.path(), 1, b"c").exists());
        let stats = cache.stats();
        assert_eq!((stats.used_bytes, stats.evictions), (limit, 0));
        // It does not stop the cache: the next write takes the place of another.
        cache.put(1, b"c", b"c");
        assert_eq!(cache.get(1, b"c").unwrap(), b"c");
        assert!(cache.get(1, b"b").is_none());
        let stats = cache.stats();
        assert_eq!((stats.used_bytes, stats.evictions), (limit, 1));
    }

    #[test]
    fn a_failed_or_interrupted_write_can_be_repeated() {
        let tmp = tempfile::tempdir().unwrap();
        let limit = encoded_size(1);
        let cache = NvmeCache::open(tmp.path(), limit, CacheMetrics::default()).unwrap();
        let obstacle = tmp.path().join("1");
        fs::write(&obstacle, []).unwrap();
        cache.put(1, b"a", b"x");
        assert_eq!(cache.used_bytes(), 0);

        let key = (1, b"a".to_vec());
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            assert_eq!(cache.book().begin_write(&key, limit), Some(vec![]));
            let _writing = cache.busy(&key);
            panic!("in the middle of a write");
        }));
        assert!(panic.is_err());
        assert_eq!(cache.used_bytes(), 0);

        fs::remove_file(obstacle).unwrap();
        cache.put(1, b"a", b"x");
        assert_eq!(cache.get(1, b"a").unwrap(), b"x");
    }

    #[test]
    fn strict_max_bytes_bound_enforced_and_evicts_lru() {
        let tmp = tempfile::tempdir().unwrap();
        let max_bytes = encoded_size(100) * 2;
        let cache = NvmeCache::open(tmp.path(), max_bytes, CacheMetrics::default()).unwrap();
        cache.put(1, b"obj-a", &vec![b'a'; 100]);
        cache.put(1, b"obj-b", &vec![b'b'; 100]);
        let stats = cache.stats();
        assert_eq!(stats.used_bytes, max_bytes);
        assert_eq!(stats.entries, 2);
        assert_eq!(stats.evictions, 0);

        cache.put(1, b"obj-c", &vec![b'c'; 100]);
        let stats = cache.stats();
        assert!(stats.used_bytes <= max_bytes);
        assert_eq!(stats.used_bytes, max_bytes);
        assert_eq!(stats.entries, 2);
        assert_eq!(stats.evictions, 1);
        assert!(cache.get(1, b"obj-a").is_none());
        assert!(cache.get(1, b"obj-b").is_some());
        assert!(cache.get(1, b"obj-c").is_some());

        // Entries larger than the whole capacity are rejected without evicting.
        cache.put(1, b"too-big", &vec![b'x'; 1000]);
        let stats = cache.stats();
        assert_eq!(stats.entries, 2);
        assert_eq!(stats.used_bytes, max_bytes);
        assert!(cache.get(1, b"too-big").is_none());

        // A zero-sized cap stores nothing.
        let zero = NvmeCache::open(tmp.path().join("zero"), 0, CacheMetrics::default()).unwrap();
        zero.put(1, b"obj", b"data");
        assert_eq!(zero.stats().entries, 0);
        assert_eq!(zero.stats().used_bytes, 0);
        assert!(zero.get(1, b"obj").is_none());
    }

    #[test]
    fn get_promotes_entry_to_mru() {
        let tmp = tempfile::tempdir().unwrap();
        let max_bytes = encoded_size(64) * 2;
        let cache = NvmeCache::open(tmp.path(), max_bytes, CacheMetrics::default()).unwrap();
        cache.put(1, b"old-entry", &vec![b'a'; 64]);
        cache.put(1, b"newer-entry", &vec![b'b'; 64]);
        assert_eq!(cache.get(1, b"old-entry").unwrap(), vec![b'a'; 64]);

        cache.put(1, b"third-entry", &vec![b'c'; 64]);
        assert_eq!(cache.stats().used_bytes, max_bytes);
        assert_eq!(cache.stats().entries, 2);
        assert!(cache.get(1, b"old-entry").is_some());
        assert!(
            cache.get(1, b"newer-entry").is_none(),
            "the untouched entry must be evicted instead of the recently read one"
        );
        assert!(cache.get(1, b"third-entry").is_some());
        assert!(cache.stats().hits >= 2);
    }

    #[test]
    fn misdirected_cache_files_are_misses_even_with_valid_payload_checksums() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = NvmeCache::open(tmp.path(), 1024, CacheMetrics::default()).unwrap();
        cache.put(1, b"a", b"first");
        cache.put(1, b"b", b"other");
        fs::copy(path_for(tmp.path(), 1, b"a"), path_for(tmp.path(), 1, b"b")).unwrap();
        assert_eq!(cache.get(1, b"b"), None);
        assert_eq!(cache.get(1, b"a").unwrap(), b"first");
        drop(cache);
        fs::copy(path_for(tmp.path(), 1, b"a"), path_for(tmp.path(), 1, b"b")).unwrap();
        assert_eq!(
            NvmeCache::open(tmp.path(), 1024, CacheMetrics::default())
                .unwrap()
                .stats()
                .entries,
            1
        );
    }

    #[test]
    fn corrupt_entry_self_heals_and_frees_accounting() {
        let tmp = tempfile::tempdir().unwrap();
        let max_bytes = encoded_size(64) * 3;
        let cache = NvmeCache::open(tmp.path(), max_bytes, CacheMetrics::default()).unwrap();
        let data = vec![b'z'; 64];
        cache.put(7, b"object-id", &data);
        let before = cache.stats();
        assert_eq!(before.entries, 1);
        assert_eq!(before.used_bytes, encoded_size(64));

        let path = path_for(tmp.path(), 7, b"object-id");
        assert!(path.exists());
        let mut bytes = fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        fs::write(&path, &bytes).unwrap();

        assert!(cache.get(7, b"object-id").is_none());
        let stats = cache.stats();
        assert_eq!(stats.entries, 0);
        assert_eq!(stats.used_bytes, 0);
        assert_eq!(stats.misses, 1);
        assert!(!path.exists(), "corrupt cache file must be removed");

        // Repeated get is a clean miss.
        assert!(cache.get(7, b"object-id").is_none());
        assert_eq!(cache.stats().misses, 2);
        assert_eq!(cache.stats().used_bytes, 0);

        // A missing file behind a live map entry also self-heals.
        cache.put(7, b"second-id", &data);
        let second_path = path_for(tmp.path(), 7, b"second-id");
        fs::remove_file(&second_path).unwrap();
        assert!(cache.get(7, b"second-id").is_none());
        assert_eq!(cache.stats().entries, 0);
        assert_eq!(cache.stats().used_bytes, 0);

        // A bad magic header is also rejected and pruned.
        cache.put(7, b"third-id", &data);
        let third_path = path_for(tmp.path(), 7, b"third-id");
        fs::write(&third_path, b"NOTMAGIC-and-other-stuff").unwrap();
        assert!(cache.get(7, b"third-id").is_none());
        assert!(!third_path.exists());
        assert_eq!(cache.stats().entries, 0);
        assert_eq!(cache.stats().used_bytes, 0);
    }

    #[test]
    fn persists_and_evicts_to_smaller_limit_on_reopen() {
        let tmp = tempfile::tempdir().unwrap();
        let large_limit = encoded_size(100) * 10;
        let cache = NvmeCache::open(tmp.path(), large_limit, CacheMetrics::default()).unwrap();
        for (prefix, byte) in [
            (b"obj-a".as_slice(), b'a'),
            (b"obj-b", b'b'),
            (b"obj-c", b'c'),
        ] {
            cache.put(2, prefix, &vec![byte; 100]);
        }
        let stats = cache.stats();
        assert_eq!(stats.entries, 3);
        assert_eq!(stats.used_bytes, encoded_size(100) * 3);
        drop(cache);

        let smaller_limit = encoded_size(100) + 10;
        let host = CacheMetrics::default();
        let reopened = NvmeCache::open(tmp.path(), smaller_limit, host.clone()).unwrap();
        assert_eq!(host.evictions.get(), 2, "the host sees startup evictions");
        let stats = reopened.stats();
        assert_eq!(stats.max_bytes, smaller_limit);
        assert_eq!(stats.entries, 1);
        assert_eq!(stats.used_bytes, encoded_size(100));
        assert!(stats.used_bytes <= smaller_limit);
        assert!(stats.evictions >= 2);

        let mut found = 0;
        for (id, byte) in [
            (b"obj-a".as_slice(), b'a'),
            (b"obj-b", b'b'),
            (b"obj-c", b'c'),
        ] {
            match reopened.get(2, id) {
                Some(payload) => {
                    assert_eq!(payload, vec![byte; 100]);
                    found += 1;
                }
                None => {}
            }
        }
        assert_eq!(found, 1, "exactly one entry must survive the smaller cap");

        // Only one cache file should remain on disk.
        let mut files = 0;
        for kind_dir in fs::read_dir(tmp.path()).unwrap() {
            let kind_dir = kind_dir.unwrap();
            if !kind_dir.file_type().unwrap().is_dir() {
                continue;
            }
            for shard_dir in fs::read_dir(kind_dir.path()).unwrap() {
                let shard_dir = shard_dir.unwrap();
                if !shard_dir.file_type().unwrap().is_dir() {
                    continue;
                }
                files += fs::read_dir(shard_dir.path()).unwrap().count();
            }
        }
        assert_eq!(files, 1);
    }
}
