//! Keeping the cache within its size.
//!
//! There is no daemon and no shared index. Each process counts the bytes it
//! writes, and after every `max / 16` of them it measures the directory and
//! deletes what was used least recently. A sweep aims below the limit, so that
//! what other processes write before their own next sweep still fits. Many
//! processes at once can pass the limit by a few percent for a short time.

use std::fs;
use std::hash::{BuildHasher as _, RandomState};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

/// Names an unfinished write. An entry name is hex, so it cannot look like one.
pub(super) const TEMP_PREFIX: &str = "tmp-";

/// A small file takes a whole block on disk.
const BLOCK_BYTES: u64 = 4096;

const LOCK_FILE: &str = "sweep.lock";

#[derive(Debug)]
pub(super) struct Sweeper {
    dir: PathBuf,
    max_bytes: u64,
    /// Bytes written since this process last swept.
    written: AtomicU64,
}

impl Sweeper {
    pub(super) fn new(dir: PathBuf, max_bytes: u64) -> Self {
        // Most commands write little and exit. Starting each at a random point
        // makes the chance that one of them sweeps proportional to what it
        // wrote, so many short commands sweep as often as one long one.
        let start = RandomState::new().hash_one(0u8) % interval(max_bytes);
        Self {
            dir,
            max_bytes,
            written: AtomicU64::new(start),
        }
    }

    pub(super) fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    /// Account for a new entry of this size, and sweep if it is time.
    pub(super) fn wrote(&self, bytes: u64) {
        let written = self.written.fetch_add(bytes, Ordering::Relaxed) + bytes;
        if written < interval(self.max_bytes) {
            return;
        }
        if let Err(error) = self.sweep() {
            // The next try is after the next interval, not at the next write.
            self.forget(written);
            tracing::warn!(dir = %self.dir.display(), %error, "cannot limit the cache size");
        }
    }

    fn forget(&self, bytes: u64) {
        let less = |written: u64| Some(written.saturating_sub(bytes));
        let _ = self
            .written
            .try_update(Ordering::Relaxed, Ordering::Relaxed, less);
    }

    fn sweep(&self) -> std::io::Result<()> {
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir.join(LOCK_FILE))?;
        match lock.try_lock() {
            Ok(()) => {}
            // Somebody else is sweeping, and looks again before it stops. The
            // count stays, so this process also tries again at its next write.
            Err(fs::TryLockError::WouldBlock) => return Ok(()),
            Err(fs::TryLockError::Error(error)) => return Err(error),
        }
        let written = self.written.load(Ordering::Relaxed);
        let result = self.sweep_locked();
        // Closing the file is not enough: a child process that was forked just
        // now holds a copy of it, and the lock would live as long as the copy.
        lock.unlock()?;
        result?;
        self.forget(written);
        Ok(())
    }

    /// Repeats until there is nothing to delete, because others can fill the
    /// cache again meanwhile and rely on this process to notice.
    fn sweep_locked(&self) -> std::io::Result<()> {
        while self.sweep_once()? {}
        Ok(())
    }

    /// Returns whether it deleted something.
    fn sweep_once(&self) -> std::io::Result<bool> {
        let found = list(&self.dir)?;
        let (dead, live): (Vec<_>, Vec<_>) = found
            .into_iter()
            .partition(|entry| entry.is_unfinished() && !has_writer(&entry.path));
        let victims = dead
            .into_iter()
            .map(|entry| entry.path)
            .chain(plan(live, self.max_bytes));
        let mut deleted = false;
        for path in victims {
            // A file that cannot be deleted must not keep a sweep going.
            deleted |= fs::remove_file(&path).is_ok();
            remove_empty_parents(&path, &self.dir);
        }
        tracing::debug!(deleted, "swept the client cache");
        Ok(deleted)
    }
}

/// How many bytes a process writes between two sweeps.
fn interval(max_bytes: u64) -> u64 {
    (max_bytes / 16).max(1)
}

pub(super) fn on_disk(len: u64) -> u64 {
    len.max(1).next_multiple_of(BLOCK_BYTES)
}

/// How much a sweep leaves of a cache that was too full.
pub(super) fn target(max_bytes: u64) -> u64 {
    max_bytes - max_bytes / 4
}

/// Whether the process that writes this temporary file still runs.
fn has_writer(path: &Path) -> bool {
    match fs::File::open(path).map(|file| file.try_lock()) {
        Ok(Ok(())) => false,
        // Not known counts as yes: the space matters less than the write.
        Ok(Err(_)) | Err(_) => true,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    path: PathBuf,
    len: u64,
    used: SystemTime,
}

impl Entry {
    fn is_unfinished(&self) -> bool {
        self.path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with(TEMP_PREFIX))
    }
}

/// Which entries to delete. Above 15/16 of the limit, the least recently used
/// go until 3/4 of it is left, so that a full cache is not swept entry by
/// entry. Unfinished writes take space, but do not go.
fn plan(mut entries: Vec<Entry>, max_bytes: u64) -> Vec<PathBuf> {
    let mut total: u64 = entries.iter().map(|entry| on_disk(entry.len)).sum();
    if total <= max_bytes - max_bytes / 16 {
        return Vec::new();
    }
    entries.retain(|entry| !entry.is_unfinished());
    entries.sort_by_key(|entry| entry.used);
    entries
        .into_iter()
        .take_while(|entry| {
            let over = total > target(max_bytes);
            total -= on_disk(entry.len);
            over
        })
        .map(|entry| entry.path)
        .collect()
}

/// Every file below `dir` except the lock. Files that vanish meanwhile are
/// fine: another process may be reading, writing or dropping entries.
fn list(dir: &Path) -> std::io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(current) = pending.pop() {
        let children = match fs::read_dir(&current) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            children => children?,
        };
        for child in children {
            let child = child?;
            // Does not follow symlinks, so a sweep stays in its directory.
            let Ok(metadata) = child.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                pending.push(child.path());
            } else if child.file_name() != LOCK_FILE {
                entries.push(Entry {
                    path: child.path(),
                    len: metadata.len(),
                    used: metadata.modified()?,
                });
            }
        }
    }
    Ok(entries)
}

fn remove_empty_parents(path: &Path, stop: &Path) {
    for parent in path.ancestors().skip(1).take_while(|dir| *dir != stop) {
        // Fails on a directory that is not empty, which is the check.
        if fs::remove_dir(parent).is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests;
