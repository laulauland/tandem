//! A bucket without its index does not say which heads the repository had. A
//! server must not take it for a new repository, and a new repository must never
//! look like that.

use super::*;
use crate::compaction::WAL_PREFIX;
use std::sync::atomic::Ordering;

/// Why the repository does not open.
#[track_caller]
fn refusal(host: &Host, disk: &str) -> String {
    let before = objects(host);
    let error = host.open(disk, Arc::default()).err();
    let error = error.expect("the repository opened without its index");
    assert_eq!(objects(host), before, "a refusal changes nothing");
    format!("{error:#}")
}

fn objects(host: &Host) -> Vec<String> {
    let bucket = jj_tandem_storage::open(&host.bucket, &Default::default(), &Default::default());
    bucket.unwrap().list_prefix("").unwrap()
}

fn path(host: &Host, key: &str) -> std::path::PathBuf {
    Path::new(&host.bucket).join(key)
}

fn note(repo: &Repository, bytes: &[u8]) -> String {
    let parent = initial_op(repo);
    save_note(repo, &parent, 1, &upload_file(repo, bytes)).1
}

fn requests(repo: &Repository, operation: &str) -> usize {
    let page = repo.metrics().render(HostSample::default());
    let name = "tandem_bucket_operation_duration_seconds_count{operation=\"";
    let is_it = |line: &&str| line.starts_with(&format!("{name}{operation}\""));
    let count = |line: &str| line.rsplit(' ').next().unwrap().parse::<usize>().unwrap();
    page.lines().filter(is_it).map(count).sum()
}

#[test]
fn a_repository_that_lost_its_index_does_not_open() {
    for compact in [false, true] {
        let host = Host::new();
        let repo = host.start();
        let commit = note(&repo, b"note\x00\xff");
        if compact {
            repo.compact_sync(true).unwrap();
        }
        drop(repo);
        let index = std::fs::read(path(&host, INDEX_KEY)).unwrap();
        std::fs::remove_file(path(&host, INDEX_KEY)).unwrap();

        // The second time, the disk has what the first time left there.
        for _ in 0..2 {
            let error = refusal(&host, "new");
            assert!(error.contains(INDEX_KEY), "{error}");
            assert!(error.contains(&host.bucket), "{error}");
        }

        std::fs::write(path(&host, INDEX_KEY), index).unwrap();
        let repo = host.open("new", Arc::default()).unwrap();
        assert_eq!(read(&repo, &commit, "note"), Ok(b"note\x00\xff".to_vec()));
    }
}

/// Whoever deletes an index can have deleted more.
#[test]
fn any_object_of_a_repository_is_a_sign_of_its_history() {
    let host = Host::new();
    let repo = host.start();
    let base = note(&repo, b"base");
    repo.compact_sync(true).unwrap();
    snapshot_on(&repo, "agent", Some(&base), "note", b"agent").unwrap();
    drop(repo);
    let all = objects(&host);
    let mut kinds = HashSet::new();
    for key in all.iter().filter(|key| *key != INDEX_KEY) {
        let other = Host::new();
        std::fs::create_dir_all(path(&other, key).parent().unwrap()).unwrap();
        std::fs::copy(path(&host, key), path(&other, key)).unwrap();
        if key == crate::storage_v2::MANIFEST_KEY {
            // It names files that are not there, which is an error of its own.
            refusal(&other, "new");
        } else {
            let error = refusal(&other, "new");
            assert!(error.contains(key.as_str()), "{error}");
        }
        kinds.insert(key.split('/').next().unwrap().to_owned());
    }
    for kind in ["wal", "manifest", "segments", "shards", "workspaces"] {
        assert!(kinds.contains(kind), "{kind} is not in {kinds:?}");
    }
}

/// These are of the host, which writes them before any repository.
#[test]
fn an_object_of_the_host_is_no_sign_of_history() {
    let host = Host::new();
    for key in ["_forge/lease.json", "_tandem/ready"] {
        std::fs::create_dir_all(path(&host, key).parent().unwrap()).unwrap();
        std::fs::write(path(&host, key), b"{}").unwrap();
    }
    let repo = host.start();
    let commit = note(&repo, b"note");
    assert_eq!(lost_objects(&repo), 0);
    assert_eq!(
        host.read_after_disk_loss(&commit, "note"),
        Ok(b"note".to_vec())
    );
}

