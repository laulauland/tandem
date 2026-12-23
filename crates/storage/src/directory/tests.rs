use std::collections::BTreeMap;

use proptest::prelude::*;

use super::*;
use crate::disk::journal::{self, Fault, Op};

const KEYS: [&str; 6] = [
    "index",
    "wal/a",
    "wal/b",
    "workspaces/a.json",
    "checks/a/b",
    "checks/a/c",
];

#[derive(Debug, Clone)]
enum Call {
    Create(usize),
    Overwrite(usize),
    /// With the etag that a read gave just before.
    Swap(usize),
    /// With a wrong etag.
    Conflict(usize),
    Delete(Vec<usize>),
    Get(usize),
    Exists(usize),
    List,
}

fn calls() -> impl Strategy<Value = Vec<(Call, Option<(usize, Fault)>)>> {
    let key = || 0..KEYS.len();
    let call = prop_oneof![
        key().prop_map(Call::Create),
        key().prop_map(Call::Overwrite),
        key().prop_map(Call::Swap),
        key().prop_map(Call::Conflict),
        prop::collection::vec(key(), 1..3).prop_map(Call::Delete),
        key().prop_map(Call::Get),
        key().prop_map(Call::Exists),
        Just(Call::List),
    ];
    // In some calls, the process dies or the disk fails.
    let fault = (
        0_usize..12,
        prop::sample::select(vec![Fault::Kill, Fault::FailOnce]),
    );
    prop::collection::vec((call, prop::option::weighted(0.5, fault)), 1..14)
}

/// What the bucket may hold for one key after a power loss: the last thing that
/// somebody was told, or a later change that ended without an answer.
type Possible = Vec<Option<Vec<u8>>>;

