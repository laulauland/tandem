//! What this thread did to the disk, and what a power loss leaves of it.
//!
//! The rules are weaker than those of a real file system: names in a directory
//! that is not synced are kept or lost one by one, in any combination, and the
//! bytes of a file that is not synced can be cut at any place.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub(crate) enum Op {
    CreateDir(PathBuf),
    Write(PathBuf, Vec<u8>),
    SyncFile(PathBuf),
    Rename(PathBuf, PathBuf),
    Remove(PathBuf),
    SyncDir(PathBuf),
    SyncAll,
    /// The kernel gives up the writes that failed, and tells it only once: the
    /// next sync has no error.
    FailedSyncAll,
    /// The lock of the bucket. It changes nothing on the disk.
    Lock,
    Unlock,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Fault {
    /// This operation and all later ones do nothing.
    Kill,
    /// Only this one does nothing. The process gets an error and goes on.
    FailOnce,
}

#[derive(Default)]
struct Journal {
    ops: Vec<Op>,
    /// What happens after so many more operations.
    fault: Option<(usize, Fault)>,
}

thread_local! {
    static JOURNAL: RefCell<Journal> = RefCell::default();
}

/// Start a new journal for this thread.
pub(crate) fn start() {
    JOURNAL.with_borrow_mut(|journal| *journal = Journal::default());
}

/// Let the process of this thread do only so many operations before the fault.
pub(crate) fn fault_after(fault: Option<(usize, Fault)>) {
    JOURNAL.with_borrow_mut(|journal| journal.fault = fault);
}

pub(crate) fn ops() -> Vec<Op> {
    JOURNAL.with_borrow(|journal| journal.ops.clone())
}

/// An error if the next operation must not happen.
pub(super) fn attempt() -> io::Result<()> {
    JOURNAL.with_borrow_mut(|journal| match &mut journal.fault {
        Some((0, Fault::Kill)) => Err(io::Error::other("the process was killed")),
        Some((0, Fault::FailOnce)) => {
            journal.fault = None;
            Err(io::Error::other("the disk failed"))
        }
        Some((remaining, _)) => {
            *remaining -= 1;
            Ok(())
        }
        None => Ok(()),
    })
}

pub(super) fn attempt_sync_all() -> io::Result<()> {
    attempt().inspect_err(|_| {
        if JOURNAL.with_borrow(|journal| journal.fault.is_none()) {
            record(Op::FailedSyncAll);
        }
    })
}

pub(crate) fn record(op: Op) {
    JOURNAL.with_borrow_mut(|journal| journal.ops.push(op));
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Entry {
    Directory,
    /// Index into [`Disk::files`].
    File(usize),
}

#[derive(Debug, Default)]
struct Names {
    now: BTreeMap<PathBuf, Entry>,
    durable: BTreeMap<PathBuf, Entry>,
    /// Changes since the last sync: a name, and what it became.
    pending: Vec<(PathBuf, Option<Entry>)>,
}

#[derive(Debug, Default)]
struct Disk {
    directories: BTreeMap<PathBuf, Names>,
    /// The bytes of each file, and whether they are synced.
    files: Vec<(Vec<u8>, bool)>,
}

impl Disk {
    fn names(&mut self, path: &Path) -> &mut Names {
        self.directories
            .entry(path.parent().unwrap().to_path_buf())
            .or_default()
    }

    fn change(&mut self, path: &Path, entry: Option<Entry>) {
        let names = self.names(path);
        match entry.clone() {
            Some(entry) => names.now.insert(path.into(), entry),
            None => names.now.remove(path),
        };
        names.pending.push((path.into(), entry));
    }

    fn file(&mut self, path: &Path) -> usize {
        match self.names(path).now[path] {
            Entry::File(file) => file,
            Entry::Directory => panic!("{} is a directory", path.display()),
        }
    }

    fn apply(&mut self, op: &Op) {
        match op {
            Op::CreateDir(path) => self.change(path, Some(Entry::Directory)),
            Op::Write(path, data) => {
                self.files.push((data.clone(), false));
                self.change(path, Some(Entry::File(self.files.len() - 1)));
            }
            Op::SyncFile(path) => {
                let file = self.file(path);
                self.files[file].1 = true;
            }
            Op::Rename(from, to) => {
                let file = self.file(from);
                self.change(from, None);
                self.change(to, Some(Entry::File(file)));
            }
            Op::Remove(path) => self.change(path, None),
            Op::SyncDir(path) => {
                let names = self.directories.entry(path.clone()).or_default();
                names.durable = names.now.clone();
                names.pending.clear();
            }
            Op::SyncAll => {
                self.files.iter_mut().for_each(|(_, synced)| *synced = true);
                for names in self.directories.values_mut() {
                    names.durable = names.now.clone();
                    names.pending.clear();
                }
            }
            Op::FailedSyncAll => {
                let lost = self.files.iter_mut().filter(|(_, synced)| !synced);
                lost.for_each(|file| *file = (Vec::new(), true));
            }
            Op::Lock | Op::Unlock => {}
        }
    }
}

/// The files that are left below `root` when the power fails after `ops`.
/// `chance(n)` gives a number below `n`.
pub(crate) fn after_power_loss(
    ops: &[Op],
    root: &Path,
    chance: &mut dyn FnMut(usize) -> usize,
) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut disk = Disk::default();
    ops.iter().for_each(|op| disk.apply(op));
    let mut left = BTreeMap::new();
    let mut open = BTreeSet::from([root.to_path_buf()]);
    while let Some(directory) = open.pop_first() {
        let Some(names) = disk.directories.get(&directory) else {
            continue;
        };
        let mut survivors = names.durable.clone();
        let mut pending = names.pending.clone();
        while !pending.is_empty() {
            let (name, entry) = pending.swap_remove(chance(pending.len()));
            match (chance(2), entry) {
                (0, _) => {}
                (_, Some(entry)) => drop(survivors.insert(name, entry)),
                (_, None) => drop(survivors.remove(&name)),
            }
        }
        for (path, entry) in survivors {
            match entry {
                Entry::Directory => drop(open.insert(path)),
                Entry::File(file) => {
                    let (data, synced) = &disk.files[file];
                    let kept = if *synced || chance(2) == 0 {
                        data.len()
                    } else {
                        chance(data.len() + 1)
                    };
                    left.insert(path, data[..kept].to_vec());
                }
            }
        }
    }
    left
}
