//! A directory as a bucket.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io::{ErrorKind, Read as _};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use anyhow::{anyhow, bail, Context as _, Result};

use crate::{content_etag, disk, validate_key, validate_prefix, CasError, ObjectStore};

/// A directory as a bucket.
///
/// Etags are content hashes. That is enough for compare-and-swap here because
/// every index write carries a strictly increasing version number, so two
/// distinct index states never hash alike. Writers serialize on an `flock` over
/// a sentinel file, so the read-compare-write is atomic across processes too.
///
/// The bucket is the durable authority, so what a caller learns from it must
/// survive a power loss. A successful write or delete is on the disk, and so is
/// an object that a read returns: see [`disk::is_settled`]. No sync happens
/// under the lock, so writers of different keys share the time of the disk.
#[derive(Debug)]
pub struct FsObjectStore {
    root: PathBuf,
    /// The directories that this store has made durable.
    directories: Mutex<HashSet<PathBuf>>,
}

/// An object under its temporary name, with durable bytes.
struct Prepared<'a> {
    path: &'a Path,
    directory: &'a Path,
    temporary: PathBuf,
    file: fs::File,
    /// Whether the object has its own name.
    named: bool,
}

impl<'a> Prepared<'a> {
    fn write(path: &'a Path, directory: &'a Path, data: &[u8]) -> Result<Self> {
        // The temp name appends to the full file name instead of replacing the
        // extension: `with_extension` would map both `heads.json` and
        // `heads.bak` onto the same `heads.tmp-<pid>`, and two writers of
        // different keys would then interleave through one temp file. The
        // counter keeps two threads of one process apart as well.
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let file_name = path
            .file_name()
            .ok_or_else(|| anyhow!("bucket key has no file name: {}", path.display()))?
            .to_string_lossy();
        let temporary = loop {
            let serial = NEXT.fetch_add(1, Ordering::Relaxed);
            let name = format!("{file_name}.tmp-{}-{serial}", std::process::id());
            let temporary = path.with_file_name(name);
            // A killed process with the same ID left it: containers use the
            // same few IDs again.
            if !temporary.exists() {
                break temporary;
            }
        };
        match disk::write_new(&temporary, data) {
            Ok(file) => Ok(Self {
                path,
                directory,
                temporary,
                file,
                named: false,
            }),
            Err(error) => {
                let _ = disk::remove(&temporary);
                Err(error).with_context(|| format!("write {}", temporary.display()))
            }
        }
    }

    /// Make the object visible. Needs the bucket lock.
    fn name(&mut self) -> Result<()> {
        disk::rename(&self.temporary, self.path)
            .with_context(|| format!("rename into {}", self.path.display()))?;
        self.named = true;
        Ok(())
    }

    /// Make the name durable. Does not need the bucket lock.
    fn settle(self) -> Result<()> {
        settle(self.path, self.directory, &self.file)
    }
}

impl Drop for Prepared<'_> {
    fn drop(&mut self) {
        if !self.named {
            let _ = disk::remove(&self.temporary);
        }
    }
}

fn settle(path: &Path, directory: &Path, file: &fs::File) -> Result<()> {
    sync_dir(directory)?;
    // Without the note, each reader syncs again: slower, but not wrong. So a
    // file of another user, for example, is no error.
    if let Err(error) = disk::settle(file) {
        tracing::debug!(path = %path.display(), %error, "object is not noted as durable");
    }
    Ok(())
}

/// Make the names in a directory last, as they are now.
pub fn sync_dir(directory: &Path) -> Result<()> {
    disk::sync_dir(directory).with_context(|| format!("sync {}", directory.display()))
}

fn create_dir(directory: &Path) -> Result<()> {
    disk::create_dir(directory).with_context(|| format!("create {}", directory.display()))
}

/// Make the name of a directory last that this process did not create.
fn sync_name(directory: &Path) -> Result<()> {
    let sync = || match dunce::canonicalize(directory)?.parent().map(disk::sync_dir) {
        // The server needs no access to what is above its bucket.
        Some(Err(error)) if error.kind() != ErrorKind::PermissionDenied => Err(error),
        _ => Ok(()),
    };
    sync().with_context(|| format!("sync above {}", directory.display()))
}

/// Make sure that an object which somebody can see lasts.
fn settle_open(path: &Path, file: &fs::File) -> Result<()> {
    if disk::is_settled(file)? {
        return Ok(());
    }
    let directory = path.parent().context("object without a directory")?;
    settle(path, directory, file)
}

/// Read an object, and make sure that it lasts.
fn read_object(path: &Path) -> Result<Option<Vec<u8>>> {
    let read = || -> Result<Option<Vec<u8>>> {
        let mut file = match fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        settle_open(path, &file)?;
        Ok(Some(bytes))
    };
    read().with_context(|| format!("read {}", path.display()))
}

