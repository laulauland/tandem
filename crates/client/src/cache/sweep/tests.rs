use super::*;
use proptest::prelude::*;
use std::time::Duration;

const NOW: u64 = 1_000_000;

fn at(seconds: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)
}

fn entry(name: &str, blocks: u64, used: u64) -> Entry {
    Entry {
        path: name.into(),
        len: blocks * BLOCK_BYTES,
        used: at(used),
    }
}

fn victims(entries: Vec<Entry>, max_blocks: u64) -> Vec<String> {
    let mut names: Vec<_> = plan(entries, max_blocks * BLOCK_BYTES)
        .into_iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn the_oldest_entries_go_until_three_quarters_are_left() {
    let entries: Vec<_> = (0..16)
        .map(|age| entry(&format!("{age:02}"), 1, NOW - age))
        .collect();
    // 16 of 16 blocks is above 15/16; four of them have to go.
    assert_eq!(victims(entries.clone(), 16), ["12", "13", "14", "15"]);
    // Exactly 15 of 16 is not above it.
    assert!(victims(entries[..15].to_vec(), 16).is_empty());
}

#[test]
fn a_write_in_progress_survives_a_full_cache() {
    let entries = vec![entry("tmp-live", 8, NOW), entry("aa", 8, 5)];
    assert_eq!(victims(entries, 8), ["aa"]);
}

#[test]
fn a_directory_that_vanished_is_empty_and_other_errors_are_reported() {
    let temp = tempfile::tempdir().unwrap();
    assert_eq!(list(&temp.path().join("gone")).unwrap(), []);
    let file = temp.path().join("file");
    fs::write(&file, []).unwrap();
    assert!(list(&file).is_err());
}

#[test]
fn an_empty_file_still_takes_a_block() {
    for (len, expected) in [(0, 1), (1, 1), (BLOCK_BYTES, 1), (BLOCK_BYTES + 1, 2)] {
        assert_eq!(on_disk(len), expected * BLOCK_BYTES, "{len} bytes");
    }
}

#[test]
fn the_interval_is_a_sixteenth_and_never_zero() {
    assert_eq!(interval(1600), 100);
    assert_eq!(interval(3), 1);
}

#[test]
fn a_new_process_starts_somewhere_inside_the_interval() {
    let starts: std::collections::HashSet<u64> = (0..50)
        .map(|_| {
            let sweeper = Sweeper::new("unused".into(), 16 * 1_000_000);
            assert_eq!(sweeper.max_bytes(), 16 * 1_000_000);
            sweeper.written.into_inner()
        })
        .collect();
    assert!(starts.iter().all(|start| *start < 1_000_000));
    assert!(starts.len() > 1, "not always the same point");
}

proptest! {
    #[test]
    fn a_plan_keeps_the_newest_and_fits(
        files in prop::collection::vec((0..5u64, 0..50u64), 0..40),
        max_blocks in 1..80u64,
    ) {
        let entries: Vec<_> = files
            .iter()
            .enumerate()
            .map(|(index, (blocks, used))| entry(&format!("{index:02}"), *blocks, *used))
            .collect();
        let max_bytes = max_blocks * BLOCK_BYTES;
        let victims = plan(entries.clone(), max_bytes);
        let (gone, kept): (Vec<_>, Vec<_>) = entries
            .into_iter()
            .partition(|entry| victims.contains(&entry.path));
        let size = |entries: &[Entry]| entries.iter().map(|entry| on_disk(entry.len)).sum::<u64>();
        prop_assert!(size(&kept) * 16 <= max_bytes * 15);
        if let Some(newest_gone) = gone.iter().map(|entry| entry.used).max() {
            prop_assert!(size(&kept) * 4 <= max_bytes * 3);
            prop_assert!(kept.iter().all(|entry| entry.used >= newest_gone));
            // No more than needed: the last victim did not fit.
            let last = gone.iter().filter(|entry| entry.used == newest_gone);
            let largest = last.map(|entry| on_disk(entry.len)).max().unwrap();
            prop_assert!((size(&kept) + largest) * 4 > max_bytes * 3);
        }
    }
}

#[test]
fn a_sweep_deletes_from_disk_and_leaves_other_files_alone() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("layout");
    fs::write(temp.path().join("not ours"), [0; 100_000]).unwrap();
    let old = dir.join("scope/file/aa/old");
    let new = dir.join("scope/file/bb/new");
    for (path, used) in [(&old, 10), (&new, 20)] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, [0; 10]).unwrap();
        fs::File::open(path)
            .unwrap()
            .set_modified(at(used))
            .unwrap();
    }
    let sweeper = Sweeper::new(dir.clone(), 2 * BLOCK_BYTES);

    sweeper.sweep().unwrap();
    assert!(!old.exists() && new.exists());
    assert!(
        !dir.join("scope/file/aa").exists(),
        "empty directory is gone"
    );
    assert!(dir.join("scope/file/bb").exists());
    assert!(dir.join(LOCK_FILE).exists());
    assert_eq!(
        fs::read(temp.path().join("not ours")).unwrap(),
        [0; 100_000]
    );
}

