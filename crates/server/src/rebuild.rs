//! Building a local cache again from the bucket.
//!
//! A cache is never deleted in its place, because the rest of a deletion that
//! did not end would look like a cache. It moves away in one step first.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use jj_tandem_storage::UntrustedCache;

/// What is in a directory, or nothing if it is not there.
pub(crate) fn entries(directory: &Path) -> impl Iterator<Item = std::fs::DirEntry> {
    std::fs::read_dir(directory).into_iter().flatten().flatten()
}

/// Where the caches of one repository are.
pub(crate) struct Caches {
    /// The one in use.
    pub(crate) current: PathBuf,
    /// A directory for those that can have the only copy of an object. Only the
    /// operator deletes them.
    pub(crate) damaged: PathBuf,
    /// The last one that the bucket can replace. There is one place for it, so
    /// that a server which is killed again and again does not fill the disk.
    replaced: PathBuf,
}

impl Caches {
    pub(crate) fn of(repository: &str, cache_root: &Path) -> Self {
        Self {
            current: cache_root.join("repos").join(repository),
            damaged: cache_root.join("damaged").join(repository),
            replaced: cache_root.join("replaced").join(repository),
        }
    }

    /// Move the cache away because of `error`, and `open` the repository
    /// without it.
    pub(crate) fn rebuild<T>(
        &self,
        repository: &str,
        error: anyhow::Error,
        open: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let untrusted = error.downcast_ref::<UntrustedCache>();
        let aside = if untrusted.is_some_and(|cache| !cache.irreplaceable) {
            tracing::warn!(
                reason = format!("{error:#}"),
                repository,
                "building a repository cache again from the bucket"
            );
            self.make_replaced()?;
            None
        } else {
            let aside = free_name(&self.damaged)?;
            // First, because the server can stop at any later point.
            tracing::error!(
                error = format!("{error:#}"),
                repository,
                aside = %aside.display(),
                "moving a repository cache aside to build it again from the bucket; \
                 delete it when nothing is missing"
            );
            rename(&self.current, &aside)?;
            Some(aside)
        };
        let rebuild_error = match open() {
            Ok(opened) => return Ok(opened),
            Err(error) => error,
        };
        let aside = match aside {
            Some(aside) if untrusted.is_none() => aside,
            // Nobody may use the old cache, so it stays where it is. The next
            // request goes on with the new one.
            _ => return Err(rebuild_error),
        };
        tracing::warn!(
            error = format!("{rebuild_error:#}"),
            repository,
            "cannot build the repository cache again from the bucket; bringing the old one back"
        );
        self.make_replaced()?;
        rename(&aside, &self.current)?;
        Err(error)
    }

    /// Delete the cache that a good one took the place of.
    pub(crate) fn delete_replaced(&self) -> Result<()> {
        remove_dir_if_present(&self.replaced)
    }

    /// Delete the cache in use.
    pub(crate) fn delete_current(&self) -> Result<()> {
        self.make_replaced()?;
        self.delete_replaced()
    }

    fn make_replaced(&self) -> Result<()> {
        self.delete_replaced()?;
        if self.current.exists() {
            rename(&self.current, &self.replaced)?;
        }
        Ok(())
    }
}

/// The first number that is no name in `directory`.
fn free_name(directory: &Path) -> Result<PathBuf> {
    (1..)
        .map(|number: u32| directory.join(number.to_string()))
        .find(|path| !path.exists())
        .context("no free name for an old cache")
}

fn rename(from: &Path, to: &Path) -> Result<()> {
    #[cfg(test)]
    tests::step(None);
    let parent = to.parent().context("a cache has a parent directory")?;
    std::fs::create_dir_all(parent)
        .and_then(|()| std::fs::rename(from, to))
        .with_context(|| format!("move {} to {}", from.display(), to.display()))
}

pub(crate) fn remove_dir_if_present(path: &Path) -> Result<()> {
    #[cfg(test)]
    tests::step(Some(path));
    match std::fs::remove_dir_all(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests;