struct Model(BTreeMap<&'static str, Possible>);

impl Model {
    fn told(&mut self, key: usize, value: Option<Vec<u8>>) {
        self.0.insert(KEYS[key], vec![value]);
    }
    fn tried(&mut self, key: usize, value: Option<Vec<u8>>) {
        self.0.get_mut(KEYS[key]).unwrap().push(value);
    }
}

fn run(store: &FsObjectStore, call: &Call, data: Vec<u8>, model: &mut Model) {
    let wrote = |model: &mut Model, key: usize, ok: bool| match ok {
        true => model.told(key, Some(data.clone())),
        false => model.tried(key, Some(data.clone())),
    };
    match call {
        Call::Create(key) => match store.put_immutable(KEYS[*key], &data) {
            Ok(true) => wrote(model, *key, true),
            // It lasts, whatever it is. A plain read shows what.
            Ok(false) => model.told(*key, Some(fs::read(store.root.join(KEYS[*key])).unwrap())),
            Err(_) => wrote(model, *key, false),
        },
        Call::Overwrite(key) => {
            let done = store.put_overwrite(KEYS[*key], &data).is_ok();
            wrote(model, *key, done);
        }
        Call::Swap(key) => {
            let Ok(current) = store.get_with_etag(KEYS[*key]) else {
                return;
            };
            let etag = current.as_ref().map(|(_, etag)| etag.as_str());
            let done = store.compare_and_put(KEYS[*key], &data, etag).is_ok();
            // As for a plain read.
            if let Some((bytes, _)) = current {
                model.told(*key, Some(bytes));
            }
            wrote(model, *key, done);
        }
        Call::Conflict(key) => {
            assert!(store
                .compare_and_put(KEYS[*key], &data, Some("\"other\""))
                .is_err());
        }
        Call::Delete(keys) => {
            let names: Vec<String> = keys.iter().map(|key| KEYS[*key].into()).collect();
            let done = match &names[..] {
                [name] => store.delete(name),
                names => store.delete_all(names),
            };
            for key in keys {
                match done {
                    Ok(()) => model.told(*key, None),
                    Err(_) => model.tried(*key, None),
                }
            }
        }
        Call::Get(key) => {
            if let Ok(value) = store.get(KEYS[*key]) {
                // "Not there" is no promise: a delete can be on its way.
                if value.is_some() {
                    model.told(*key, value);
                }
            }
        }
        Call::Exists(key) => {
            if let Ok(true) = store.exists(KEYS[*key]) {
                let bytes = fs::read(store.root.join(KEYS[*key])).unwrap();
                model.told(*key, Some(bytes));
            }
        }
        Call::List => drop(store.list_prefix("").unwrap()),
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// Processes are killed, and the next one goes on with what it sees. An
    /// operation of the disk fails, and the process goes on. At the end the
    /// power fails.
    #[test]
    fn what_the_bucket_told_survives_a_power_loss(
        calls in calls(),
        lost in any::<prop::sample::Index>(),
        seed in any::<u64>(),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(dir.path()).unwrap();
        let root = base.join("data/bucket");
        journal::start();
        let mut store = FsObjectStore::open(&root).unwrap();
        let mut model = Model(KEYS.map(|key| (key, vec![None])).into());
        for (serial, (call, fault)) in calls.iter().enumerate() {
            journal::fault_after(*fault);
            let data = format!("{serial}:").repeat(1 + serial * 3).into_bytes();
            run(&store, call, data, &mut model);
            journal::fault_after(None);
            if matches!(fault, Some((_, Fault::Kill))) {
                store = FsObjectStore::open(&root).unwrap();
            }
        }

        // Only the holder of the lock changes an object, and nobody waits for
        // the disk of another.
        let mut locked = false;
        for op in journal::ops() {
            let is_key = |path: &Path| KEYS.iter().any(|key| root.join(key) == *path);
            match op {
                Op::Lock => locked = true,
                Op::Unlock => locked = false,
                Op::Rename(_, path) | Op::Remove(path) if is_key(&path) => prop_assert!(locked),
                Op::SyncFile(_) | Op::SyncDir(_) => prop_assert!(!locked),
                _ => {}
            }
        }

        let mut state = seed ^ lost.index(usize::MAX) as u64;
        let mut chance = |n: usize| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (state >> 33) as usize % n
        };
        let left = journal::after_power_loss(&journal::ops(), &base, &mut chance);
        let after = base.join("after");
        for (path, bytes) in &left {
            let path = after.join(path.strip_prefix(&base).unwrap());
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
        let store = FsObjectStore::open(&after.join("data/bucket")).unwrap();
        for (key, possible) in &model.0 {
            let found = store.get(key).unwrap();
            prop_assert!(possible.contains(&found), "{key}: {found:?}, not in {possible:?}");
        }
        // Nothing half-written shows as an object.
        for key in store.list_prefix("").unwrap() {
            prop_assert!(KEYS.contains(&key.as_str()), "{key}");
        }
    }
}

/// The syncs that a call needs, because each one costs the time of the disk.
#[test]
fn a_call_syncs_only_what_it_must() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsObjectStore::open(dir.path()).unwrap();
    let syncs = |call: &dyn Fn()| {
        journal::start();
        call();
        let is_sync = |op: &&Op| matches!(op, Op::SyncFile(_) | Op::SyncDir(_));
        journal::ops().iter().filter(is_sync).count()
    };
    store.put_immutable("wal/first", b"1").unwrap();
    store.put_overwrite("index", b"1").unwrap();

    assert_eq!(
        syncs(&|| assert!(store.put_immutable("wal/a", b"1").unwrap())),
        2
    );
    assert_eq!(
        syncs(&|| assert!(!store.put_immutable("wal/a", b"1").unwrap())),
        0
    );
    let etag = store.get_with_etag("index").unwrap().unwrap().1;
    assert_eq!(
        syncs(&|| drop(store.compare_and_put("index", b"2", Some(&etag)).unwrap())),
        2
    );
    assert_eq!(
        syncs(&|| drop(store.put_overwrite("index", b"3").unwrap())),
        2
    );
    assert_eq!(syncs(&|| drop(store.get("index").unwrap().unwrap())), 0);
    assert_eq!(syncs(&|| assert!(store.exists("wal/a").unwrap())), 0);
    assert_eq!(syncs(&|| drop(store.list_prefix("").unwrap())), 0);
    let entries = ["wal/first", "wal/a"].map(String::from);
    assert_eq!(syncs(&|| store.delete_all(&entries).unwrap()), 1);
}

/// A new process can have the ID of one that was killed.
#[test]
fn a_leftover_temporary_file_is_no_obstacle() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsObjectStore::open(dir.path()).unwrap();
    for serial in 0..1000 {
        let name = format!("key.tmp-{}-{serial}", std::process::id());
        fs::write(dir.path().join(&name), b"old").unwrap();
        // Also one that the dead process could not write any more.
        disk::settle(&fs::File::open(dir.path().join(name)).unwrap()).unwrap();
    }
    store.put_overwrite("key", b"new").unwrap();
    assert_eq!(store.get("key").unwrap().unwrap(), b"new");
    assert_eq!(store.list_prefix("").unwrap(), ["key"]);
}

