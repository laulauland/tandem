use proptest::prelude::*;

use super::*;
use crate::disk::journal::{self, Fault};

fn host(session: &str, boot: Option<&str>, mount: Option<u64>) -> Host {
    Host {
        session: session.into(),
        boot: boot.map(String::from),
        mount,
    }
}

fn now() -> Host {
    host("now", Some("boot"), Some(7))
}

fn marked(writer: Option<Host>, inherited: bool) -> Found {
    Found::Marked(Mark { writer, inherited })
}

fn opened(inherited: bool) -> Decision {
    Decision::TrustAfter(Mark {
        writer: Some(now()),
        inherited,
    })
}

#[test]
fn a_cache_is_trusted_only_if_no_write_can_be_lost() {
    assert_eq!(decide(Found::Nothing, &now()), opened(false));
    assert_eq!(decide(Found::CacheWithoutMark, &now()), opened(true));
    let refused = |found, host: &Host| match decide(found, host) {
        Decision::Refuse(cache) => Some((cache.reason, cache.irreplaceable)),
        _ => None,
    };
    assert!(refused(Found::UnreadableMark, &now()).unwrap().1);
    for inherited in [false, true] {
        // A clean stop is good on each system.
        assert_eq!(decide(marked(None, inherited), &now()), opened(inherited));
        // A killed process, on the same kernel.
        let killed = host("before", Some("boot"), Some(7));
        assert_eq!(
            decide(marked(Some(killed), inherited), &now()),
            opened(inherited)
        );
        // This process, also where the system can tell nothing.
        for host in [now(), host("now", None, None)] {
            let found = marked(Some(host.clone()), inherited);
            assert_eq!(decide(found, &host), Decision::Trust);
        }

        let mut reasons = Vec::new();
        for (writer, host) in [
            (host("before", Some("other"), Some(7)), now()),
            (host("before", Some("boot"), Some(8)), now()),
            // Also this process does not have its writes on a new mount.
            (host("now", Some("boot"), Some(8)), now()),
            (host("before", None, None), host("now", None, None)),
            // Equal only because both are not known.
            (
                host("before", Some("boot"), None),
                host("now", Some("boot"), None),
            ),
            (host("before", None, Some(7)), host("now", None, Some(7))),
            (host("before", None, None), now()),
        ] {
            let (reason, irreplaceable) = refused(marked(Some(writer), inherited), &host).unwrap();
            assert_eq!(irreplaceable, inherited);
            reasons.push(reason);
        }
        assert!(reasons[0].contains("restarted since"));
        assert!(reasons[1].contains("mounted again"));
        assert!(reasons[2].contains("mounted again"));
        assert!(reasons[3].contains("cannot tell"));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn this_system_can_tell_what_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let here = Host::of(dir.path());
    assert_eq!(here, Host::of(dir.path()));
    assert_eq!(here.boot.as_ref().unwrap().len(), 36);
    assert_ne!(Host::of(Path::new("/proc")).mount, here.mount);
}

#[test]
fn the_mark_follows_the_life_of_a_cache() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("a");
    let without_cache = dir.path().join("b");
    let strange = dir.path().join("c");
    for path in [&repo, &strange] {
        fs::create_dir_all(path.join(".jj")).unwrap();
    }
    fs::create_dir(&without_cache).unwrap();
    let all = [repo.clone(), without_cache, strange.clone()];

    assert_eq!(find(&repo).unwrap(), Found::CacheWithoutMark);
    enter_cache(&repo).unwrap();
    let open = marked(Some(Host::of(&repo)), true);
    assert_eq!(find(&repo).unwrap(), open);

    // Another server has the third one now: its writes are not known here.
    let other = Mark {
        writer: Some(host("other", None, None)),
        inherited: false,
    };
    write(&strange, &other, true).unwrap();
    let noted = mark_clean_stop(dir.path(), &all).unwrap();
    assert_eq!(find(&strange).unwrap(), Found::Marked(other));
    if cfg!(target_os = "linux") {
        assert_eq!(noted, 1);
        assert_eq!(find(&repo).unwrap(), marked(None, true));
        // A sync of another file system says nothing about this one.
        enter_cache(&repo).unwrap();
        assert_eq!(mark_clean_stop(Path::new("/proc"), &all).unwrap(), 0);
        assert_eq!(mark_clean_stop(dir.path(), &all).unwrap(), 1);
        // Not a second time.
        assert_eq!(mark_clean_stop(dir.path(), &all).unwrap(), 0);
        enter_cache(&repo).unwrap();
        assert_eq!(find(&repo).unwrap(), open);
    }

    // Each possible torn mark.
    let bytes = fs::read(repo.join(CACHE_MARK)).unwrap();
    for length in 0..bytes.len() {
        for rest in [0, bytes.len() - length] {
            let mut torn = bytes[..length].to_vec();
            torn.resize(length + rest, 0);
            fs::write(repo.join(CACHE_MARK), torn).unwrap();
            assert_eq!(find(&repo).unwrap(), Found::UnreadableMark);
        }
    }
    let error = enter_cache(&repo).unwrap_err();
    assert!(error.is::<UntrustedCache>());
    assert!(error.to_string().contains("its mark is not readable"));

    // An error of the system is no reason to give the cache up.
    fs::remove_file(repo.join(CACHE_MARK)).unwrap();
    fs::create_dir(repo.join(CACHE_MARK)).unwrap();
    assert!(find(&repo).is_err());
    assert!(!enter_cache(&repo).unwrap_err().is::<UntrustedCache>());
}

