//! A content-addressed disk cache for the immutable half of the HTTP API.
//!
//! Objects, operations and views are named by a hash of what they contain, so
//! an id can only ever mean one sequence of bytes. That is the whole reason
//! this file can be as short as it is: there is no invalidation, no expiry and
//! no coherence protocol, because a key never comes to mean something else.
//! Fetching an id once per machine is therefore always correct.
//!
//! Two rules keep the cache from being able to hurt anything.
//!
//! First, it is never load-bearing. Every `get` returns `Option`, never
//! `Result`: a missing entry, an unreadable directory and a corrupt file are
//! all the same answer — "ask the server" — and none of them reaches the
//! caller as an error. A cache that can fail a read is a second source of
//! truth, and the design doc has exactly one.
//!
//! Second, an entry proves itself before it is believed. Operation ids come
//! from a hash over a *decoded* struct, so an id cannot always be checked
//! against raw bytes. Instead each entry carries a checksum over its name and
//! its bytes. That catches what a local cache actually suffers: a truncated
//! file, a half-written entry, bit rot, an entry moved to another name.
//!
//! # Who shares what
//!
//! All tandem processes of one OS user share the directory. Inside it, each
//! server URL, which includes the repository path, has a scope of its own. A
//! hit in the scope of one repository therefore says nothing about any other,
//! and a repository can only be asked about through a client that passed that
//! repository's authorized handshake.
//!
//! The tandem identity is not part of the scope. Everybody who may read a
//! repository may read all of it, so agents with different identities on one
//! machine can share, and the OS user can open every file here anyway. For the
//! same reason, revoking a user on the server does not take back what is
//! already on their disk. Directories are private to the OS user.

mod sweep;

use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crate::env::flag_enabled;
use jj_tandem_protocol::hex::to_hex;

/// Where the cache lives. Set it to bake a warm cache into an image, or to
/// give one machine's agents a cache directory of their own.
pub const CACHE_DIR_ENV: &str = "TANDEM_CACHE_DIR";

/// Turns the cache off entirely. The in-process test suites set it: they hold
/// many clients of many servers in one address space, and an oracle that
/// asserts a byte came back *over the wire* must not be answered from disk.
pub const CACHE_DISABLE_ENV: &str = "TANDEM_DISABLE_CACHE";

/// How many bytes the cache may take, over all servers and repositories.
pub const CACHE_MAX_BYTES_ENV: &str = "TANDEM_CACHE_MAX_BYTES";

const DEFAULT_MAX_BYTES: u64 = 5 * 1024 * 1024 * 1024;

/// Everything here lives below this directory of the root, so that a root
/// which also holds other files never loses one of them to a sweep. The number
/// is the layout and entry format version.
const LAYOUT_DIR: &str = "objects-v2";

/// An entry read less often than this loses at most this much of its age. It
/// keeps a hot entry from costing a metadata write per read.
const TOUCH_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Namespace for cached operations. Objects use `wire::kind_name`, which never
/// produces this or `NAMESPACE_VIEW`.
pub const NAMESPACE_OPERATION: &str = "op";
/// Namespace for cached views.
pub const NAMESPACE_VIEW: &str = "view";
/// The kind name of commits, as `wire::kind_name` gives it.
pub(crate) const NAMESPACE_COMMIT: &str = "commit";

const MAGIC: &[u8; 8] = b"tdmcache";
const FORMAT_VERSION: u8 = 2;
const CHECKSUM_LEN: usize = 16;
const HEADER_LEN: usize = MAGIC.len() + 1 + CHECKSUM_LEN;

/// What an entry with this much data takes of the cache.
pub(crate) fn entry_size(data_len: usize) -> u64 {
    sweep::on_disk((HEADER_LEN + data_len) as u64)
}

/// The cache directory of this machine's user. Reads and writes go through
/// the scope of one repository.
#[derive(Debug)]
pub struct DiskCache {
    root: PathBuf,
    sweeper: sweep::Sweeper,
}

/// The part of the cache that belongs to one repository on one server.
#[derive(Debug, Clone)]
pub struct RepositoryCache {
    cache: Arc<DiskCache>,
    dir: PathBuf,
}

impl DiskCache {
    pub fn open(root: impl Into<PathBuf>) -> Self {
        Self::with_max_bytes(root, DEFAULT_MAX_BYTES)
    }

