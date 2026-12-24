//! After a compaction, one segment has the objects of many files.

use super::*;
use crate::storage_v2::KIND_FILE;

/// All files of one segment, asked for at the same time.
fn requests_for_all_files(cache_limit: u64) -> u64 {
    let host = Host::new();
    let repo = host.start();
    let contents: Vec<Vec<u8>> = (0..200).map(|n| format!("file {n}").into_bytes()).collect();
    let ids: Vec<Vec<u8>> = contents
        .iter()
        .map(|data| upload_file(&repo, data))
        .collect();
    let names: Vec<String> = (0..200).map(|n| format!("f{n:03}")).collect();
    let named = names
        .iter()
        .map(String::as_str)
        .zip(ids.iter().map(Vec::as_slice));
    let commit = upload_commit(&repo, 1, None, &named.collect::<Vec<_>>());
    publish(&repo, &upload_operation(&repo, &initial_op(&repo), &commit));
    assert_eq!(repo.compact_sync(true).unwrap().new_segment_ids.len(), 1);
    drop(repo);
    let disk = host.root.path().join("empty");
    let cold = Repository::new_with_cache_limit(&settings(), disk, Some(&host.bucket), cache_limit)
        .unwrap();
    let before = bucket_requests(&cold);
    let start = std::sync::Barrier::new(8);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                start.wait();
                for (id, data) in ids.iter().zip(&contents) {
                    let found = cold.catalog.fetch(RecordKind::File, id).unwrap();
                    assert_eq!(found.as_ref(), Some(data));
                }
            });
        }
    });
    assert!(cold.cache_used_bytes() <= cache_limit);
    bucket_requests(&cold) - before
}

#[test]
fn the_files_of_one_segment_cost_one_request() {
    assert_eq!(requests_for_all_files(1 << 30), 1);
}

/// Also if the disk may keep nothing.
#[test]
fn the_files_of_one_segment_cost_one_request_without_a_disk_cache() {
    assert_eq!(requests_for_all_files(0), 1);
}

/// `len` bytes that do not compress.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed;
    std::iter::repeat_with(|| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 56) as u8
    })
    .take(len)
    .collect()
}

#[test]
fn the_statistics_are_of_both_caches() {
    let host = Host::new();
    let repo = host.start();
    let mut parent = initial_op(&repo);
    let mut packed = Vec::new();
    for n in 1..=2 {
        let file = upload_file(&repo, &noise(n, 100_000));
        let commit = upload_commit(&repo, n as u8, None, &[("f", &file)]);
        let op = upload_operation(&repo, &parent, &commit);
        publish(&repo, &op);
        parent = op.id;
        assert_eq!(repo.compact_sync(true).unwrap().new_segment_ids.len(), 1);
        packed.push(file);
    }
    drop(repo);
    // Each cache has room for one of the files.
    let disk = host.root.path().join("empty");
    let cold =
        Repository::new_with_cache_limit(&settings(), disk, Some(&host.bucket), 300_000).unwrap();
    for file in [&packed[0], &packed[1], &packed[0], &packed[1]] {
        for _ in 0..3 {
            assert!(cold
                .catalog
                .fetch(RecordKind::File, file)
                .unwrap()
                .is_some());
        }
    }
    for n in 3..=7 {
        let file = upload_file(&cold, &noise(n, 100_000));
        for _ in 0..3 {
            assert!(cold.nvme.get(KIND_FILE, &file).is_some());
        }
        assert!(cold.nvme.get(KIND_FILE, &packed[0]).is_none());
    }

    let (objects, segments) = (cold.nvme.stats(), cold.catalog.segments().stats());
    let all = cold.storage_stats_sync().unwrap();
    for (sum, a, b) in [
        (
            all.nvme_cache_used_bytes,
            objects.used_bytes,
            segments.used_bytes,
        ),
        (
            cold.cache_used_bytes(),
            objects.used_bytes,
            segments.used_bytes,
        ),
        (all.nvme_cache_hits, objects.hits, segments.hits),
        (
            all.nvme_cache_evictions,
            objects.evictions,
            segments.evictions,
        ),
        (
            all.nvme_cache_entries as u64,
            objects.entries as u64,
            segments.entries as u64,
        ),
    ] {
        assert!(a > 0 && b > 0, "{objects:?} {segments:?}");
        assert_eq!(sum, a + b);
    }
    // An object that is not in the first cache is no miss: it costs no download.
    assert_eq!(all.nvme_cache_misses, 4);
    assert_eq!(all.nvme_cache_hits, 8 + 15);
}
