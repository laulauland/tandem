//! Whether the local cache of a repository can be trusted.
//!
//! The cache is written without a disk sync, because the bucket has everything
//! that a client was told. A killed process loses nothing by that: the kernel
//! still has the writes. But a power loss can leave files that are empty, cut
//! or old, in any mixture, and nothing in the cache would show it. So a mark in
//! the directory says who wrote there last. It is synced before the first other
//! write, and only then.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::disk;

/// The name of the mark in the directory of the cache.
pub const CACHE_MARK: &str = ".tandem-cache";

/// The system that holds the writes which are not on the disk yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Host {
    /// This process.
    session: String,
    /// This run of the kernel, if the system can tell.
    boot: Option<String>,
    /// This mount of the file system. One kernel can detach a disk before all
    /// is written, or get an older copy of it, and mount it again.
    mount: Option<u64>,
}

impl Host {
    fn of(directory: &Path) -> Self {
        static SESSION: OnceLock<String> = OnceLock::new();
        let session = SESSION.get_or_init(|| {
            let started = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default();
            format!("{}-{}", std::process::id(), started.as_nanos())
        });
        Self {
            session: session.clone(),
            boot: boot(),
            mount: mount(directory),
        }
    }
}

#[cfg(target_os = "linux")]
fn boot() -> Option<String> {
    let id = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let id = id.trim();
    (!id.is_empty()).then(|| id.to_string())
}

/// The ID that the kernel never gives a second time. Linux has it since 6.8.
#[cfg(target_os = "linux")]
fn mount(directory: &Path) -> Option<u64> {
    use rustix::fs::{statx, AtFlags, StatxFlags, CWD};
    const STATX_MNT_ID_UNIQUE: u32 = 0x4000;
    let mask = StatxFlags::from_bits_retain(STATX_MNT_ID_UNIQUE);
    let answer = statx(CWD, directory, AtFlags::empty(), mask).ok()?;
    (answer.stx_mask & STATX_MNT_ID_UNIQUE != 0).then_some(answer.stx_mnt_id)
}

#[cfg(not(target_os = "linux"))]
fn boot() -> Option<String> {
    None
}

#[cfg(not(target_os = "linux"))]
fn mount(_: &Path) -> Option<u64> {
    None
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Mark {
    /// The host that writes, or `None` after a stop with everything on the disk.
    writer: Option<Host>,
    /// The cache comes from a release without marks. That release could leave
    /// the only copy of an object in it.
    inherited: bool,
}

/// What is in the directory of a cache.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Found {
    Nothing,
    CacheWithoutMark,
    UnreadableMark,
    Marked(Mark),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Decision {
    /// Use the cache as it is.
    Trust,
    /// Use the cache, after this mark is on the disk.
    TrustAfter(Mark),
    Refuse(UntrustedCache),
}

/// The cache may differ from what was written to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UntrustedCache {
    pub reason: &'static str,
    /// Whether the cache can have the only copy of an object.
    pub irreplaceable: bool,
}

impl std::fmt::Display for UntrustedCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the local cache is not trusted: {}", self.reason)
    }
}

impl std::error::Error for UntrustedCache {}

fn decide(found: Found, host: &Host) -> Decision {
    let opened = |inherited| Mark {
        writer: Some(host.clone()),
        inherited,
    };
    let mark = match found {
        Found::Nothing => return Decision::TrustAfter(opened(false)),
        Found::CacheWithoutMark => return Decision::TrustAfter(opened(true)),
        Found::UnreadableMark => {
            return Decision::Refuse(UntrustedCache {
                reason: "its mark is not readable",
                irreplaceable: true,
            })
        }
        Found::Marked(mark) => mark,
    };
    let Some(writer) = &mark.writer else {
        return Decision::TrustAfter(opened(mark.inherited));
    };
    let reason = if writer == host {
        return Decision::Trust;
    } else if host.boot.is_none() || host.mount.is_none() {
        "the last server did not stop cleanly, and this system cannot tell if it restarted since"
    } else if writer.boot != host.boot {
        "the last server did not stop cleanly, and the system restarted since"
    } else if writer.mount != host.mount {
        "the last server did not stop cleanly, and its file system was mounted again since"
    } else {
        // Written again, so that this process can note its own clean stop.
        return Decision::TrustAfter(opened(mark.inherited));
    };
    Decision::Refuse(UntrustedCache {
        reason,
        irreplaceable: mark.inherited,
    })
}

fn find(repo: &Path) -> Result<Found> {
    let path = repo.join(CACHE_MARK);
    match fs::read(&path) {
        Ok(bytes) => {
            Ok(serde_json::from_slice(&bytes).map_or(Found::UnreadableMark, Found::Marked))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(if repo.join(".jj").exists() {
            Found::CacheWithoutMark
        } else {
            Found::Nothing
        }),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

fn write(repo: &Path, mark: &Mark, sync: bool) -> Result<()> {
    let path = repo.join(CACHE_MARK);
    let temporary = repo.join(format!("{CACHE_MARK}.new"));
    let write = || -> Result<()> {
        // A killed process can have left it.
        match disk::remove(&temporary) {
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
        let file = disk::create(&temporary, &serde_json::to_vec(mark)?, 0o666)?;
        if sync {
            disk::sync_file(&temporary, &file)?;
        }
        disk::rename(&temporary, &path)?;
        if sync {
            disk::sync_dir(repo)?;
        }
        Ok(())
    };
    write().with_context(|| format!("write {}", path.display()))
}

/// Call this before anything reads or writes the cache in `repo`. Fails with
/// [`UntrustedCache`] if nobody may use it.
pub fn enter_cache(repo: &Path) -> Result<()> {
    match decide(find(repo)?, &Host::of(repo)) {
        Decision::Trust => Ok(()),
        Decision::TrustAfter(mark) => write(repo, &mark, true),
        Decision::Refuse(reason) => Err(reason.into()),
    }
}

/// Note that all caches of this process are complete on the disk, so that the
/// next server trusts them also after a restart of the system. `repos` are on
/// the file system of `root`. Nothing may write to a cache any more, and this
/// process has the root: see [`hold_cache_root`](crate::hold_cache_root).
///
/// Gives the number of noted caches. It is not an error to stop without this
/// call: the next server then builds the caches again if it must.
pub fn mark_clean_stop(root: &Path, repos: &[PathBuf]) -> Result<usize> {
    let mut open = Vec::new();
    for repo in repos {
        let host = Host::of(repo);
        if let Found::Marked(mark) = find(repo)? {
            let mine = mark.writer.as_ref() == Some(&host);
            if mine && host.mount == mount(root) {
                open.push((repo, mark));
            }
        }
    }
    if open.is_empty() || !sync_file_system(root)? {
        return Ok(0);
    }
    for (repo, mark) in &open {
        let stopped = Mark {
            writer: None,
            inherited: mark.inherited,
        };
        write(repo, &stopped, false)?;
    }
    sync_file_system(root)?;
    Ok(open.len())
}

fn sync_file_system(root: &Path) -> Result<bool> {
    disk::sync_file_system(root)
        .with_context(|| format!("sync the file system of {}", root.display()))
}

#[cfg(test)]
mod tests;