    pub fn with_max_bytes(root: impl Into<PathBuf>, max_bytes: u64) -> Self {
        let root = root.into();
        Self {
            sweeper: sweep::Sweeper::new(root.join(LAYOUT_DIR), max_bytes),
            root,
        }
    }

    /// The cache this process should use, or `None` if it has none: either it
    /// was switched off, or there is nowhere on this machine to put one.
    pub fn from_environment() -> Option<Arc<Self>> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// The same decision, over a supplied environment.
    ///
    /// Tests take this path instead of setting variables: the suites run many
    /// threads, and `setenv` racing `getenv` is a data race whatever the value
    /// is.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Option<Arc<Self>> {
        // "Set but empty" is unset: an empty `TANDEM_CACHE_DIR` means "I did
        // not set this", not "cache in the current directory".
        let lookup = |name: &str| lookup(name).filter(|value| !value.trim().is_empty());
        if flag_enabled(lookup(CACHE_DISABLE_ENV).as_deref()) {
            return None;
        }
        let max_bytes = match lookup(CACHE_MAX_BYTES_ENV) {
            None => DEFAULT_MAX_BYTES,
            Some(raw) => raw.trim().parse().unwrap_or_else(|_| {
                tracing::warn!(
                    env = CACHE_MAX_BYTES_ENV,
                    value = %raw,
                    "ignoring a cache size that is not a number of bytes"
                );
                DEFAULT_MAX_BYTES
            }),
        };
        if max_bytes == 0 {
            return None;
        }
        resolve_root(lookup).map(|root| Arc::new(Self::with_max_bytes(root, max_bytes)))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn max_bytes(&self) -> u64 {
        self.sweeper.max_bytes()
    }

    /// The scope of the repository at `url`.
    pub fn repository(self: &Arc<Self>, url: &str) -> RepositoryCache {
        RepositoryCache {
            dir: self.root.join(LAYOUT_DIR).join(scope_name(url)),
            cache: self.clone(),
        }
    }
}

impl RepositoryCache {
    pub fn max_bytes(&self) -> u64 {
        self.cache.max_bytes()
    }

    /// The bytes stored under `(namespace, id)`, if they are there and intact.
    ///
    /// A corrupt entry is deleted on the way out, so the refetch that follows
    /// also repairs the cache rather than tripping over the same file forever.
    pub fn get(&self, namespace: &str, id: &[u8]) -> Option<Vec<u8>> {
        let path = self.entry_path(namespace, id)?;
        let raw = match read_entry(&path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
            Err(err) => {
                tracing::debug!(path = %path.display(), error = %err, "cache read failed");
                return None;
            }
        };

        match decode_entry(namespace, id, raw) {
            Some(data) => Some(data),
            None => {
                tracing::warn!(
                    path = %path.display(),
                    "discarding a corrupt cache entry; refetching from the server"
                );
                let _ = fs::remove_file(&path);
                None
            }
        }
    }

    /// Whether there is an entry under `(namespace, id)`, without reading it.
    ///
    /// Good enough to decide what to fetch ahead of time. Whoever then needs
    /// the bytes calls `get`, which finds out if they are corrupt.
    pub fn probably_contains(&self, namespace: &str, id: &[u8]) -> bool {
        let Some(path) = self.entry_path(namespace, id) else {
            return false;
        };
        let Ok(metadata) = fs::metadata(&path) else {
            return false;
        };
        if is_stale(&metadata) {
            // The entry is about to be needed; keep a sweep from taking it.
            if let Ok(file) = fs::File::open(&path) {
                touch(&file);
            }
        }
        metadata.is_file() && metadata.len() >= HEADER_LEN as u64
    }

