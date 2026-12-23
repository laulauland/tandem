//! One server for each cache directory.

use std::fs::{self, File, TryLockError};
use std::path::Path;

use anyhow::{bail, Context as _, Result};

const LOCK: &str = ".tandem-lock";

/// Take the cache directory `root` for this process, until the process ends.
///
/// Fails if another process has it. The lock is never given back, because a
/// thread can write to a cache as long as the process lives. The kernel gives
/// it back then, also after a kill. So the process that gets the lock knows
/// that the one before it is dead.
pub fn hold_cache_root(root: &Path) -> Result<()> {
    fs::create_dir_all(root).with_context(|| format!("create {}", root.display()))?;
    let path = root.join(LOCK);
    let lock = File::options()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    match lock.try_lock() {
        Ok(()) => {
            std::mem::forget(lock);
            Ok(())
        }
        Err(TryLockError::WouldBlock) => bail!(
            "another tandem server uses the cache directory {}; stop it, or use another directory",
            root.display()
        ),
        Err(TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("lock {}", path.display()))
        }
    }
}

#[cfg(test)]
#[test]
fn a_cache_directory_has_one_server() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("cache");
    hold_cache_root(&root).unwrap();
    let error = hold_cache_root(&root).unwrap_err().to_string();
    assert!(error.contains(root.to_str().unwrap()), "{error}");
    hold_cache_root(&dir.path().join("other")).unwrap();
}
