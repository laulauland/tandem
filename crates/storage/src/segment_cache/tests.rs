use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Barrier;

use super::*;
use crate::metrics::Metrics;
use crate::segments::SegmentBuilder;
use crate::CasError;

/// Has segments, counts the reads, and can be away or wait.
#[derive(Default)]
struct Bucket {
    segments: Mutex<HashMap<String, Vec<u8>>>,
    reads: AtomicU64,
    is_away: Mutex<bool>,
    /// How many reads must be there together before one ends.
    together: Option<Barrier>,
    now: AtomicU64,
    most: AtomicU64,
}

impl std::fmt::Debug for Bucket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Bucket")
    }
}

impl Bucket {
    fn reads(&self) -> u64 {
        self.reads.load(Ordering::SeqCst)
    }

    fn add(&self, objects: &[(&[u8], &[u8])]) -> String {
        let mut builder = SegmentBuilder::new();
        for (id, data) in objects {
            builder.insert(3, id.to_vec(), data.to_vec());
        }
        let (id, bytes, _) = builder.finish().unwrap();
        self.set(&id, bytes);
        id
    }

    fn set(&self, id: &str, bytes: Vec<u8>) {
        self.segments.lock().unwrap().insert(segment_key(id), bytes);
    }

    fn size(&self, id: &str) -> u64 {
        self.segments.lock().unwrap()[&segment_key(id)].len() as u64
    }
}

impl ObjectStore for Bucket {
    fn backend_name(&self) -> &'static str {
        "test"
    }
    fn describe(&self) -> String {
        "test".into()
    }
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let now = self.now.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(now, Ordering::SeqCst);
        if let Some(together) = &self.together {
            together.wait();
        }
        self.now.fetch_sub(1, Ordering::SeqCst);
        if *self.is_away.lock().unwrap() {
            return Err(anyhow!("no route").context(BucketUnavailable));
        }
        Ok(self.segments.lock().unwrap().get(key).cloned())
    }
    fn put_immutable(&self, _: &str, _: &[u8]) -> Result<bool> {
        unreachable!()
    }
    fn exists(&self, _: &str) -> Result<bool> {
        unreachable!()
    }
    fn get_with_etag(&self, _: &str) -> Result<Option<(Vec<u8>, String)>> {
        unreachable!()
    }
    fn put_overwrite(&self, _: &str, _: &[u8]) -> Result<String> {
        unreachable!()
    }
    fn compare_and_put(
        &self,
        _: &str,
        _: &[u8],
        _: Option<&str>,
    ) -> std::result::Result<String, CasError> {
        unreachable!()
    }
    fn list_prefix(&self, _: &str) -> Result<Vec<String>> {
        unreachable!()
    }
    fn any_key_after(&self, _: &str) -> Result<Option<String>> {
        unreachable!()
    }
    fn delete(&self, _: &str) -> Result<()> {
        unreachable!()
    }
}

const PLENTY: u64 = 1 << 30;

fn cache(bucket: &Arc<Bucket>, root: &Path, max_bytes: u64) -> SegmentCache {
    let metrics = Metrics::default().cache();
    SegmentCache::open(bucket.clone(), root, max_bytes, metrics).unwrap()
}

/// Contents that zstd cannot make smaller.
fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed + 1;
    let mut next = || {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(99);
        (state >> 56) as u8
    };
    (0..len).map(|_| next()).collect()
}

fn files(root: &Path) -> HashSet<String> {
    let entries = fs::read_dir(root).unwrap();
    entries
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect()
}

fn disk_bytes(root: &Path) -> u64 {
    let entries = fs::read_dir(root).unwrap();
    entries
        .map(|entry| entry.unwrap().metadata().unwrap().len())
        .sum()
}