    /// Store bytes under `(namespace, id)`. Most callers ignore the error: a
    /// cache that cannot be written is a slower machine, not a broken one.
    ///
    /// The caller has checked that the bytes belong to the id.
    pub(crate) fn put(&self, namespace: &str, id: &[u8], data: &[u8]) -> std::io::Result<()> {
        let path = self.entry_path(namespace, id).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "unsafe cache key")
        })?;
        // Content-addressed, so an entry that is already there is already
        // right, unless it was cut off. Skipping the rewrite keeps a hot read
        // path off the disk.
        if self.probably_contains(namespace, id) {
            return Ok(());
        }
        let size = entry_size(data.len());
        if size > sweep::target(self.cache.max_bytes()) {
            // A sweep would throw out everything else, and then this.
            return Err(std::io::Error::new(
                std::io::ErrorKind::FileTooLarge,
                "the object is too large for the cache",
            ));
        }
        let entry = encode_entry(namespace, id, data);
        write_atomic(&path, &entry).inspect_err(|err| {
            tracing::debug!(path = %path.display(), error = %err, "cache write failed");
        })?;
        self.cache.sweeper.wrote(size);
        Ok(())
    }

    /// Remove an entry that is intact but of no use, so that `put` can replace
    /// it.
    pub(crate) fn discard(&self, namespace: &str, id: &[u8]) {
        if let Some(path) = self.entry_path(namespace, id) {
            let _ = fs::remove_file(path);
        }
    }

    /// `<namespace>/<first two hex digits>/<rest>` below the scope.
    ///
    /// The two-digit fanout is git's, for the same reason: a flat directory of
    /// every blob a repo has ever had is slow to walk on every filesystem that
    /// has an opinion about it.
    fn entry_path(&self, namespace: &str, id: &[u8]) -> Option<PathBuf> {
        if !is_safe_namespace(namespace) || id.is_empty() {
            tracing::debug!(namespace, "refusing an unsafe cache key");
            return None;
        }
        let hex = to_hex(id);
        let dir = self.dir.join(namespace);
        Some(if hex.len() > 2 {
            dir.join(&hex[..2]).join(&hex[2..])
        } else {
            dir.join(&hex)
        })
    }
}

/// A directory name for a repository URL. URLs that differ only in the case of
/// the host, a default port or a final slash name the same repository.
fn scope_name(url: &str) -> String {
    use blake2::Digest as _;
    let normalized = reqwest::Url::parse(url).map_or_else(|_| url.to_string(), String::from);
    let digest = blake2::Blake2b512::digest(normalized.trim_end_matches('/'));
    to_hex(&digest[..16])
}

// ─── Entry format ─────────────────────────────────────────────────────────────

fn encode_entry(namespace: &str, id: &[u8], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + data.len());
    out.extend_from_slice(MAGIC);
    out.push(FORMAT_VERSION);
    out.extend_from_slice(&checksum(namespace, id, data));
    out.extend_from_slice(data);
    out
}

/// The payload of a well-formed entry whose checksum still matches, or `None`
/// for anything else — a truncated file, a foreign file, a future format, a
/// flipped bit.
fn decode_entry(namespace: &str, id: &[u8], mut raw: Vec<u8>) -> Option<Vec<u8>> {
    if raw.len() < HEADER_LEN {
        return None;
    }
    if raw[..MAGIC.len()] != *MAGIC || raw[MAGIC.len()] != FORMAT_VERSION {
        return None;
    }
    let stored = &raw[MAGIC.len() + 1..HEADER_LEN];
    if stored != checksum(namespace, id, &raw[HEADER_LEN..]) {
        return None;
    }
    raw.drain(..HEADER_LEN);
    Some(raw)
}

fn checksum(namespace: &str, id: &[u8], data: &[u8]) -> [u8; CHECKSUM_LEN] {
    use blake2::Digest as _;
    let mut hasher = blake2::Blake2b512::new();
    for part in [namespace.as_bytes(), id] {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part);
    }
    hasher.update(data);
    let digest = hasher.finalize();
    let mut out = [0u8; CHECKSUM_LEN];
    out.copy_from_slice(&digest[..CHECKSUM_LEN]);
    out
}

// ─── Disk ─────────────────────────────────────────────────────────────────────

fn read_entry(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut file = fs::File::open(path)?;
    let metadata = file.metadata()?;
    let mut raw = Vec::with_capacity(metadata.len() as usize);
    file.read_to_end(&mut raw)?;
    if is_stale(&metadata) {
        touch(&file);
    }
    Ok(raw)
}

/// The modification time is when an entry was last used, which is what a sweep
/// sorts by. The access time would be free, but many mounts do not keep it.
fn is_stale(metadata: &fs::Metadata) -> bool {
    metadata
        .modified()
        .is_ok_and(|modified| match modified.elapsed() {
            Ok(age) => age > TOUCH_INTERVAL,
            Err(in_the_future) => in_the_future.duration() > TOUCH_INTERVAL,
        })
}

/// Best effort: a cache baked into a read-only image has no use for this.
fn touch(file: &fs::File) {
    let _ = file.set_modified(SystemTime::now());
}

