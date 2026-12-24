//! The disk operations that must last, with what each one makes durable.
//!
//! A write to a file lasts only when the file is synced, and a new, replaced or
//! removed name lasts only when its directory is synced. All changes of a
//! directory bucket and of the mark of a cache go through here, so that a test
//! can replay them with a power loss at any point.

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
    let file = create(path, data, 0o666 & !OWNER_WRITE)?;
    sync_file(path, &file)?;
    Ok(file)
}

/// Write a new file of which nothing lasts yet.
pub(crate) fn create(path: &Path, data: &[u8], mode: u32) -> io::Result<File> {
    #[cfg(test)]
    journal::attempt()?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)?;
    file.write_all(data)?;
    #[cfg(test)]
    journal::record(journal::Op::Write(path.into(), data.into()));
    Ok(file)
}

/// Make the bytes of a file last. The path is only for the journal.
pub(crate) fn sync_file(path: &Path, file: &File) -> io::Result<()> {
    #[cfg(test)]
    journal::attempt()?;
    file.sync_all()?;
    #[cfg(test)]
    journal::record(journal::Op::SyncFile(path.into()));
    let _ = path;
    Ok(())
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

/// Make everything on the file system of `path` last. False if this system has
/// no call that also waits for the end.
pub(crate) fn sync_file_system(path: &Path) -> io::Result<bool> {
    #[cfg(target_os = "linux")]
    {
        #[cfg(test)]
        journal::attempt_sync_all()?;
        rustix::fs::syncfs(File::open(path)?)?;
        #[cfg(test)]
        journal::record(journal::Op::SyncAll);
        Ok(true)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        Ok(false)
    }
}

/// The room on the file system of a directory.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiskSpace {
    /// What a process without special rights can still write.
    pub free: u64,
    pub total: u64,
}

impl DiskSpace {
    pub fn of(path: &Path) -> io::Result<Self> {
        let file_system = rustix::fs::statvfs(path)?;
        Ok(Self {
            free: file_system.f_bavail * file_system.f_frsize,
            total: file_system.f_blocks * file_system.f_frsize,
        })
    }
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

#[cfg(test)]
mod space_tests {
    use super::*;

    #[test]
    fn the_space_of_a_disk_is_what_df_says() {
        let dir = tempfile::tempdir().unwrap();
        let output = std::process::Command::new("df")
            .arg("-Pk")
            .arg(dir.path())
            .output()
            .unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        let mut numbers = text.lines().nth(1).unwrap().split_whitespace().skip(1);
        let mut bytes = || numbers.next().unwrap().parse::<u64>().unwrap() * 1024;
        let (total, _used, free) = (bytes(), bytes(), bytes());

        let space = DiskSpace::of(dir.path()).unwrap();
        // `df` rounds, and other programs write to the disk at the same time.
        assert!(space.total.abs_diff(total) <= 1024, "{space:?} {text}");
        assert!(space.free.abs_diff(free) < 1 << 30, "{space:?} {text}");
        assert!(DiskSpace::of(&dir.path().join("missing")).is_err());
    }
}