#[test]
fn an_object_is_checked_once_for_an_open_segment() {
    let bucket = Arc::new(Bucket::default());
    let segment = bucket.add(&[(b"a", b"one"), (b"b", b"two")]);
    let root = tempfile::tempdir().unwrap();
    let open = || cache(&bucket, root.path(), PLENTY);
    let read = |cache: &SegmentCache, id: &[u8]| cache.read(&segment, 3, id).unwrap().unwrap();

    let first = open();
    let a = read(&first, b"a");
    assert_eq!(a.data(), b"one");
    assert!(!a.is_checked());
    assert!(!read(&first, b"a").is_checked());
    a.set_checked();
    assert!(read(&first, b"a").is_checked());
    assert!(!read(&first, b"b").is_checked());
    assert_eq!(read(&first, b"b").into_data(), b"two");

    // The file says nothing about it.
    assert!(!read(&open(), b"a").is_checked());
}

#[test]
fn all_objects_and_all_readers_share_one_download() {
    let bucket = Arc::new(Bucket::default());
    let ids: Vec<[u8; 2]> = (0..500u16).map(u16::to_be_bytes).collect();
    let data: Vec<Vec<u8>> = (0..500).map(|n| noise(n, n as u64)).collect();
    let objects: Vec<(&[u8], &[u8])> = ids
        .iter()
        .map(|id| &id[..])
        .zip(data.iter().map(|d| &d[..]))
        .collect();
    let segment = bucket.add(&objects);
    let dir = tempfile::tempdir().unwrap();
    let cache = cache(&bucket, dir.path(), PLENTY);
    let start = Barrier::new(16);
    std::thread::scope(|scope| {
        for _ in 0..16 {
            scope.spawn(|| {
                start.wait();
                for (id, data) in &objects {
                    assert_eq!(cache.get(&segment, 3, id).unwrap().unwrap(), *data);
                }
            });
        }
    });
    assert_eq!(bucket.reads(), 1);
    assert_eq!(cache.get(&segment, 3, b"none").unwrap(), None);
    assert_eq!(cache.get(&segment, 4, &ids[0]).unwrap(), None);
    let stats = cache.stats();
    assert_eq!((stats.misses, stats.hits), (1, 16 * 500 - 1 + 2));
    assert_eq!((stats.entries, stats.evictions), (1, 0));
    assert_eq!(stats.max_bytes, PLENTY);
    assert_eq!(stats.used_bytes, bucket.size(&segment));
    assert_eq!(cache.used_bytes(), disk_bytes(dir.path()));
}

#[test]
fn a_restart_uses_the_file_again() {
    let bucket = Arc::new(Bucket::default());
    let segment = bucket.add(&[(b"a", b"one")]);
    let dir = tempfile::tempdir().unwrap();
    for _ in 0..2 {
        let cache = cache(&bucket, dir.path(), PLENTY);
        assert_eq!(cache.get(&segment, 3, b"a").unwrap().unwrap(), b"one");
        assert_eq!(cache.used_bytes(), bucket.size(&segment));
    }
    assert_eq!(bucket.reads(), 1);
}

/// All ways in which the file can be damaged, before a start and after it.
#[test]
fn a_damaged_file_is_downloaded_again() {
    let good_ids: [&[u8]; 2] = [b"a", b"b"];
    let data = [noise(40, 1), noise(40, 2)];
    let bucket = Arc::new(Bucket::default());
    let segment = bucket.add(&[(good_ids[0], &data[0]), (good_ids[1], &data[1])]);
    // It is a good segment, but another one.
    let other = bucket.add(&[(good_ids[0], &data[1]), (good_ids[1], &data[0])]);
    let good = bucket.segments.lock().unwrap()[&segment_key(&segment)].clone();
    let mut damages = vec![bucket.segments.lock().unwrap()[&segment_key(&other)].clone()];
    damages.extend((0..good.len()).map(|len| good[..len].to_vec()));
    damages.extend((0..good.len()).map(|at| {
        let mut bad = good.clone();
        bad[at] ^= 1;
        bad
    }));
    damages.push(vec![0; good.len()]);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(format!("{segment}.seg"));
    let assert_reads = |cache: &SegmentCache| {
        for (id, data) in good_ids.iter().zip(&data) {
            assert_eq!(cache.get(&segment, 3, id).unwrap().as_ref(), Some(data));
        }
    };
    for bad in &damages {
        fs::write(&file, bad).unwrap();
        let before = bucket.reads();
        let restarted = cache(&bucket, dir.path(), PLENTY);
        assert_reads(&restarted);
        assert_eq!(bucket.reads() - before, 1);
        assert_eq!(fs::read(&file).unwrap(), good);
        assert_eq!(restarted.used_bytes(), good.len() as u64);
    }
    let running = cache(&bucket, dir.path(), PLENTY);
    assert_reads(&running);
    for bad in &damages[1..] {
        fs::write(&file, bad).unwrap();
        assert_reads(&running);
        assert_eq!(running.used_bytes(), good.len() as u64);
    }
    assert_eq!(fs::read(&file).unwrap().len(), good.len());
    let before = bucket.reads();
    fs::remove_dir_all(dir.path()).unwrap();
    assert_reads(&running);
    assert_eq!(bucket.reads() - before, 1);
    assert_eq!(fs::read(&file).unwrap(), good);
}