/// Write through a temporary file and rename it into place.
///
/// Writers do not wait for each other: keys are content hashes, so two writers
/// of one key write identical bytes, and the rename means a reader sees either
/// nothing or the whole entry. The temporary name is random, because writers in
/// two containers over one volume can have the same process id.
///
/// The lock on the temporary file says that its writer is alive; the system
/// drops it with the process. A sweep can take the file before it is locked,
/// or its directory while that is still empty, so a write is tried twice.
fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;

    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("cache entry path has no parent"))?;
    twice_if_not_found(|| {
        create_private_dirs(parent)?;
        let mut file = tempfile::Builder::new()
            .prefix(sweep::TEMP_PREFIX)
            .tempfile_in(parent)?;
        // Where files cannot be locked, no sweep runs either.
        let _ = file.as_file().try_lock();
        file.write_all(data)?;
        file.persist(path)?;
        Ok(())
    })
}

fn twice_if_not_found<T>(mut attempt: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    match attempt() {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => attempt(),
        result => result,
    }
}

fn create_private_dirs(path: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(path)
}

// ─── Location ─────────────────────────────────────────────────────────────────

/// Where the cache goes: the override first, then the XDG cache home, then the
/// conventional place inside a home directory. A machine with none of the
/// three has nowhere durable to write, so it gets no cache at all rather than
/// a directory somebody has to find later.
pub fn resolve_root(lookup: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if let Some(dir) = lookup(CACHE_DIR_ENV) {
        return Some(PathBuf::from(dir));
    }
    if let Some(xdg) = lookup("XDG_CACHE_HOME") {
        return Some(PathBuf::from(xdg).join("tandem"));
    }
    if let Some(home) = lookup("HOME") {
        return Some(PathBuf::from(home).join(".cache").join("tandem"));
    }
    None
}

