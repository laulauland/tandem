//! The disk operations of a directory bucket, with what each one makes durable.
//!
//! A write to a file lasts only when the file is synced, and a new, replaced or
//! removed name lasts only when its directory is synced. All changes that a
//! directory bucket makes go through here, so that a test can replay them with
//! a power loss at any point.

use std::fs::{self, File};
use std::io::{self, Write as _};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::Path;

/// The owner cannot write to an object whose name is possibly not durable.
///
/// The name is visible from the rename on, but it lasts only after the sync of
/// the directory. This bit tells a reader in that short time (or after the
/// writer was killed in it) that it must sync the directory itself, before
/// anybody relies on the object. It costs a normal read nothing but an `fstat`.
const OWNER_WRITE: u32 = 0o200;

/// Create a directory that lasts.
pub(crate) fn create_dir(path: &Path) -> io::Result<()> {
    #[cfg(test)]
    journal::attempt()?;
    match fs::create_dir(path) {
        Ok(()) => {
            #[cfg(test)]
            journal::record(journal::Op::CreateDir(path.into()));
        }
        // Perhaps somebody created it a moment ago and did not sync yet.
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    match path.parent() {
        Some(parent) => sync_dir(parent),
        None => Ok(()),
    }
}

/// Write a new file whose bytes last. Its name does not last yet.
pub(crate) fn write_new(path: &Path, data: &[u8]) -> io::Result<File> {
    #[cfg(test)]
    journal::attempt()?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o666 & !OWNER_WRITE)
        .open(path)?;
    file.write_all(data)?;
    #[cfg(test)]
    journal::record(journal::Op::Write(path.into(), data.into()));
    #[cfg(test)]
    journal::attempt()?;
    file.sync_all()?;
    #[cfg(test)]
    journal::record(journal::Op::SyncFile(path.into()));
    Ok(file)
}

/// Give a file its name, in the same directory. See [`sync_dir`].
pub(crate) fn rename(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(test)]
    journal::attempt()?;
    fs::rename(from, to)?;
    #[cfg(test)]
    journal::record(journal::Op::Rename(from.into(), to.into()));
    Ok(())
}

/// Remove a file. See [`sync_dir`].
pub(crate) fn remove(path: &Path) -> io::Result<()> {
    #[cfg(test)]
    journal::attempt()?;
    fs::remove_file(path)?;
    #[cfg(test)]
    journal::record(journal::Op::Remove(path.into()));
    Ok(())
}

/// Make the names in a directory last, as they are now.
pub(crate) fn sync_dir(path: &Path) -> io::Result<()> {
    #[cfg(test)]
    journal::attempt()?;
    match File::open(path)?.sync_all() {
        Ok(()) => {}
        // Some network file systems have no such operation.
        Err(error) if error.kind() == io::ErrorKind::InvalidInput => {}
        Err(error) => return Err(error),
    }
    #[cfg(test)]
    journal::record(journal::Op::SyncDir(path.into()));
    Ok(())
}

/// Whether the name of an open object is known to last.
pub(crate) fn is_settled(file: &File) -> io::Result<bool> {
    Ok(file.metadata()?.permissions().mode() & OWNER_WRITE != 0)
}

/// Note that the name of an object lasts, after a [`sync_dir`].
pub(crate) fn settle(file: &File) -> io::Result<()> {
    #[cfg(test)]
    journal::attempt()?;
    let mut permissions = file.metadata()?.permissions();
    permissions.set_mode(permissions.mode() | OWNER_WRITE);
    file.set_permissions(permissions)
}

#[cfg(test)]
pub(crate) mod journal;