/// The creation of a repository was cut: the mark is there and `.jj` is not.
#[test]
fn a_mark_alone_is_not_an_empty_directory() {
    let dir = tempfile::tempdir().unwrap();
    enter_cache(dir.path()).unwrap();
    assert_eq!(
        find(dir.path()).unwrap(),
        marked(Some(Host::of(dir.path())), false)
    );
}

/// The life of one cache, until the power fails.
#[derive(Debug, Clone)]
struct Life {
    /// The cache comes from a release without marks.
    old: bool,
    enter_fault: Option<(usize, Fault)>,
    writes: usize,
    /// The server stops cleanly, perhaps not without a fault.
    stop: Option<Option<(usize, Fault)>>,
    seed: u64,
}

fn life() -> impl Strategy<Value = Life> {
    let faults = prop::sample::select(vec![Fault::Kill, Fault::FailOnce]);
    let enter = prop::option::weighted(0.6, (0..5_usize, faults.clone()));
    let stop = prop::option::weighted(0.7, prop::option::weighted(0.8, (0..5_usize, faults)));
    (any::<bool>(), enter, 1..4_usize, stop, any::<u64>()).prop_map(
        |(old, enter_fault, writes, stop, seed)| Life {
            old,
            enter_fault,
            writes,
            stop,
            seed,
        },
    )
}

#[cfg(target_os = "linux")]
proptest! {
    #![proptest_config(ProptestConfig::with_cases(2048))]

    #[test]
    fn a_trusted_cache_has_each_write(life in life()) {
        let dir = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(dir.path()).unwrap();
        let repo = base.join("a");
        let data = |serial: usize| format!("{serial}:").repeat(9).into_bytes();
        let write = |serial: usize| {
            let path = repo.join(".jj").join(serial.to_string());
            disk::create(&path, &data(serial), 0o666).unwrap();
        };
        journal::start();
        disk::create_dir(&repo).unwrap();
        if life.old {
            disk::create_dir(&repo.join(".jj")).unwrap();
        }
        journal::fault_after(life.enter_fault);
        let entered = enter_cache(&repo).is_ok();
        journal::fault_after(None);
        let mut noted = false;
        if entered {
            if !life.old {
                disk::create_dir(&repo.join(".jj")).unwrap();
            }
            (0..life.writes).for_each(write);
            if let Some(fault) = life.stop {
                journal::fault_after(fault);
                noted = mark_clean_stop(&base, std::slice::from_ref(&repo)).is_ok_and(|n| n == 1);
                journal::fault_after(None);
            }
        }

        let mut state = life.seed;
        let mut chance = |n: usize| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (state >> 33) as usize % n
        };
        let left = journal::after_power_loss(&journal::ops(), &base, &mut chance);
        let next = tempfile::tempdir().unwrap();
        let after = |path: &Path| next.path().join(path.strip_prefix(&base).unwrap());
        fs::create_dir_all(after(&repo.join(".jj"))).unwrap();
        for (path, bytes) in &left {
            fs::write(after(path), bytes).unwrap();
        }
        let found = find(&after(&repo)).unwrap();
        let trusted = !matches!(decide(found.clone(), &host("next", Some("next"), Some(9))), Decision::Refuse(_));
        // Without a mark, only an old cache is there, and no write was made.
        if found == Found::CacheWithoutMark {
            prop_assert!(!entered);
        } else if trusted {
            for serial in 0..life.writes {
                let path = repo.join(".jj").join(serial.to_string());
                prop_assert_eq!(left.get(&path), Some(&data(serial)));
            }
        }
        // The mark of a server lasts before its first write.
        if entered && life.stop.is_none() {
            prop_assert!(matches!(&found, Found::Marked(mark) if mark.inherited == life.old));
        }
        // A clean stop is worth its time.
        if noted {
            prop_assert_eq!(found, marked(None, life.old));
        }
    }
}