/// A namespace becomes one path segment, and the kind half of a cache key is
/// whatever the caller passed. Nothing in the tree passes anything but a fixed
/// string, and this is why it can stay that way.
fn is_safe_namespace(namespace: &str) -> bool {
    !namespace.is_empty()
        && namespace
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup_from(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let owned: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name: &str| {
            owned
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        }
    }

    fn repository(root: &Path) -> RepositoryCache {
        Arc::new(DiskCache::open(root)).repository("http://forge/repos/a")
    }

    #[test]
    fn an_entry_reads_back_byte_identical() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let cache = repository(tmp.path());

        cache.put("file", b"\x01\x02\x03", b"hello").unwrap();
        assert_eq!(
            cache.get("file", b"\x01\x02\x03").as_deref(),
            Some(&b"hello"[..])
        );
    }

    #[test]
    fn a_missing_entry_is_a_miss_and_not_an_error() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let cache = repository(tmp.path());
        assert_eq!(cache.get("file", b"\xaa\xbb"), None);
    }

    #[test]
    fn the_kind_is_part_of_the_key() {
        // A file and a symlink can hash to the same git object id, because both
        // are stored as plain blobs. Serving one for the other would be silent
        // corruption, so the namespace has to separate them.
        let tmp = tempfile::tempdir().expect("temp dir");
        let cache = repository(tmp.path());

        cache.put("file", b"\x01", b"contents").unwrap();
        cache.put("symlink", b"\x01", b"target").unwrap();

        assert_eq!(
            cache.get("file", b"\x01").as_deref(),
            Some(&b"contents"[..])
        );
        assert_eq!(
            cache.get("symlink", b"\x01").as_deref(),
            Some(&b"target"[..])
        );
    }

    #[test]
    fn a_corrupt_entry_is_detected_and_dropped() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let cache = repository(tmp.path());
        cache
            .put("tree", b"\x10\x20", b"the original bytes")
            .unwrap();

        let path = cache.entry_path("tree", b"\x10\x20").expect("entry path");
        let mut raw = fs::read(&path).expect("read the entry");
        let last = raw.len() - 1;
        raw[last] ^= 0xff;
        fs::write(&path, &raw).expect("corrupt the entry");

        assert_eq!(cache.get("tree", b"\x10\x20"), None, "corruption must miss");
        assert!(!path.exists(), "a corrupt entry must be removed, not kept");

        // And the cache repairs itself: the refetch that follows a miss writes
        // the entry again.
        cache
            .put("tree", b"\x10\x20", b"the original bytes")
            .unwrap();
        assert_eq!(
            cache.get("tree", b"\x10\x20").as_deref(),
            Some(&b"the original bytes"[..])
        );
    }

    #[test]
    fn a_truncated_entry_is_a_miss() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let cache = repository(tmp.path());
        cache.put("commit", b"\x33", b"0123456789").unwrap();

        let path = cache.entry_path("commit", b"\x33").expect("entry path");
        let raw = fs::read(&path).expect("read the entry");
        fs::write(&path, &raw[..raw.len() - 4]).expect("truncate the entry");

        assert_eq!(cache.get("commit", b"\x33"), None);
    }

    #[test]
    fn an_entry_that_was_cut_off_is_written_again() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let cache = repository(tmp.path());
        cache.put("operation", b"\x44", b"0123456789").unwrap();
        let path = cache.entry_path("operation", b"\x44").expect("entry path");
        fs::write(&path, b"").expect("truncate the entry");

        cache.put("operation", b"\x44", b"0123456789").unwrap();
        let data = cache.get("operation", b"\x44");
        assert_eq!(data.as_deref(), Some(&b"0123456789"[..]));
    }

    #[test]
    fn a_foreign_file_in_the_cache_is_a_miss() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let cache = repository(tmp.path());
        let path = cache.entry_path("op", b"\x44\x55").expect("entry path");
        fs::create_dir_all(path.parent().unwrap()).expect("create the entry directory");
        fs::write(&path, b"something else entirely").expect("write a foreign file");

        assert_eq!(cache.get("op", b"\x44\x55"), None);
    }

    #[test]
    fn an_entry_of_another_format_version_is_a_miss() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let cache = repository(tmp.path());
        cache.put("file", b"\x01\x02", b"payload").unwrap();
        let path = cache.entry_path("file", b"\x01\x02").unwrap();
        let mut raw = fs::read(&path).unwrap();
        raw[MAGIC.len()] = FORMAT_VERSION + 1;
        fs::write(&path, &raw).unwrap();
        assert_eq!(cache.get("file", b"\x01\x02"), None);
    }

    #[test]
    fn entries_fan_out_by_the_first_byte_of_the_id() {
        let cache = repository(Path::new("/cache"));
        let path = cache.entry_path("a_kind-2", b"\xab\xcd\xef").unwrap();
        assert!(path.ends_with("a_kind-2/ab/cdef"), "{}", path.display());
    }

    #[test]
    fn a_vanished_directory_is_tried_once_more_and_other_errors_are_not() {
        use std::io::ErrorKind;
        let attempts = |results: &[Result<u8, ErrorKind>]| {
            let mut left = results.iter();
            let result = twice_if_not_found(|| left.next().unwrap().map_err(Into::into));
            let used = results.len() - left.len();
            (result.map_err(|error| error.kind()), used)
        };
        let gone = Err(ErrorKind::NotFound);
        let denied = Err(ErrorKind::PermissionDenied);
        assert_eq!(attempts(&[Ok(1), Ok(2)]), (Ok(1), 1));
        assert_eq!(attempts(&[gone, Ok(2)]), (Ok(2), 2));
        assert_eq!(attempts(&[gone, gone, Ok(3)]), (gone, 2));
        assert_eq!(attempts(&[denied, Ok(2)]), (denied, 1));
    }

    #[test]
    fn an_empty_payload_round_trips() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let cache = repository(tmp.path());
        cache.put("file", b"\x99", b"").unwrap();
        assert_eq!(cache.get("file", b"\x99").as_deref(), Some(&b""[..]));
    }

    #[test]
    fn an_unsafe_namespace_is_refused_rather_than_joined() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let cache = repository(tmp.path());
        for namespace in ["", "..", "a/b", "../escape", "a\\b"] {
            assert!(
                cache.entry_path(namespace, b"\x01").is_none(),
                "namespace {namespace:?} must be refused"
            );
            assert!(cache.put(namespace, b"\x01", b"payload").is_err());
            assert_eq!(cache.get(namespace, b"\x01"), None);
        }
    }

    #[test]
    fn an_object_that_no_sweep_could_keep_is_not_stored() {
        let tmp = tempfile::tempdir().expect("temp dir");
        // Three quarters are three blocks.
        let cache = Arc::new(DiskCache::with_max_bytes(tmp.path(), 4 * 4096))
            .repository("http://forge/repos/a");
        let largest = 3 * 4096 - HEADER_LEN;
        cache.put("file", b"\x01\x02", &vec![1; largest]).unwrap();
        let error = cache
            .put("file", b"\x01\x03", &vec![1; largest + 1])
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::FileTooLarge);
        assert!(cache.probably_contains("file", b"\x01\x02"));
        assert!(!cache.probably_contains("file", b"\x01\x03"));
    }

    #[test]
    fn the_size_of_an_entry_is_what_its_file_takes() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let cache = repository(tmp.path());
        for len in [0, 1, 4096 - HEADER_LEN, 4096 - HEADER_LEN + 1, 9000] {
            let id = (len as u32).to_be_bytes();
            cache.put("file", &id, &vec![7; len]).unwrap();
            let file = fs::metadata(cache.entry_path("file", &id).unwrap()).unwrap();
            assert_eq!(entry_size(len), file.len().next_multiple_of(4096));
        }
    }

    #[test]
    fn two_writers_of_one_key_leave_one_good_entry() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let cache = repository(tmp.path());
        std::thread::scope(|scope| {
            for _ in 0..8 {
                let cache = cache.clone();
                scope.spawn(move || cache.put("file", b"\x07", b"identical bytes").unwrap());
            }
        });
        assert_eq!(
            cache.get("file", b"\x07").as_deref(),
            Some(&b"identical bytes"[..])
        );
    }

    #[test]
    fn no_temp_files_are_left_behind() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let cache = repository(tmp.path());
        cache.put("file", b"\x01\x02", b"payload").unwrap();
        let dir = cache
            .entry_path("file", b"\x01\x02")
            .expect("entry path")
            .parent()
            .expect("entry directory")
            .to_path_buf();
        let names: Vec<String> = fs::read_dir(&dir)
            .expect("read the entry directory")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 1, "unexpected files in the cache: {names:?}");
        assert!(
            !names[0].starts_with(sweep::TEMP_PREFIX),
            "temp file left behind: {names:?}"
        );
    }

    #[test]
    fn the_location_override_wins_over_every_default() {
        let root = resolve_root(lookup_from(&[
            (CACHE_DIR_ENV, "/baked/into/the/image"),
            ("XDG_CACHE_HOME", "/home/someone/.cache"),
            ("HOME", "/home/someone"),
        ]));
        assert_eq!(root, Some(PathBuf::from("/baked/into/the/image")));
    }

    #[test]
    fn without_an_override_the_cache_home_is_used() {
        let root = resolve_root(lookup_from(&[
            ("XDG_CACHE_HOME", "/home/someone/.cache"),
            ("HOME", "/home/someone"),
        ]));
        assert_eq!(root, Some(PathBuf::from("/home/someone/.cache/tandem")));
    }

    #[test]
    fn without_a_cache_home_the_home_directory_is_used() {
        let root = resolve_root(lookup_from(&[("HOME", "/home/someone")]));
        assert_eq!(root, Some(PathBuf::from("/home/someone/.cache/tandem")));
    }

    #[test]
    fn a_machine_with_no_home_gets_no_cache() {
        assert_eq!(resolve_root(lookup_from(&[])), None);
        assert!(DiskCache::from_lookup(lookup_from(&[])).is_none());
    }

    #[test]
    fn the_kill_switch_wins_over_the_location() {
        let cache = DiskCache::from_lookup(lookup_from(&[
            (CACHE_DIR_ENV, "/somewhere"),
            (CACHE_DISABLE_ENV, "1"),
        ]));
        assert!(cache.is_none());

        let still_on = DiskCache::from_lookup(lookup_from(&[
            (CACHE_DIR_ENV, "/somewhere"),
            (CACHE_DISABLE_ENV, "0"),
        ]));
        assert_eq!(
            still_on.map(|c| c.root().to_path_buf()),
            Some(PathBuf::from("/somewhere"))
        );
    }

    #[test]
    fn an_empty_variable_is_not_set() {
        let cache = DiskCache::from_lookup(lookup_from(&[
            (CACHE_DIR_ENV, " "),
            ("XDG_CACHE_HOME", ""),
            ("HOME", "/home/someone"),
        ]));
        assert_eq!(
            cache.map(|cache| cache.root().to_path_buf()),
            Some(PathBuf::from("/home/someone/.cache/tandem"))
        );
    }

    #[test]
    fn the_size_comes_from_the_environment() {
        let size = |raw: Option<&str>| {
            let mut pairs = vec![(CACHE_DIR_ENV, "/somewhere")];
            pairs.extend(raw.map(|raw| (CACHE_MAX_BYTES_ENV, raw)));
            DiskCache::from_lookup(lookup_from(&pairs)).map(|cache| cache.max_bytes())
        };
        assert_eq!(size(None), Some(5_368_709_120));
        assert_eq!(size(Some(" 1000 ")), Some(1000));
        assert_eq!(size(Some("5GB")), Some(5_368_709_120));
        assert_eq!(size(Some("0")), None, "no room is no cache");
    }

    #[test]
    fn a_hit_in_one_repository_says_nothing_about_another() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let cache = Arc::new(DiskCache::open(tmp.path()));
        let first = cache.repository("http://forge/repos/a");
        first.put("file", b"\x01\x02", b"secret").unwrap();
        for other in [
            "http://forge/repos/b",
            "http://forge/repos/A",
            "http://forge",
            "http://forge:8080/repos/a",
            "https://forge/repos/a",
            "http://other/repos/a",
        ] {
            let other = cache.repository(other);
            assert!(!other.probably_contains("file", b"\x01\x02"));
            assert_eq!(other.get("file", b"\x01\x02"), None);
        }
        for same in [
            "http://forge/repos/a",
            "http://forge/repos/a/",
            "http://FORGE:80/repos/a",
        ] {
            let same = cache.repository(same);
            assert!(same.probably_contains("file", b"\x01\x02"));
            assert_eq!(same.get("file", b"\x01\x02").unwrap(), b"secret");
        }
    }

    #[test]
    fn an_entry_under_another_name_is_refused() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let cache = repository(tmp.path());
        cache.put("file", b"\x01\x02", b"payload").unwrap();
        let good = cache.entry_path("file", b"\x01\x02").unwrap();
        for (namespace, id) in [("file", b"\x01\x03"), ("symlink", b"\x01\x02")] {
            let copy = cache.entry_path(namespace, id).unwrap();
            fs::create_dir_all(copy.parent().unwrap()).unwrap();
            fs::copy(&good, &copy).unwrap();
            assert_eq!(cache.get(namespace, id), None);
            assert!(!copy.exists());
        }
    }

    #[test]
    fn a_file_too_short_to_be_an_entry_counts_as_absent() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let cache = repository(tmp.path());
        let path = cache.entry_path("file", b"\x01\x02").unwrap();
        fs::create_dir_all(&path).unwrap();
        assert!(!cache.probably_contains("file", b"\x01\x02"));
        fs::remove_dir(&path).unwrap();
        fs::write(&path, [0; HEADER_LEN - 1]).unwrap();
        assert!(!cache.probably_contains("file", b"\x01\x02"));
        fs::write(&path, [0; HEADER_LEN]).unwrap();
        assert!(cache.probably_contains("file", b"\x01\x02"));
        assert!(!cache.probably_contains("..", b"\x01\x02"));
    }

    #[test]
    fn a_use_makes_an_old_entry_young() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let cache = repository(tmp.path());
        cache.put("file", b"\x01\x02", b"payload").unwrap();
        let path = cache.entry_path("file", b"\x01\x02").unwrap();
        let age = || {
            let modified = fs::metadata(&path).unwrap().modified().unwrap();
            modified.elapsed().unwrap_or_default()
        };
        let set_age = |age: Duration| {
            let file = fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(SystemTime::now() - age).unwrap();
        };
        let minute = Duration::from_secs(60);

        for used in [
            &(|| assert!(cache.get("file", b"\x01\x02").is_some())) as &dyn Fn(),
            &|| assert!(cache.probably_contains("file", b"\x01\x02")),
        ] {
            set_age(61 * minute);
            used();
            assert!(age() < minute);
            // Recent enough: a read must not cost a write.
            set_age(50 * minute);
            used();
            assert!(age() > 49 * minute);
        }

        // A clock that ran ahead must not keep an entry forever.
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(SystemTime::now() + 24 * TOUCH_INTERVAL)
            .unwrap();
        cache.get("file", b"\x01\x02").unwrap();
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        assert!(modified < SystemTime::now() + minute);
    }

    #[cfg(unix)]
    #[test]
    fn only_the_owner_can_enter_the_cache() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().expect("temp dir");
        let root = tmp.path().join("cache");
        let cache = repository(&root);
        cache.put("file", b"\x01\x02", b"payload").unwrap();
        let entry = cache.entry_path("file", b"\x01\x02").unwrap();
        for dir in entry
            .ancestors()
            .skip(1)
            .take_while(|dir| *dir != tmp.path())
        {
            let mode = fs::metadata(dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", dir.display());
        }
    }

    #[test]
    fn nothing_outside_the_current_layout_is_read_or_removed() {
        let tmp = tempfile::tempdir().expect("temp dir");
        // What v0.5.0 left behind, and somebody else's file.
        let old = tmp.path().join("file/01/02");
        fs::create_dir_all(old.parent().unwrap()).unwrap();
        fs::write(&old, vec![7; 100_000]).unwrap();
        fs::write(tmp.path().join("notes"), b"mine").unwrap();
        let cache = Arc::new(DiskCache::with_max_bytes(tmp.path(), 100_000))
            .repository("http://forge/repos/a");
        assert_eq!(cache.get("file", b"\x01\x02"), None);
        for n in 0..100u8 {
            cache.put("file", &[2, n], &[n; 5000]).unwrap();
        }
        assert_eq!(fs::read(&old).unwrap(), vec![7; 100_000]);
        assert_eq!(fs::read(tmp.path().join("notes")).unwrap(), b"mine");
        let kept = (0..100u8)
            .filter(|n| cache.probably_contains("file", &[2, *n]))
            .count();
        assert!((1..=12).contains(&kept), "{kept} entries of 8 KiB are left");
    }

    const CHILD_DIR: &str = "TANDEM_TEST_CACHE_CHILD_DIR";
    const CHILD_SEED: &str = "TANDEM_TEST_CACHE_CHILD_SEED";
    const SHARED_KEYS: u32 = 400;
    const SHARED_LIMIT: u64 = 2 * 1024 * 1024;

    fn shared_payload(key: u32) -> Vec<u8> {
        key.to_le_bytes().repeat(1 + (key as usize * 7) % 4000)
    }

    /// One of the processes of the test below; does nothing on its own.
    #[test]
    fn child_process_of_the_shared_cache_test() {
        let Ok(dir) = std::env::var(CHILD_DIR) else {
            return;
        };
        let mut state: u32 = std::env::var(CHILD_SEED).unwrap().parse().unwrap();
        let cache = Arc::new(DiskCache::with_max_bytes(dir, SHARED_LIMIT))
            .repository("http://forge/repos/a");
        for round in 0..3000 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let key = (state >> 8) % SHARED_KEYS;
            let id = key.to_be_bytes();
            if let Some(data) = cache.get("file", &id) {
                assert_eq!(data, shared_payload(key), "a read must be whole and right");
            } else {
                cache.put("file", &id, &shared_payload(key)).unwrap();
            }
            if round % 100 == 0 {
                // Damage an entry while the others may read it.
                let path = cache.entry_path("file", &id).unwrap();
                if let Ok(file) = fs::File::options().write(true).open(path) {
                    let _ = file.set_len(HEADER_LEN as u64 + 1);
                }
            }
        }
    }

    #[test]
    fn many_processes_share_one_bounded_cache() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let children: Vec<_> = (1..=8)
            .map(|seed: u32| {
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "cache::tests::child_process_of_the_shared_cache_test",
                    ])
                    .env(CHILD_DIR, tmp.path())
                    .env(CHILD_SEED, seed.to_string())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        for child in children {
            let output = child.wait_with_output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{stdout}");
            assert!(stdout.contains("1 passed"), "{stdout}");
        }

        let mut files = Vec::new();
        let mut pending = vec![tmp.path().to_path_buf()];
        while let Some(dir) = pending.pop() {
            for child in fs::read_dir(dir).unwrap() {
                let child = child.unwrap();
                if child.metadata().unwrap().is_dir() {
                    pending.push(child.path());
                } else {
                    files.push((child.path(), child.metadata().unwrap().len()));
                }
            }
        }
        let all: u64 = (0..SHARED_KEYS)
            .map(|key| shared_payload(key).len() as u64)
            .sum();
        let used: u64 = files
            .iter()
            .map(|(_, len)| len.next_multiple_of(4096))
            .sum();
        assert!(all > SHARED_LIMIT, "the test must need eviction");
        assert!(
            used <= SHARED_LIMIT + SHARED_LIMIT / 2,
            "{used} bytes in a cache of {SHARED_LIMIT}"
        );
        assert!(
            !files.iter().any(|(path, _)| path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(sweep::TEMP_PREFIX)),
            "no unfinished write is left"
        );
    }
}