impl FsObjectStore {
    /// Open the bucket `root`, and create it if it is not there.
    pub fn open(root: &Path) -> Result<Self> {
        Self::open_below(root, |_| None)
    }

    /// Open the bucket `root`, or the part `repos/<name>` of a forge bucket, but
    /// never create the bucket itself: if it is gone, its disk is perhaps not
    /// mounted, and a new one would take the saves.
    pub fn open_existing(root: &Path) -> Result<Self> {
        Self::open_below(root, |root| {
            let forge = root.ancestors().nth(2);
            forge
                .filter(|forge| forge.join("_forge").is_dir())
                .or(Some(root))
        })
    }

    /// `bucket` gives the directory that must be there already.
    fn open_below(root: &Path, bucket: impl Fn(&Path) -> Option<&Path>) -> Result<Self> {
        let root = std::path::absolute(root)
            .with_context(|| format!("locate bucket directory {}", root.display()))?;
        let missing: Vec<&Path> = root.ancestors().take_while(|path| !path.exists()).collect();
        if let Some(gone) = bucket(&root).filter(|bucket| missing.contains(bucket)) {
            bail!("the bucket directory {} is not there", gone.display());
        }
        // A killed process can have created the lowest directory that is there,
        // and not have synced it.
        if let Some(lowest) = root.ancestors().nth(missing.len()) {
            sync_name(lowest)?;
        }
        for path in missing.into_iter().rev() {
            create_dir(path)?;
        }
        let root = dunce::canonicalize(&root)
            .with_context(|| format!("canonicalize bucket directory {}", root.display()))?;
        Ok(Self {
            root,
            directories: Mutex::default(),
        })
    }

    fn object_path(&self, key: &str) -> Result<PathBuf> {
        validate_key(key)?;
        Ok(self.root.join(key))
    }

    fn lock_path(&self) -> PathBuf {
        self.root.join(".tandem-bucket-lock")
    }

    /// The directory of an object, created and durable. An object must not get
    /// its name before that: a reader looks only at the last level.
    fn directory_of<'a>(&self, path: &'a Path) -> Result<&'a Path> {
        let directory = path
            .parent()
            .ok_or_else(|| anyhow!("bucket key has no directory: {}", path.display()))?;
        let durable = || {
            self.directories
                .lock()
                .unwrap_or_else(|error| error.into_inner())
        };
        if durable().contains(directory) && directory.is_dir() {
            return Ok(directory);
        }
        // The bucket itself is never created here: if it is gone, its disk is
        // perhaps not mounted. Below it, not only what is missing: a process
        // that was killed can have created the others without a sync.
        let below: Vec<&Path> = directory
            .ancestors()
            .take_while(|level| *level != self.root)
            .collect();
        for level in below.into_iter().rev() {
            create_dir(level)?;
        }
        durable().insert(directory.to_path_buf());
        Ok(directory)
    }

    fn lock(&self) -> Result<FileLock> {
        FileLock::acquire(&self.lock_path())
    }
}