/// All who wait for a download get its error, and the next reader tries again.
#[test]
fn a_failed_download_is_not_the_last_word() {
    let bucket = Arc::new(Bucket::default());
    let segment = bucket.add(&[(b"a", b"one")]);
    let dir = tempfile::tempdir().unwrap();
    let cache = cache(&bucket, dir.path(), PLENTY);
    *bucket.is_away.lock().unwrap() = true;
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                let error = cache.get(&segment, 3, b"a").unwrap_err();
                assert!(error.is::<BucketUnavailable>());
                assert!(format!("{error:#}").contains(&segment), "{error:#}");
            });
        }
    });
    *bucket.is_away.lock().unwrap() = false;
    assert_eq!(cache.get(&segment, 3, b"a").unwrap().unwrap(), b"one");
}

#[test]
fn a_bad_segment_in_the_bucket_is_an_error() {
    let bucket = Arc::new(Bucket::default());
    let good = bucket.add(&[(b"a", b"one")]);
    let other = bucket.add(&[(b"a", b"two")]);
    let other = bucket.segments.lock().unwrap()[&segment_key(&other)].clone();
    let dir = tempfile::tempdir().unwrap();
    let cache = cache(&bucket, dir.path(), PLENTY);
    bucket.set(&good, other);
    let error = cache.get(&good, 3, b"a").unwrap_err();
    assert!(!error.is::<BucketUnavailable>());
    assert!(format!("{error:#}").contains("another ID"), "{error:#}");
    // Each read tries again and finds it again.
    let lost = || cache.metrics.lost_objects.get();
    let of_the_damaged = lost();
    assert!(of_the_damaged > 0);
    let error = cache.get("missing", 3, b"a").unwrap_err();
    assert!(format!("{error:#}").contains("missing from the bucket"));
    assert!(lost() > of_the_damaged);
    *bucket.is_away.lock().unwrap() = true;
    let before = lost();
    let error = cache.get("away", 3, b"a").unwrap_err();
    assert!(error.is::<BucketUnavailable>());
    assert_eq!(lost(), before);
    assert_eq!(files(dir.path()), HashSet::new());
    assert_eq!(cache.used_bytes(), 0);
}

#[test]
fn the_disk_keeps_what_was_used_last_within_the_limit() {
    let bucket = Arc::new(Bucket::default());
    let data: Vec<Vec<u8>> = (0..6).map(|n| noise(1000, n)).collect();
    let segments: Vec<String> = data
        .iter()
        .map(|data| bucket.add(&[(b"a", data)]))
        .collect();
    let size = bucket.size(&segments[0]);
    let dir = tempfile::tempdir().unwrap();
    let small = cache(&bucket, dir.path(), 3 * size + 20);
    let read = |cache: &SegmentCache, n: usize| {
        let before = bucket.reads();
        let found = cache.get(&segments[n], 3, b"a").unwrap();
        assert_eq!(found.as_ref(), Some(&data[n]));
        assert!(disk_bytes(dir.path()) <= cache.max_bytes);
        assert_eq!(disk_bytes(dir.path()), cache.used_bytes());
        bucket.reads() - before
    };
    let reads = [0, 1, 2, 0, 3, 0, 1].map(|n| read(&small, n));
    assert_eq!(reads, [1, 1, 1, 0, 1, 0, 1]);
    assert_eq!(small.stats().evictions, 2);
    drop(small);
    fs::write(dir.path().join(format!("{}.new", segments[4])), b"half").unwrap();
    let newest = dir.path().join(format!("{}.seg", segments[0]));
    let newest = File::options().append(true).open(newest);
    let later = SystemTime::now() + std::time::Duration::from_secs(60);
    newest.unwrap().set_modified(later).unwrap();
    let smaller = cache(&bucket, dir.path(), size + 20);
    assert_eq!(files(dir.path()), [format!("{}.seg", segments[0])].into());
    assert_eq!(read(&smaller, 0), 0);
    assert_eq!(read(&smaller, 5), 1);
}