/// A writer is killed or gets an error at any point, somebody uses what it
/// left, perhaps also with an error, and the power fails before the disk did
/// anything by itself.
#[test]
fn a_caller_makes_the_work_of_a_broken_writer_last() {
    type Call = fn(&FsObjectStore, &str) -> Result<bool>;
    let calls: [Call; 5] = [
        |store, key| Ok(store.get(key)?.is_some()),
        |store, key| Ok(store.get_with_etag(key)?.is_some()),
        |store, key| store.exists(key),
        |store, key| Ok(!store.put_immutable(key, b"written")?),
        |store, key| store.put_overwrite(key, b"written").map(|_| true),
    ];
    let mut seen_after_an_error = 0;
    let faults = [Fault::Kill, Fault::FailOnce];
    let faults = faults.map(|fault| (0..16).map(move |operations| (operations, fault)));
    for (operations, fault) in faults.into_iter().flatten() {
        for (call, second) in calls.iter().flat_map(|call| {
            let second = [None, Some(0), Some(1), Some(2)];
            second.map(|second| (call, second))
        }) {
            let dir = tempfile::tempdir().unwrap();
            let base = dunce::canonicalize(dir.path()).unwrap();
            journal::start();
            let mut store = FsObjectStore::open(&base).unwrap();
            journal::fault_after(Some((operations, fault)));
            let written = store.put_overwrite("checks/a/b", b"written");
            journal::fault_after(None);
            if matches!(fault, Fault::Kill) {
                store = FsObjectStore::open(&base).unwrap();
            }

            journal::fault_after(second.map(|operations| (operations, Fault::FailOnce)));
            let seen = call(&store, "checks/a/b");
            journal::fault_after(None);
            assert!(second.is_some() || *seen.as_ref().unwrap() || written.is_err());
            if !seen.unwrap_or(false) {
                continue;
            }
            seen_after_an_error += usize::from(written.is_err());
            let left = journal::after_power_loss(&journal::ops(), &base, &mut |_| 0);
            let object = left.get(&base.join("checks/a/b")).map(Vec::as_slice);
            assert_eq!(
                object,
                Some(&b"written"[..]),
                "{fault:?} after {operations}, then {second:?}"
            );
            // And the next reader has no work.
            if second.is_none() {
                journal::start();
                store.get("checks/a/b").unwrap().unwrap();
                assert_eq!(journal::ops().len(), 0);
            }
        }
    }
    assert!(seen_after_an_error > 0);
}

/// As above, but the process is killed while it creates the bucket directory.
#[test]
fn the_bucket_directory_of_a_killed_process_lasts() {
    for operations in 0..12 {
        let dir = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(dir.path()).unwrap();
        let root = base.join("var/data/bucket");
        journal::start();
        journal::fault_after(Some((operations, Fault::Kill)));
        let _ = FsObjectStore::open(&root);
        journal::fault_after(None);
        let store = FsObjectStore::open(&root).unwrap();
        store.put_overwrite("wal/a", b"told").unwrap();
        let left = journal::after_power_loss(&journal::ops(), &base, &mut |_| 0);
        let object = left.get(&root.join("wal/a")).map(Vec::as_slice);
        assert_eq!(object, Some(&b"told"[..]), "killed after {operations}");
    }
}