#[test]
fn a_disk_that_has_the_heads_gives_the_index_back() {
    for compact in [false, true] {
        let host = Host::new();
        let repo = host.start();
        let commit = note(&repo, b"note");
        if compact {
            repo.compact_sync(true).unwrap();
        }
        let before = index(&repo);
        drop(repo);
        std::fs::remove_file(path(&host, INDEX_KEY)).unwrap();

        let repo = host.start();
        assert_eq!(lost_objects(&repo), 1, "compact: {compact}");
        assert_eq!(index(&repo).op_heads, before.op_heads);
        assert_eq!(index(&repo).version, before.version);
        assert_eq!(
            host.read_after_disk_loss(&commit, "note"),
            Ok(b"note".to_vec())
        );
    }
}

/// Its heads would replace what the other host has acknowledged.
#[test]
fn a_disk_that_is_behind_does_not_give_its_heads() {
    for compact in [false, true] {
        let host = Host::new();
        note(&host.start(), b"old");
        let other = host.open("other", Arc::default()).unwrap();
        let newer = note(&other, b"newer");
        if compact {
            other.compact_sync(true).unwrap();
        }
        drop(other);
        std::fs::remove_file(path(&host, INDEX_KEY)).unwrap();

        // The first one must not make the disk look as if it had the heads.
        for _ in 0..2 {
            assert!(refusal(&host, "disk").contains(INDEX_KEY));
        }
        let repo = host.open("other", Arc::default()).unwrap();
        assert_eq!(read(&repo, &newer, "note"), Ok(b"newer".to_vec()));
    }
}

/// A create that dies at any write leaves nothing that refuses to open.
#[test]
fn a_create_that_dies_can_be_repeated() {
    let faults: [fn(&FaultPoints); 2] = [|f| f.fail_wal_writes(1), |f| f.fail_index_writes(1)];
    for (number, fault) in faults.into_iter().enumerate() {
        for disk in ["disk", "new"] {
            let host = Host::new();
            let broken = Arc::new(FaultPoints::default());
            fault(&broken);
            assert!(host.open("disk", broken).is_err());
            let has_wal = objects(&host).iter().any(|key| key.starts_with(WAL_PREFIX));
            assert_eq!(has_wal, number == 1);

            let repo = host.open(disk, Arc::default()).unwrap();
            assert_eq!(lost_objects(&repo), 0, "{disk}");
            let heads = index(&repo).op_heads;
            assert_eq!(heads, repo.get_heads_sync().unwrap().heads);
            assert_ne!(
                heads,
                [repo.root_head()],
                "the heads of the disk are published"
            );
            let commit = note(&repo, b"note");
            drop(repo);
            assert_eq!(
                host.read_after_disk_loss(&commit, "note"),
                Ok(b"note".to_vec())
            );
        }
    }
}

/// Two hosts make the same repository. Each one sees objects of the other at any
/// moment, and neither takes them for the rest of a lost history.
#[test]
fn hosts_that_make_a_repository_together_both_open_it() {
    for _ in 0..8 {
        let host = Host::new();
        let (root, bucket) = (host.root.path(), &host.bucket[..]);
        let start = std::sync::Barrier::new(2);
        let open = &|disk| {
            start.wait();
            let disk = root.join(disk);
            Repository::new_with_faults(&settings(), disk, Some(bucket), Arc::default())
        };
        std::thread::scope(|scope| {
            let hosts = ["a", "b"].map(|disk| scope.spawn(move || open(disk)));
            for repo in hosts.map(|host| host.join().unwrap().unwrap()) {
                assert_eq!(lost_objects(&repo), 0);
            }
        });
    }
}

/// v0.5.0 wrote the first entry before the index. Only its disk can tell that
/// nothing was published.
#[test]
fn a_create_of_v050_that_died_opens_on_its_disk() {
    let host = Host::new();
    let broken = Arc::new(FaultPoints::default());
    broken.fail_index_writes(1);
    assert!(host.open("disk", broken).is_err());
    std::fs::remove_file(path(&host, INDEX_KEY)).unwrap();

    assert!(refusal(&host, "new").contains(WAL_PREFIX));
    let commit = note(&host.start(), b"note");
    assert_eq!(
        host.read_after_disk_loss(&commit, "note"),
        Ok(b"note".to_vec())
    );
}