/// Without room on the disk, the last segment stays in memory.
#[test]
fn a_segment_that_the_disk_cannot_have_is_still_read_once() {
    let bucket = Arc::new(Bucket::default());
    let large = noise(20 * 1024 * 1024, 1);
    let segment = bucket.add(&[(b"a", b"small"), (b"b", &large)]);
    let dir = tempfile::tempdir().unwrap();
    let size = bucket.size(&segment);
    // A file in the place of the directory: each write fails.
    let blocked = dir.path().join("blocked");
    let no_disk = cache(&bucket, &blocked, PLENTY);
    fs::remove_dir(&blocked).unwrap();
    fs::write(&blocked, b"").unwrap();
    let caches = [
        (no_disk, 0),
        (cache(&bucket, &dir.path().join("none"), 0), 0),
        (cache(&bucket, &dir.path().join("less"), size - 1), 0),
        (cache(&bucket, &dir.path().join("exact"), size), size),
    ];
    for (cache, used) in caches {
        let before = bucket.reads();
        for _ in 0..3 {
            assert_eq!(cache.get(&segment, 3, b"a").unwrap().unwrap(), b"small");
        }
        assert!(cache.get(&segment, 3, b"b").unwrap().unwrap() == large);
        assert_eq!(bucket.reads() - before, 1);
        assert_eq!(cache.used_bytes(), used);
    }
}

/// The bucket holds all permitted downloads back.
#[test]
fn a_read_of_a_local_segment_does_not_wait_for_downloads() {
    let bucket = Arc::new(Bucket {
        together: Some(Barrier::new(MAX_DOWNLOADS + 1)),
        ..Bucket::default()
    });
    let local = bucket.add(&[(b"a", b"local")]);
    let slow: Vec<String> = (0..MAX_DOWNLOADS as u8)
        .map(|n| bucket.add(&[(b"a", &[n])]))
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let bytes = bucket.segments.lock().unwrap()[&segment_key(&local)].clone();
    fs::write(dir.path().join(format!("{local}.seg")), bytes).unwrap();
    let cache = cache(&bucket, dir.path(), PLENTY);
    let found = std::thread::scope(|scope| {
        for id in &slow {
            scope.spawn(|| cache.get(id, 3, b"a").unwrap());
        }
        while bucket.now.load(Ordering::SeqCst) < MAX_DOWNLOADS as u64 {
            std::thread::yield_now();
        }
        let (done, result) = std::sync::mpsc::channel();
        let (cache, local) = (&cache, &local);
        scope.spawn(move || done.send(cache.get(local, 3, b"a")));
        let found = result.recv_timeout(std::time::Duration::from_secs(10));
        bucket.together.as_ref().unwrap().wait();
        found
    });
    let found = found.expect("the read waited for the bucket");
    assert_eq!(found.unwrap().unwrap(), b"local");
}