#[test]
fn a_refused_write_leaves_no_file() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsObjectStore::open(dir.path()).unwrap();
    store.put_overwrite("index/heads", b"1").unwrap();
    assert!(store.compare_and_put("index/heads", b"2", None).is_err());
    let names: Vec<_> = fs::read_dir(dir.path().join("index")).unwrap().collect();
    assert_eq!(names.len(), 1);
}

#[test]
fn an_error_of_the_disk_is_not_a_missing_object() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let set_mode = |path: &str, mode| {
        let permissions = fs::Permissions::from_mode(mode);
        fs::set_permissions(dir.path().join(path), permissions).unwrap();
    };
    let store = FsObjectStore::open(&dir.path().join("bucket")).unwrap();
    store.put_overwrite("wal/a", b"1").unwrap();
    set_mode("bucket/wal/a", 0o200);
    if fs::read(dir.path().join("bucket/wal/a")).is_ok() {
        return; // The super-user can read everything.
    }
    assert!(store.get("wal/a").is_err());
    assert!(store.exists("wal/a").is_err());
    assert!(store
        .compare_and_put("wal/a", b"2", None)
        .is_err_and(|error| matches!(error, CasError::Other(_))));
    set_mode("bucket/wal", 0o500);
    assert!(store.delete("wal/a").is_err());
    set_mode("bucket/wal", 0o000);
    assert!(store.list_prefix("").is_err());
    set_mode("bucket/wal", 0o700);

    // What is above the bucket is not the business of the server.
    set_mode("", 0o300);
    let other = FsObjectStore::open(&dir.path().join("bucket")).unwrap();
    let above_is_closed = other.put_overwrite("wal/b", b"1");
    set_mode("", 0o700);
    above_is_closed.unwrap();
}

#[test]
fn a_server_with_a_lease_creates_only_the_parts_of_its_bucket() {
    let dir = tempfile::tempdir().unwrap();
    // The name of the bucket itself can look like a part of one.
    let bucket = dir.path().join("repos/bucket");
    let part = bucket.join("repos/project");
    let refused = |root: &Path| {
        let guard = crate::guard::Guard::closed();
        let spec = root.to_str().unwrap();
        let error = crate::open(spec, &Default::default(), &guard).unwrap_err();
        assert!(error.is::<crate::BucketUnavailable>());
        assert!(format!("{error:#}").contains("is not there"), "{error:#}");
    };
    refused(&bucket);
    refused(&part);
    assert!(!dir.path().join("repos").exists());

    // The place of a disk that is not mounted.
    fs::create_dir_all(&bucket).unwrap();
    refused(&part);
    assert_eq!(fs::read_dir(&bucket).unwrap().count(), 0);

    fs::create_dir(bucket.join("_forge")).unwrap();
    FsObjectStore::open_existing(&bucket).unwrap();
    let store = FsObjectStore::open_existing(&part).unwrap();
    store.put_overwrite("wal/a", b"1").unwrap();
    assert_eq!(fs::read(part.join("wal/a")).unwrap(), b"1");
}

#[test]
fn a_bucket_that_is_gone_is_not_created_again() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("disk/bucket");
    let store = FsObjectStore::open(&root).unwrap();
    fs::remove_dir_all(dir.path().join("disk")).unwrap();
    assert!(store.put_overwrite("wal/a", b"1").is_err());
    fs::create_dir(dir.path().join("disk")).unwrap();
    assert!(store.put_overwrite("wal/a", b"1").is_err());
    assert!(!root.exists());
    assert_eq!(
        store.describe(),
        dunce::canonicalize(dir.path())
            .unwrap()
            .join("disk/bucket")
            .display()
            .to_string()
    );
}