impl ObjectStore for FsObjectStore {
    fn backend_name(&self) -> &'static str {
        "filesystem"
    }

    fn describe(&self) -> String {
        self.root.display().to_string()
    }

    fn put_immutable(&self, key: &str, data: &[u8]) -> Result<bool> {
        let path = self.object_path(key)?;
        // Before the write, because a retry finds most of its objects there.
        if self.exists(key)? {
            return Ok(false);
        }
        let mut object = Prepared::write(&path, self.directory_of(&path)?, data)?;
        // Under the bucket lock, so "does it exist" and "name it" cannot be
        // split by another writer: two servers sharing a directory bucket must
        // not both believe they created the same WAL entry.
        let lock = self.lock()?;
        if path.exists() {
            drop(lock);
            self.exists(key)?;
            return Ok(false);
        }
        object.name()?;
        drop(lock);
        object.settle()?;
        Ok(true)
    }

    fn exists(&self, key: &str) -> Result<bool> {
        // No lock: a key that exists never stops existing, and a key being
        // written is only ever written once, so the answer is stable in the one
        // direction the caller acts on.
        let path = self.object_path(key)?;
        match fs::File::open(&path) {
            Ok(file) => settle_open(&path, &file).map(|()| true),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
            Err(err) => Err(anyhow!("open {}: {err}", path.display())),
        }
    }

    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        read_object(&self.object_path(key)?)
    }

    fn get_with_etag(&self, key: &str) -> Result<Option<(Vec<u8>, String)>> {
        Ok(self.get(key)?.map(|bytes| {
            let etag = content_etag(&bytes);
            (bytes, etag)
        }))
    }

    fn put_overwrite(&self, key: &str, data: &[u8]) -> Result<String> {
        let path = self.object_path(key)?;
        let mut object = Prepared::write(&path, self.directory_of(&path)?, data)?;
        let lock = self.lock()?;
        object.name()?;
        drop(lock);
        object.settle()?;
        Ok(content_etag(data))
    }

    fn compare_and_put(
        &self,
        key: &str,
        data: &[u8],
        expected: Option<&str>,
    ) -> std::result::Result<String, CasError> {
        let path = self.object_path(key)?;
        let mut object = Prepared::write(&path, self.directory_of(&path)?, data)?;
        let lock = self.lock()?;

        let current = match fs::read(&path) {
            Ok(bytes) => Some(content_etag(&bytes)),
            Err(err) if err.kind() == ErrorKind::NotFound => None,
            Err(err) => return Err(anyhow!("read {}: {err}", path.display()).into()),
        };
        if current.as_deref() != expected {
            return Err(CasError::Conflict);
        }

        object.name()?;
        drop(lock);
        object.settle()?;
        Ok(content_etag(data))
    }

    fn list_prefix(&self, prefix: &str) -> Result<Vec<String>> {
        validate_prefix(prefix)?;
        let mut keys = Vec::new();
        let _: ControlFlow<()> = visit_fs_keys(&self.root, &self.root, &mut |key| {
            if key.starts_with(prefix) {
                keys.push(key);
            }
            ControlFlow::Continue(())
        })?;
        keys.sort();
        Ok(keys)
    }

    fn any_key_after(&self, after: &str) -> Result<Option<String>> {
        let found = visit_fs_keys(&self.root, &self.root, &mut |key| match *key > *after {
            true => ControlFlow::Break(key),
            false => ControlFlow::Continue(()),
        })?;
        Ok(found.break_value())
    }

    fn delete(&self, key: &str) -> Result<()> {
        self.delete_all(std::slice::from_ref(&key.to_string()))
    }

    fn delete_all(&self, keys: &[String]) -> Result<()> {
        let mut directories = BTreeSet::new();
        for key in keys {
            let path = self.object_path(key)?;
            let lock = self.lock()?;
            match disk::remove(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => return Err(anyhow!("delete {}: {err}", path.display())),
            }
            drop(lock);
            // Also for a missing key: perhaps an earlier call was interrupted.
            directories.extend(path.parent().map(Path::to_path_buf));
        }
        for directory in directories {
            if directory.is_dir() {
                sync_dir(&directory)?;
            }
        }
        Ok(())
    }
}

/// Give each key below `dir` to `visit`, in no order, until it breaks.
fn visit_fs_keys<B>(
    dir: &Path,
    root: &Path,
    visit: &mut impl FnMut(String) -> ControlFlow<B>,
) -> Result<ControlFlow<B>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(ControlFlow::Continue(())),
        Err(err) => return Err(anyhow!("read directory {}: {err}", dir.display())),
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => return Err(anyhow!("read directory {}: {err}", dir.display())),
        };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // Match only the temporary suffix emitted by write_atomic. Workspace
        // names may contain ".tmp-" anywhere in the stem.
        let temporary = name
            .rsplit_once(".tmp-")
            .and_then(|(_, suffix)| suffix.split_once('-'))
            .is_some_and(|(pid, serial)| {
                pid.parse::<u32>().is_ok() && serial.parse::<u64>().is_ok()
            });
        let path = entry.path();
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => return Err(anyhow!("inspect {}: {err}", path.display())),
        };
        if name == ".tandem-bucket-lock" || (!file_type.is_dir() && temporary) {
            continue;
        }
        let visited = if file_type.is_dir() {
            visit_fs_keys(&path, root, visit)?
        } else {
            let relative = path
                .strip_prefix(root)
                .with_context(|| format!("relative path for {}", path.display()))?;
            let key = relative
                .iter()
                .map(|component| component.to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            visit(key)
        };
        if visited.is_break() {
            return Ok(visited);
        }
    }
    Ok(ControlFlow::Continue(()))
}

/// Advisory `flock` held for the lifetime of the value. Released by the kernel
/// if the process dies, so a crash mid-CAS cannot wedge the bucket.
struct FileLock {
    file: fs::File,
}

impl FileLock {
    fn acquire(path: &Path) -> Result<Self> {
        use std::os::unix::io::AsRawFd as _;
        let file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("open bucket lock {}", path.display()))?;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc != 0 {
            bail!(
                "lock bucket {}: {}",
                path.display(),
                std::io::Error::last_os_error()
            );
        }
        #[cfg(test)]
        disk::journal::record(disk::journal::Op::Lock);
        Ok(Self { file })
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd as _;
        #[cfg(test)]
        disk::journal::record(disk::journal::Op::Unlock);
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(test)]
mod tests;