#[test]
fn an_import_needs_a_bucket_without_history() {
    let git = tempfile::tempdir().unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["commit", "-q", "--allow-empty", "-m", "one"],
    ] {
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=T", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false", "-C"])
            .arg(git.path())
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    let import = |host: &Host, disk: &str, faults: Arc<FaultPoints>| {
        let resources = crate::HostResources::new(crate::Directory::Cache);
        let disk = host.root.path().join(disk);
        let bucket = Some(&host.bucket[..]);
        Repository::import_local_git_with_faults_and_budget(
            &settings(),
            disk,
            bucket,
            git.path(),
            None,
            faults,
            resources,
        )
        .map(|(repo, summary)| (index(&repo), summary.head_commit_id.unwrap()))
    };

    // One that died is no history.
    let host = Host::new();
    let broken = Arc::new(FaultPoints::default());
    broken.fail_index_writes(1);
    assert!(import(&host, "first", broken).is_err());
    let (imported, head) = import(&host, "second", Arc::default()).unwrap();
    let error = import(&host, "third", Arc::default()).unwrap_err();
    assert!(error.to_string().contains("already holds"), "{error:#}");
    assert_eq!(index(&host.start()), imported);
    let repo = host.start_on_new_disk().unwrap();
    repo.store
        .get_commit(&CommitId::new(from_hex(&head).unwrap()))
        .unwrap();
    drop(repo);

    std::fs::remove_file(path(&host, INDEX_KEY)).unwrap();
    let before = objects(&host);
    assert!(import(&host, "fourth", Arc::default()).is_err());
    assert_eq!(objects(&host), before);
}

/// Neither a publish nor a compaction makes an index when it finds none.
#[test]
fn a_running_server_does_not_replace_a_lost_index() {
    let host = Host::new();
    let repo = host.start();
    note(&repo, b"note");
    std::fs::remove_file(path(&host, INDEX_KEY)).unwrap();

    let commit = upload_commit(&repo, 2, None, &[]);
    let operation = upload_operation(&repo, &initial_op(&repo), &commit);
    let version = repo.get_heads_sync().unwrap().version;
    for _ in 0..2 {
        assert!(publish_at(&repo, &operation, version).is_err());
        assert!(repo.compact_sync(true).is_err());
        assert!(repo.fill_gaps().is_err());
    }
    assert!(lost_objects(&repo) > 0);
    assert!(!repo.bucket.exists(INDEX_KEY).unwrap());
    assert!(!repo.bucket.exists(crate::storage_v2::MANIFEST_KEY).unwrap());
}

#[test]
fn only_a_missing_index_costs_the_search() {
    let host = Host::new();
    assert_eq!(requests(&host.start(), "any_key_after"), 1);
    assert_eq!(requests(&host.start(), "any_key_after"), 0);
}

/// A bucket where another host writes the first index just after this one has
/// read that there is none.
#[derive(Debug)]
struct Overtaken {
    inner: Arc<dyn jj_tandem_storage::ObjectStore>,
    is_early: std::sync::atomic::AtomicBool,
}

impl jj_tandem_storage::ObjectStore for Overtaken {
    fn get_with_etag(&self, key: &str) -> anyhow::Result<Option<(Vec<u8>, String)>> {
        match self.is_early.swap(false, Ordering::Relaxed) {
            true => Ok(None),
            false => self.inner.get_with_etag(key),
        }
    }
    fn backend_name(&self) -> &'static str {
        self.inner.backend_name()
    }
    fn describe(&self) -> String {
        self.inner.describe()
    }
    fn get(&self, key: &str) -> anyhow::Result<Option<Vec<u8>>> {
        self.inner.get(key)
    }
    fn put_immutable(&self, key: &str, data: &[u8]) -> anyhow::Result<bool> {
        self.inner.put_immutable(key, data)
    }
    fn exists(&self, key: &str) -> anyhow::Result<bool> {
        self.inner.exists(key)
    }
    fn compare_and_put(
        &self,
        key: &str,
        data: &[u8],
        expected: Option<&str>,
    ) -> Result<String, jj_tandem_storage::CasError> {
        self.inner.compare_and_put(key, data, expected)
    }
    fn put_overwrite(&self, key: &str, data: &[u8]) -> anyhow::Result<String> {
        self.inner.put_overwrite(key, data)
    }
    fn list_prefix(&self, prefix: &str) -> anyhow::Result<Vec<String>> {
        self.inner.list_prefix(prefix)
    }
    fn any_key_after(&self, after: &str) -> anyhow::Result<Option<String>> {
        self.inner.any_key_after(after)
    }
    fn delete(&self, key: &str) -> anyhow::Result<()> {
        self.inner.delete(key)
    }
}

#[test]
fn an_index_that_another_host_has_just_written_is_not_lost() {
    let host = Host::new();
    let mut repo = host.start();
    note(&repo, b"note");
    repo.bucket = Arc::new(Overtaken {
        inner: Arc::clone(&repo.bucket),
        is_early: true.into(),
    });
    let local = repo.read_heads_metadata().unwrap();
    let found = repo.open_index(&local).unwrap();
    assert_eq!(found, Some(index(&repo)));
    assert_eq!(lost_objects(&repo), 0);
}