#[test]
fn a_sweep_goes_on_while_it_deletes_something() {
    let temp = tempfile::tempdir().unwrap();
    let (sweeper, write) = small_cache(temp.path());
    write("aa", 16);
    write("tmp-dead", 1);
    assert!(sweeper.sweep_once().unwrap());
    assert!(!sweeper.sweep_once().unwrap());
}

/// A cache directory with room for 16 blocks, and an old entry of one block.
fn small_cache(temp: &Path) -> (Sweeper, impl Fn(&str, u64) -> PathBuf) {
    let sweeper = Sweeper::new(temp.to_path_buf(), 16 * BLOCK_BYTES);
    sweeper.written.store(0, Ordering::Relaxed);
    let dir = temp.to_path_buf();
    let write = move |name: &str, blocks: u64| {
        let path = dir.join(name);
        fs::write(&path, vec![0; (blocks * BLOCK_BYTES) as usize]).unwrap();
        path
    };
    (sweeper, write)
}

#[test]
fn a_sweep_that_found_the_lock_taken_is_made_up_for() {
    let temp = tempfile::tempdir().unwrap();
    let (sweeper, write) = small_cache(temp.path());
    let full = write("aa", 16);
    let lock = fs::File::create(temp.path().join(LOCK_FILE)).unwrap();
    lock.lock().unwrap();
    // One block is the interval, so this is due. It neither waits nor sweeps.
    sweeper.wrote(BLOCK_BYTES);
    assert!(full.exists());
    lock.unlock().unwrap();
    // Less than an interval, but the last one is still owed.
    sweeper.wrote(1);
    assert!(!full.exists());
    assert_eq!(sweeper.written.load(Ordering::Relaxed), 0);
}

#[test]
fn a_sweep_waits_for_a_whole_interval() {
    let temp = tempfile::tempdir().unwrap();
    let (sweeper, write) = small_cache(temp.path());
    let full = write("aa", 16);
    sweeper.wrote(BLOCK_BYTES - 1);
    assert!(full.exists());
    sweeper.wrote(1);
    assert!(!full.exists());
}

#[test]
fn a_sweep_that_fails_is_tried_after_the_next_interval() {
    let temp = tempfile::tempdir().unwrap();
    let (sweeper, write) = small_cache(temp.path());
    let full = write("aa", 16);
    // A directory cannot be opened as the lock file.
    let lock = temp.path().join(LOCK_FILE);
    fs::create_dir(&lock).unwrap();
    sweeper.wrote(BLOCK_BYTES);
    fs::remove_dir(&lock).unwrap();
    sweeper.wrote(BLOCK_BYTES - 1);
    assert!(full.exists());
    sweeper.wrote(1);
    assert!(!full.exists());
}

#[test]
fn an_unfinished_write_goes_when_its_writer_is_gone() {
    let temp = tempfile::tempdir().unwrap();
    let (sweeper, write) = small_cache(temp.path());
    // Their age says nothing: the clock can jump.
    let live = write("tmp-live", 1);
    let dead = write("tmp-dead", 1);
    let writer = fs::File::open(&live).unwrap();
    writer.set_modified(at(0)).unwrap();
    writer.lock().unwrap();
    let entry = write("aa", 1);
    sweeper.sweep().unwrap();
    assert!(live.exists() && entry.exists());
    assert!(!dead.exists());
    drop(writer);
    sweeper.sweep().unwrap();
    assert!(!live.exists() && entry.exists());
}
