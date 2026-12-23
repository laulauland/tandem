//! Bounded local NVMe LRU cache for immutable objects.

use anyhow::{Context, Result};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::SystemTime;

use crate::metrics::CacheMetrics;

pub const NVME_CACHE_MAX_BYTES_ENV: &str = "TANDEM_NVME_CACHE_MAX_BYTES";
pub const DEFAULT_NVME_CACHE_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;

const NVME_CACHE_MAGIC: &[u8; 8] = b"TDMNVM02";
const HEADER_LEN: usize = 8 + 16;

type Key = (u8, Vec<u8>);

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

#[derive(Debug, Clone, Copy)]
struct CacheEntry {
    last_used: u64,
    file_size: u64,
}

#[derive(Default)]
struct Inner {
    entries: HashMap<Key, CacheEntry>,
    access_seq: u64,
    hits: u64,
    misses: u64,
    evictions: u64,
}

pub struct NvmeCache {
    root: PathBuf,
    max_bytes: u64,
    inner: Mutex<Inner>,
    /// Changes only under the lock of `inner`. It is outside, because that lock
    /// is held during file reads and a scrape must not wait for a disk.
    used_bytes: AtomicU64,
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
        let mut inner = Inner::default();
        let mut used_bytes = 0;
        for (path, key, size, _modified) in found {
            if inner.entries.contains_key(&key) {
                let _ = fs::remove_file(&path);
                continue;
            }
            inner.access_seq += 1;
            inner.entries.insert(
                key,
                CacheEntry {
                    last_used: inner.access_seq,
                    file_size: size,
                },
            );
            used_bytes += size;
        }
        let cache = Self {
            root,
            max_bytes,
            inner: Mutex::new(inner),
            used_bytes: AtomicU64::new(used_bytes),
            metrics,
        };
        {
            let mut guard = cache.lock_inner();
            cache.evict_lru_excluding(&mut guard, None);
        }
        Ok(cache)
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Local disk in use. It never waits for a cache operation.
    pub fn used_bytes(&self) -> u64 {
        self.used_bytes.load(Ordering::Relaxed)
    }

    pub fn get(&self, kind: u8, id: &[u8]) -> Option<Vec<u8>> {
        let key = (kind, id.to_vec());
        let mut inner = self.lock_inner();
        if !inner.entries.contains_key(&key) {
            inner.misses += 1;
            self.metrics.misses.inc();
            return None;
        }
        let path = path_for(&self.root, kind, id);
        let payload = match fs::read(&path) {
            Ok(bytes) => validate_file(kind, id, &bytes).map(|payload| payload.to_vec()),
            Err(_) => None,
        };
        let Some(payload) = payload else {
            if let Err(err) = fs::remove_file(&path) {
                if err.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(
                        path = %path.display(),
                        error = %err,
                        "failed to remove corrupt NVMe cache file"
                    );
                }
            }
            if let Some(entry) = inner.entries.remove(&key) {
                self.used_bytes
                    .fetch_sub(entry.file_size, Ordering::Relaxed);
            }
            inner.misses += 1;
            self.metrics.misses.inc();
            return None;
        };
        inner.access_seq += 1;
        let sequence = inner.access_seq;
        if let Some(entry) = inner.entries.get_mut(&key) {
            entry.last_used = sequence;
        }
        inner.hits += 1;
        self.metrics.hits.inc();
        Some(payload)
    }

    pub fn put(&self, kind: u8, id: &[u8], data: &[u8]) {
        if id.is_empty() || self.max_bytes == 0 {
            return;
        }
        let Some(encoded_len) = (HEADER_LEN as u64).checked_add(data.len() as u64) else {
            return;
        };
        if encoded_len > self.max_bytes {
            return;
        }

        let key = (kind, id.to_vec());
        let path = path_for(&self.root, kind, id);
        let mut inner = self.lock_inner();
        if inner.entries.contains_key(&key) && path.exists() {
            inner.access_seq += 1;
            let sequence = inner.access_seq;
            if let Some(entry) = inner.entries.get_mut(&key) {
                entry.last_used = sequence;
            }
            return;
        }
        if let Some(old) = inner.entries.remove(&key) {
            self.used_bytes.fetch_sub(old.file_size, Ordering::Relaxed);
        }

        let mut encoded = Vec::with_capacity(encoded_len as usize);
        encoded.extend_from_slice(NVME_CACHE_MAGIC);
        encoded.extend_from_slice(&checksum(kind, id, data));
        encoded.extend_from_slice(data);

        let Some(parent) = path.parent() else {
            return;
        };
        if let Err(err) = fs::create_dir_all(parent) {
            tracing::warn!(
                path = %parent.display(),
                error = %err,
                "failed to create NVMe cache shard directory"
            );
            return;
        }
        let Some(file_name) = path.file_name() else {
            return;
        };
        static NEXT_TMP: AtomicU64 = AtomicU64::new(0);
        let serial = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_file_name(format!(
            "{}.tmp-{}-{serial}",
            file_name.to_string_lossy(),
            std::process::id()
        ));
        if let Err(err) = fs::write(&tmp, &encoded) {
            tracing::warn!(
                path = %tmp.display(),
                error = %err,
                "failed to write NVMe cache file"
            );
            let _ = fs::remove_file(&tmp);
            return;
        }
        if let Err(err) = fs::rename(&tmp, &path) {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "failed to publish NVMe cache file"
            );
            let _ = fs::remove_file(&tmp);
            return;
        }

        inner.access_seq += 1;
        let sequence = inner.access_seq;
        let file_size = encoded.len() as u64;
        inner.entries.insert(
            key.clone(),
            CacheEntry {
                last_used: sequence,
                file_size,
            },
        );
        self.used_bytes.fetch_add(file_size, Ordering::Relaxed);
        self.evict_lru_excluding(&mut inner, Some(&key));
    }

    fn evict_lru_excluding(&self, inner: &mut Inner, exclude: Option<&Key>) {
        while self.used_bytes() > self.max_bytes {
            let candidate = inner
                .entries
                .iter()
                .filter(|entry| match exclude {
                    Some(excluded) => entry.0 != excluded,
                    None => true,
                })
                .min_by_key(|entry| entry.1.last_used)
                .map(|entry| entry.0.clone());
            let Some(key) = candidate else { break };
            if let Some(entry) = inner.entries.remove(&key) {
                self.used_bytes
                    .fetch_sub(entry.file_size, Ordering::Relaxed);
                let path = path_for(&self.root, key.0, &key.1);
                match fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => {
                        tracing::warn!(
                            path = %path.display(),
                            error = %err,
                            "failed to delete evicted NVMe cache file"
                        );
                    }
                }
                inner.evictions += 1;
                self.metrics.evictions.inc();
            }
        }
    }

    pub fn stats(&self) -> NvmeCacheStats {
        let inner = self.lock_inner();
        NvmeCacheStats {
            max_bytes: self.max_bytes,
            used_bytes: self.used_bytes(),
            entries: inner.entries.len(),
            hits: inner.hits,
            misses: inner.misses,
            evictions: inner.evictions,
        }
    }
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

    #[test]
    fn the_size_is_readable_while_a_cache_operation_holds_the_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = NvmeCache::open(tmp.path(), 1024, CacheMetrics::default()).unwrap();
        cache.put(1, b"a", &[b'a'; 100]);
        let _busy = cache.lock_inner();
        assert_eq!(cache.used_bytes(), encoded_size(100));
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