/// The hit rate is the part of the reads that needed no download.
#[test]
fn a_miss_is_one_download_and_a_hit_a_read_without_one() {
    let bucket = Arc::new(Bucket::default());
    let segment = bucket.add(&[(b"a", b"one")]);
    let dir = tempfile::tempdir().unwrap();
    let cache = cache(&bucket, dir.path(), PLENTY);
    let counts = || (cache.stats().hits, cache.stats().misses);
    let read = || cache.get(&segment, 3, b"a").unwrap().unwrap();
    read();
    assert_eq!(counts(), (0, 1));
    read();
    assert_eq!(counts(), (1, 1));
    // The read finds the damage and downloads.
    fs::write(cache.path(&segment), b"").unwrap();
    read();
    assert_eq!(counts(), (1, 2));
    assert_eq!(bucket.reads(), 2);
}

#[test]
fn a_late_reader_does_not_delete_the_newer_file() {
    let bucket = Arc::new(Bucket::default());
    let segments = [1, 2].map(|n| bucket.add(&[(b"a", &noise(1000, n))]));
    let size = bucket.size(&segments[0]);
    let dir = tempfile::tempdir().unwrap();
    let cache = cache(&bucket, dir.path(), size + 20);
    let open = |n: usize| cache.open_segment(&segments[n], &mut false).unwrap().0;
    let late = open(0);
    open(1);
    open(0);
    cache.discard(&segments[0], &late, &anyhow!("the file was gone"));
    assert!(cache.path(&segments[0]).exists());
    assert_eq!(cache.used_bytes(), size);
}

/// An index that is not open costs a read and a hash of the whole file.
#[test]
fn indexes_stay_open_up_to_the_limit() {
    let bucket = Arc::new(Bucket::default());
    let segment = bucket.add(&[(b"a", b"one")]);
    let dir = tempfile::tempdir().unwrap();
    let cache = cache(&bucket, dir.path(), PLENTY);
    let slot = || cache.open_segment(&segment, &mut false).unwrap().0;
    let add = |id: &str, entries| {
        let mut book = cache.book();
        book.slot(id, Slot::default);
        book.make_room(id, 1).unwrap();
        book.opened(id, entries);
    };
    let first = slot();
    add("large", MAX_OPEN_ENTRIES - 1);
    assert!(Arc::ptr_eq(&slot(), &first));
    add("larger", MAX_OPEN_ENTRIES);
    assert!(!Arc::ptr_eq(&slot(), &first));
}

/// Each download has a whole segment in memory. The barrier shows that the
/// permitted number does run together.
#[test]
fn only_some_segments_load_at_the_same_time() {
    let bucket = Arc::new(Bucket {
        together: Some(Barrier::new(MAX_DOWNLOADS)),
        ..Bucket::default()
    });
    let segments: Vec<String> = (0..4 * MAX_DOWNLOADS as u8)
        .map(|n| bucket.add(&[(b"a", &[n])]))
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let cache = cache(&bucket, dir.path(), PLENTY);
    std::thread::scope(|scope| {
        for (n, segment) in segments.iter().enumerate() {
            let cache = &cache;
            scope.spawn(move || {
                assert_eq!(cache.get(segment, 3, b"a").unwrap().unwrap(), [n as u8]);
            });
        }
    });
    assert_eq!(bucket.most.load(Ordering::SeqCst), MAX_DOWNLOADS as u64);
}

/// Readers never see that others push segments out below them.
#[test]
fn readers_of_a_cache_that_is_too_small_get_the_exact_bytes() {
    let bucket = Arc::new(Bucket::default());
    let data: Vec<Vec<u8>> = (0..8).map(|n| noise(500, n)).collect();
    let segments: Vec<String> = data
        .iter()
        .map(|data| bucket.add(&[(b"a", data)]))
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let cache = cache(&bucket, dir.path(), 2 * bucket.size(&segments[0]) + 20);
    std::thread::scope(|scope| {
        for reader in 0..8usize {
            let (cache, segments, data) = (&cache, &segments, &data);
            scope.spawn(move || {
                for step in 0..200 {
                    let n = (reader * 3 + step * (reader + 1)) % 8;
                    let found = cache.get(&segments[n], 3, b"a").unwrap();
                    assert_eq!(found.as_ref(), Some(&data[n]));
                }
            });
        }
    });
    assert!(disk_bytes(dir.path()) <= cache.max_bytes);
    assert_eq!(disk_bytes(dir.path()), cache.used_bytes());
}
