//! Any order of uploads, publishes, faults, restarts, disk losses and
//! compactions keeps the exact bytes of every acknowledged commit, also in a
//! bucket that v0.5.0 left with gaps, on a disk with damaged files, with a second host that publishes and
//! compacts, and with all of that while a compaction is between its cut and its
//! swap.

use super::compactions::pack_without;
use super::damaged_copies::{local_copy, replace};
use super::gaps::upload_rewrite;
use super::*;
use crate::checkpoint::StoredManifest;
use crate::storage_v2::MANIFEST_KEY;
use crate::MissingObject;
use proptest::prelude::*;

const NAMES: [&str; 2] = ["a", "b"];

#[derive(Debug, Clone, Copy)]
enum Step {
    /// Upload an operation with a new commit.
    Upload {
        contents: [u8; 2],
        parent: Parent,
    },
    /// Publish one of the uploaded operations.
    Publish(usize, Option<Fault>),
    /// Save a workspace on one of the old or uploaded commits.
    Snapshot {
        base: usize,
        content: u8,
    },
    /// Save a new workspace on the trunk, and land it.
    Land {
        content: u8,
    },
    Restart,
    LoseDisk,
    Compact {
        by: Compactor,
        gc: bool,
        fault: Option<CompactionFault>,
    },
    /// Start a compaction and hold it after its cut, until one of its host's
    /// next steps needs it to end.
    HoldCompaction {
        by: Compactor,
        gc: bool,
    },
    /// Damage the local copy of something that an entry has. After a restart and a
    /// compaction, the disk is lost.
    Damage {
        entry: usize,
        record: usize,
    },
    /// The second host publishes a new commit.
    PublishElsewhere {
        contents: [u8; 2],
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Compactor {
    /// The host that does all the other steps.
    This,
    Second,
}

#[derive(Debug, Clone, Copy)]
enum CompactionFault {
    Crash(CrashWindow),
    /// One step fails, and the server goes on.
    Local(CrashWindow),
    ManifestReply,
}

/// What goes wrong in a publish.
#[derive(Debug, Clone, Copy)]
enum Fault {
    WalWrite,
    /// So many writes in a row. The lane repeats a write twice.
    IndexWrite(u64),
    IndexRace(u64),
    Crash(CrashWindow),
    /// One local step fails, and the server goes on.
    Local(CrashWindow),
    IndexReply(u64),
}

#[derive(Debug, Clone, Copy)]
enum Parent {
    Root,
    /// One of the commits that v0.5.0 published.
    Old(usize),
    Acknowledged,
    /// The last upload, which nobody may have published.
    Uploaded,
}

/// A commit that v0.5.0 published, and what of it the bucket does not have.
#[derive(Debug, Clone, Copy)]
struct OldCommit {
    contents: [u8; 2],
    on_the_last: bool,
    /// Only an operation names it, as the predecessor of another commit.
    is_hidden: bool,
    lost: Option<Part>,
}

#[derive(Debug, Clone, Copy)]
enum Part {
    File(usize),
    Commit,
}

#[derive(Debug, Clone)]
struct OldBucket {
    commits: Vec<OldCommit>,
    /// v0.5.0 also compacted it.
    is_compacted: bool,
}

fn old_bucket() -> impl Strategy<Value = OldBucket> {
    let lost = prop_oneof![
        Just(None),
        (0..2usize).prop_map(|file| Some(Part::File(file))),
        Just(Some(Part::Commit)),
    ];
    let commit = ([0..5u8, 0..5u8], any::<bool>(), any::<bool>(), lost).prop_map(
        |(contents, on_the_last, is_hidden, lost)| OldCommit {
            contents,
            on_the_last,
            is_hidden,
            lost,
        },
    );
    (prop::collection::vec(commit, 0..4), any::<bool>()).prop_map(|(commits, is_compacted)| {
        OldBucket {
            commits,
            is_compacted,
        }
    })
}

fn fault() -> impl Strategy<Value = Fault> {
    let window = || prop::sample::select(CrashWindow::ALL.to_vec());
    prop_oneof![
        1 => Just(Fault::WalWrite),
        1 => (1..4u64).prop_map(Fault::IndexWrite),
        1 => (1..4u64).prop_map(Fault::IndexRace),
        3 => window().prop_map(Fault::Crash),
        5 => window().prop_map(Fault::Local),
        1 => (1..3u64).prop_map(Fault::IndexReply),
    ]
}

fn compaction_fault() -> impl Strategy<Value = CompactionFault> {
    let window = || prop::sample::select(CrashWindow::COMPACTION.to_vec());
    prop_oneof![
        2 => window().prop_map(CompactionFault::Crash),
        2 => window().prop_map(CompactionFault::Local),
        1 => Just(CompactionFault::ManifestReply),
    ]
}

fn step() -> impl Strategy<Value = Step> {
    // Few contents, so that commits share files with commits that were lost,
    // refused or never published.
    let parent = prop_oneof![
        Just(Parent::Root),
        any::<usize>().prop_map(Parent::Old),
        Just(Parent::Acknowledged),
        Just(Parent::Uploaded),
    ];
    let upload =
        ([0..5u8, 0..5u8], parent).prop_map(|(contents, parent)| Step::Upload { contents, parent });
    let snapshot =
        (any::<usize>(), 0..5u8).prop_map(|(base, content)| Step::Snapshot { base, content });
    let by = || prop_oneof![2 => Just(Compactor::This), 1 => Just(Compactor::Second)];
    let compact = (by(), any::<bool>(), prop::option::of(compaction_fault()))
        .prop_map(|(by, gc, fault)| Step::Compact { by, gc, fault });
    let hold = (by(), any::<bool>()).prop_map(|(by, gc)| Step::HoldCompaction { by, gc });
    let damage =
        (any::<usize>(), any::<usize>()).prop_map(|(entry, record)| Step::Damage { entry, record });
    let elsewhere = [0..5u8, 0..5u8].prop_map(|contents| Step::PublishElsewhere { contents });
    prop_oneof![
        6 => upload,
        7 => (any::<usize>(), prop::option::of(fault())).prop_map(|(op, fault)| Step::Publish(op, fault)),
        2 => snapshot,
        2 => (0..5u8).prop_map(|content| Step::Land { content }),
        1 => Just(Step::Restart),
        2 => Just(Step::LoseDisk),
        3 => compact,
        2 => hold,
        1 => damage,
        1 => elsewhere,
    ]
}

fn bytes(content: u8) -> Vec<u8> {
    vec![content, 0, 0xff, content]
}

fn file_id(bytes: &[u8]) -> Vec<u8> {
    git_object::id(Kind::Blob, bytes)
        .unwrap()
        .as_bytes()
        .to_vec()
}

/// A commit and what a client may expect of it.
#[derive(Clone)]
struct Commit {
    id: Vec<u8>,
    contents: [u8; 2],
    /// Files that may be gone because v0.5.0 lost them in a commit below, where
    /// they have the same path. Only new work has to bring its objects.
    may_miss: [bool; 2],
    /// The old commit that it is, or the nearest one below it.
    old: Option<usize>,
}

impl Commit {
    fn assert_is_in(&self, repo: &Repository) {
        for (i, name) in NAMES.iter().enumerate() {
            if !self.may_miss[i] {
                let read = read(repo, &to_hex(&self.id), name);
                let commit = to_hex(&self.id);
                assert_eq!(read, Ok(bytes(self.contents[i])), "{name} in {commit}");
            }
        }
    }
}

struct Uploaded {
    op: Operation,
    commit: Commit,
    /// Its server lost the disk after this upload, or after one below it.
    lost: bool,
}

struct Old {
    commit: Commit,
    on_the_last: bool,
    /// A view has it or a commit above it. No view names a predecessor.
    is_shown: bool,
    /// The bucket did not have all of it, or of a commit below it.
    has_gap: bool,
    /// Also the disk that could fill the gap is lost.
    lost: bool,
}

/// A compaction that has its cut and waits before it writes anything.
struct Held {
    by: Compactor,
    faults: Arc<FaultPoints>,
    result: std::thread::JoinHandle<anyhow::Result<()>>,
}

struct World {
    host: Host,
    faults: Arc<FaultPoints>,
    disk: u32,
    repo: Option<Arc<Repository>>,
    /// The second host. It opens when a step needs it, and keeps its disk.
    second: Option<(Arc<Repository>, Arc<FaultPoints>)>,
    held: Vec<Held>,
    /// The second host moved the index, and no publish here has lost for it.
    /// All clients work on this operation. On a newer one their views, which
    /// name one commit, would abandon the commits of the others. The server
    /// then rebases the same commit more than once in one second, and jj-lib
    /// refuses to merge operations that hold the identical result.
    initial_op: Vec<u8>,
    old: Vec<Old>,
    uploaded: Vec<Uploaded>,
    acknowledged: Vec<Commit>,
    /// What the second host acknowledged. The clients of this host do not build
    /// on it, because this host may not have it yet.
    elsewhere: Vec<Commit>,
    /// The commits that this host landed, each with a file of its own.
    landed: Vec<(String, String, u8)>,
    next_change: u8,
}

impl World {
    fn new(old: &OldBucket) -> Self {
        let mut world = Self {
            host: Host::new(),
            faults: Arc::default(),
            disk: 0,
            repo: None,
            second: None,
            held: Vec::new(),
            initial_op: Vec::new(),
            old: Vec::new(),
            uploaded: Vec::new(),
            acknowledged: Vec::new(),
            elsewhere: Vec::new(),
            landed: Vec::new(),
            next_change: 0,
        };
        world.start();
        world.initial_op = initial_op(world.repo());
        world.publish_old(old);
        world.start();
        world
    }

    /// Publish these commits, then take from the bucket what v0.5.0 lost.
    fn publish_old(&mut self, old: &OldBucket) {
        let mut lost: HashSet<Vec<u8>> = HashSet::new();
        // What the bucket has for certain. The compaction of v0.5.0 failed if a
        // commit in a view was not whole, and without a checkpoint no server
        // opens a bucket that misses a commit of an operation.
        let mut shown: HashSet<Vec<u8>> = HashSet::new();
        for (i, new) in old.commits.iter().enumerate() {
            let below = self.old.last().filter(|_| new.on_the_last);
            let below = below.map(|old| old.commit.id.clone());
            let (id, files) = self.upload_commit(new.contents, below.as_deref());
            let repo = self.repo();
            let op = if new.is_hidden {
                let file = upload_file(repo, b"shown");
                let shown = upload_commit(repo, self.next_change, None, &[("shown", &file)]);
                upload_rewrite(repo, &self.initial_op, &id, &shown)
            } else {
                shown.insert(id.clone());
                upload_operation(repo, &self.initial_op, &id)
            };
            publish(repo, &op);
            lost.extend(match new.lost {
                None => None,
                Some(Part::File(file)) => Some(files[file].clone()),
                Some(Part::Commit) => Some(id.clone()),
            });
            self.old.push(Old {
                commit: Commit {
                    id,
                    contents: new.contents,
                    may_miss: [false; 2],
                    old: Some(i),
                },
                on_the_last: new.on_the_last && i > 0,
                is_shown: false,
                has_gap: false,
                lost: false,
            });
        }
        // A view shows also what is below its commit.
        for (i, new) in old.commits.iter().enumerate().rev() {
            if new.on_the_last && i > 0 && shown.contains(&self.old[i].commit.id) {
                shown.insert(self.old[i - 1].commit.id.clone());
            }
        }
        for old in &mut self.old {
            old.is_shown = shown.contains(&old.commit.id);
        }
        let file_ids = |commit: &Commit| commit.contents.map(|content| file_id(&bytes(content)));
        if old.is_compacted {
            for old in &self.old {
                if old.is_shown {
                    shown.extend(file_ids(&old.commit));
                }
            }
        } else {
            shown.extend(self.old.iter().map(|old| old.commit.id.clone()));
        }
        lost.retain(|id| !shown.contains(id));

        let repo = &**self.repo.as_ref().unwrap();
        if old.is_compacted {
            repo.compact_sync(true).unwrap();
            let lost: Vec<&[u8]> = lost.iter().map(|id| &id[..]).collect();
            pack_without(repo, &lost);
        }
        for key in repo.bucket.list_prefix("wal/").unwrap() {
            let mut entry = WalEntry::decode(&repo.bucket.get(&key).unwrap().unwrap()).unwrap();
            entry.records.retain(|record| !lost.contains(&record.id));
            let bytes = entry.encode().unwrap();
            repo.bucket.put_overwrite(&key, &bytes).unwrap();
        }
        for i in 0..self.old.len() {
            let gap_below = self.old[i].on_the_last && self.old[i - 1].has_gap;
            let Old {
                commit, has_gap, ..
            } = &mut self.old[i];
            let commit_is_lost = lost.contains(&commit.id);
            commit.may_miss = file_ids(commit).map(|id| commit_is_lost || lost.contains(&id));
            *has_gap = gap_below || commit.may_miss.contains(&true);
        }
    }

    fn upload_commit(
        &mut self,
        contents: [u8; 2],
        parent: Option<&[u8]>,
    ) -> (Vec<u8>, [Vec<u8>; 2]) {
        self.next_change += 1;
        let repo = self.repo();
        let files = contents.map(|content| upload_file(repo, &bytes(content)));
        let named = [(NAMES[0], &files[0][..]), (NAMES[1], &files[1][..])];
        let id = upload_commit(repo, self.next_change, parent, &named);
        (id, files)
    }

    fn start(&mut self) {
        self.end_held(Compactor::This);
        self.repo = None;
        self.faults = Arc::default();
        let disk = self.host.root.path().join(format!("disk-{}", self.disk));
        let faults = self.faults.clone();
        let repo = Repository::new_with_faults(&settings(), disk, Some(&self.host.bucket), faults);
        self.repo = Some(Arc::new(repo.unwrap()));
    }

    fn second(&mut self) -> (Arc<Repository>, Arc<FaultPoints>) {
        let root = self.host.root.path();
        let open = || {
            let faults: Arc<FaultPoints> = Arc::default();
            let (disk, bucket) = (root.join("second"), Some(&self.host.bucket[..]));
            let repo = Repository::new_with_faults(&settings(), disk, bucket, faults.clone());
            (Arc::new(repo.unwrap()), faults)
        };
        self.second.get_or_insert_with(open).clone()
    }

    fn repo(&self) -> &Repository {
        self.repo.as_ref().unwrap()
    }

    fn upload(&mut self, contents: [u8; 2], parent: Parent) {
        let (parent, lost) = match (parent, self.acknowledged.last(), self.uploaded.last()) {
            (Parent::Old(i), _, _) if !self.old.is_empty() => {
                let old = &self.old[i % self.old.len()];
                (Some(old.commit.clone()), old.lost)
            }
            (Parent::Acknowledged, Some(commit), _) => (Some(commit.clone()), false),
            (Parent::Uploaded, _, Some(below)) => (Some(below.commit.clone()), below.lost),
            _ => (None, false),
        };
        let (id, _) = self.upload_commit(contents, parent.as_ref().map(|parent| &parent.id[..]));
        let may_miss = std::array::from_fn(|i| {
            let same = |parent: &Commit| parent.may_miss[i] && parent.contents[i] == contents[i];
            parent.as_ref().is_some_and(same)
        });
        let op = upload_operation(self.repo(), &self.initial_op, &id);
        let commit = Commit {
            id,
            contents,
            may_miss,
            old: parent.and_then(|parent| parent.old),
        };
        self.uploaded.push(Uploaded { op, commit, lost });
    }

    /// Whether nobody has all of the old commits below this one any more.
    fn is_on_lost(&self, commit: &Commit) -> bool {
        commit.old.is_some_and(|old| self.old[old].lost)
    }

    /// The server acknowledged work on top of this commit. If its disk could
    /// fill the gaps below, it did.
    fn fill_gaps_below(&mut self, mut nearest: Option<usize>) {
        while let Some(i) = nearest {
            let old = &mut self.old[i];
            if old.lost {
                return;
            }
            old.has_gap = false;
            old.commit.may_miss = [false; 2];
            nearest = old.on_the_last.then(|| i - 1);
        }
    }

    fn snapshot(&mut self, base: usize, content: u8) {
        let old = self.old.iter().map(|old| (&old.commit, old.lost));
        let uploaded = self.uploaded.iter().map(|new| (&new.commit, new.lost));
        let bases: Vec<_> = old.chain(uploaded).collect();
        if bases.is_empty() {
            return;
        }
        let (base, lost) = bases[base % bases.len()];
        let workspace = format!("w{}", self.next_change);
        let commit = to_hex(&base.id);
        let [name, _] = NAMES;
        let saved = snapshot_on(
            self.repo(),
            &workspace,
            Some(&commit),
            name,
            &bytes(content),
        );
        let contents = [content, base.contents[1]];
        let old = base.old;
        self.next_change += 1;
        match saved {
            Ok(saved) => {
                self.acknowledged.push(Commit {
                    id: from_hex(&saved).unwrap(),
                    contents,
                    may_miss: [false; 2],
                    old,
                });
                self.fill_gaps_below(old);
            }
            Err(error) => assert!(lost, "{error:#}"),
        }
    }

    fn land(&mut self, content: u8) {
        self.next_change += 1;
        let name = format!("landed-{}", self.next_change);
        let saved = snapshot(self.repo(), &name, &name, &bytes(content));
        let commit = land(self.repo(), &saved);
        self.landed.push((commit, name, content));
    }

    fn publish(&mut self, index: usize, fault: Option<Fault>) {
        if self.uploaded.is_empty() {
            return;
        }
        match fault {
            None => {}
            Some(Fault::WalWrite) => self.faults.fail_wal_writes(1),
            Some(Fault::IndexWrite(count)) => self.faults.fail_index_writes(count),
            Some(Fault::IndexRace(count)) => self.faults.set_index_cas_conflicts(count),
            Some(Fault::Crash(window)) => self.faults.crash_at(Some(window)),
            Some(Fault::Local(window)) => self.faults.fail_at(Some(window)),
            Some(Fault::IndexReply(nth)) => self.faults.lose_index_reply(nth),
        }
        let index = index % self.uploaded.len();
        // Also a publish that reports an error can be in the index.
        if let Some(old) = self.uploaded[index].commit.old {
            self.old[old].is_shown = true;
        }
        let uploaded = &self.uploaded[index];
        let version = self.repo().get_heads_sync().unwrap().version;
        match publish_at(self.repo(), &uploaded.op, version) {
            Ok(result) if result.ok => {
                let uploaded = self.uploaded.remove(index);
                self.fill_gaps_below(uploaded.commit.old);
                self.acknowledged.push(uploaded.commit);
            }
            Ok(_) => panic!("a publish lost a race that nobody ran"),
            Err(error) if error.is::<MissingObject>() => {
                let is_lost = uploaded.lost || self.is_on_lost(&uploaded.commit);
                assert!(is_lost, "{error:#}");
            }
            Err(error) => assert!(fault.is_some(), "{error:#}"),
        }
        if self.faults.halted() {
            self.start();
        }
        self.faults.fail_wal_writes(0);
        self.faults.fail_index_writes(0);
        self.faults.set_index_cas_conflicts(0);
        self.faults.crash_at(None);
        self.faults.lose_index_reply(0);
    }

    fn publish_elsewhere(&mut self, contents: [u8; 2]) {
        let (second, _) = self.second();
        let files = contents.map(|content| upload_file(&second, &bytes(content)));
        let named = [(NAMES[0], &files[0][..]), (NAMES[1], &files[1][..])];
        self.next_change += 1;
        let id = upload_commit(&second, self.next_change, None, &named);
        let op = upload_operation(&second, &self.initial_op, &id);
        let version = second.get_heads_sync().unwrap().version;
        match publish_at(&second, &op, version) {
            Ok(result) => {
                assert!(result.ok, "the second host cannot follow the index");
                self.elsewhere.push(Commit {
                    id,
                    contents,
                    may_miss: [false; 2],
                    old: None,
                });
            }
            Err(error) => {
                let has_gap = self.old.iter().any(|old| old.has_gap);
                assert!(has_gap && error.is::<MissingObject>(), "{error:#}");
            }
        }
    }

    fn compactor(&mut self, by: Compactor) -> (Arc<Repository>, Arc<FaultPoints>) {
        self.end_held(by);
        match by {
            Compactor::This => (self.repo.clone().unwrap(), self.faults.clone()),
            Compactor::Second => self.second(),
        }
    }

    fn compact(&mut self, by: Compactor, gc: bool, fault: Option<CompactionFault>) {
        let (repo, faults) = self.compactor(by);
        match fault {
            None => {}
            Some(CompactionFault::Crash(window)) => faults.crash_at(Some(window)),
            Some(CompactionFault::Local(window)) => faults.fail_at(Some(window)),
            Some(CompactionFault::ManifestReply) => faults.lose_manifest_reply(),
        }
        let result = repo.compact_sync(gc).map(drop);
        drop(repo);
        let may_fail = !matches!(fault, None | Some(CompactionFault::ManifestReply));
        if !may_fail || result.is_ok() {
            result.unwrap();
        }
        if faults.halted() {
            match by {
                Compactor::This => self.start(),
                Compactor::Second => self.second = None,
            }
        }
        faults.crash_at(None);
        faults.take_lost_manifest_reply();
    }

    fn hold_compaction(&mut self, by: Compactor, gc: bool) {
        let (repo, faults) = self.compactor(by);
        faults.hold_next_compaction();
        let in_thread = faults.clone();
        let result = std::thread::spawn(move || {
            let result = repo.compact_sync(gc).map(drop);
            // If it failed before its cut.
            in_thread.hold_compaction_if_armed();
            result
        });
        faults.wait_for_held_compaction();
        self.held.push(Held { by, faults, result });
    }

    fn end_held(&mut self, by: Compactor) {
        let held = self.held.iter().position(|held| held.by == by);
        let Some(held) = held.map(|i| self.held.remove(i)) else {
            return;
        };
        held.faults.release_compaction();
        match held.result.join().unwrap() {
            // The other host was faster.
            Err(error) if format!("{error:#}").contains("manifest changed") => {}
            result => result.unwrap(),
        }
    }

    fn damage(&mut self, entry: usize, record: usize) {
        self.end_held(Compactor::This);
        let repo = self.repo();
        // jj reads operations to apply an index. It stops at a damaged one that
        // no checkpoint has.
        repo.catch_up().unwrap();
        let mut heads = index(repo).op_heads;
        if let Some(bytes) = repo.bucket.get(MANIFEST_KEY).unwrap() {
            let manifest = StoredManifest::decode(&bytes).unwrap();
            heads.extend_from_slice(manifest.op_heads());
        }
        let mut entries = repo.bucket.list_prefix("wal/").unwrap();
        // jj reads the heads before a compaction can repair them.
        entries.retain(|key| heads.iter().all(|head| wal_key(head) != *key));
        if entries.is_empty() {
            return;
        }
        let entry = repo.bucket.get(&entries[entry % entries.len()]).unwrap();
        let records = WalEntry::decode(&entry.unwrap()).unwrap().records;
        let record = &records[record % records.len()];
        let file = local_copy(repo, &(record.kind, record.id.clone()));
        if file.exists() {
            replace(&file, b"");
        }
        self.compact(Compactor::This, true, None);
        self.lose_disk();
    }

    fn lose_disk(&mut self) {
        for uploaded in &mut self.uploaded {
            uploaded.lost = true;
        }
        for old in &mut self.old {
            old.lost = old.has_gap;
        }
        self.disk += 1;
        self.start();
        let old = self.old.iter().map(|old| &old.commit);
        for commit in old.chain(&self.acknowledged).chain(&self.elsewhere) {
            commit.assert_is_in(self.repo());
        }
        for (commit, name, content) in &self.landed {
            assert_eq!(read(self.repo(), commit, name), Ok(bytes(*content)));
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, max_shrink_iters: 1000, ..Default::default() })]

    #[test]
    fn an_acknowledged_commit_survives_any_interleaving(
        old in old_bucket(),
        steps in prop::collection::vec(step(), 1..24),
    ) {
        let mut world = World::new(&old);
        for step in steps {
            match step {
                Step::Upload { contents, parent } => world.upload(contents, parent),
                Step::Publish(index, fault) => world.publish(index, fault),
                Step::Snapshot { base, content } => world.snapshot(base, content),
                Step::Land { content } => world.land(content),
                Step::Restart => world.start(),
                Step::LoseDisk => world.lose_disk(),
                Step::Compact { by, gc, fault } => world.compact(by, gc, fault),
                Step::HoldCompaction { by, gc } => world.hold_compaction(by, gc),
                Step::Damage { entry, record } => world.damage(entry, record),
                Step::PublishElsewhere { contents } => world.publish_elsewhere(contents),
            }
        }
        world.lose_disk();
        world.end_held(Compactor::Second);
        world.lose_disk();
    }
}

/// v0.5.0 lost a commit that only an operation names. The checkpoint can index
/// it, but nobody can read it again. A merge of the two heads of the checkpoint
/// has to find it in the index, whichever head jj starts from.
#[test]
fn a_checkpoint_with_two_heads_indexes_a_lost_commit_for_both() {
    let commit = |is_hidden, lost| OldCommit {
        contents: [0, 0],
        on_the_last: false,
        is_hidden,
        lost,
    };
    let mut world = World::new(&OldBucket {
        commits: vec![commit(true, Some(Part::Commit)), commit(false, None)],
        is_compacted: true,
    });
    world.lose_disk();
    world.upload([1, 4], Parent::Old(1));
    world.upload([4, 3], Parent::Uploaded);
    world.upload([3, 4], Parent::Uploaded);
    world.publish(1, None);
    world.start();
    // The host does not learn of this head before the compaction.
    world.publish(1, Some(Fault::IndexReply(1)));
    world.compact(Compactor::This, false, None);
    world.upload([1, 2], Parent::Uploaded);
    world.upload([2, 4], Parent::Uploaded);
    world.publish(0, Some(Fault::Local(CrashWindow::AfterWalWrite)));
    world.publish(2, None);
    world.lose_disk();
}

/// v0.5.0 lost a file that only the disk of this host still has. Another host
/// compacts, and cannot know that. The next work here brings the file back.
#[test]
fn a_host_fills_a_gap_in_the_checkpoint_of_another_host() {
    for restarts in [false, true] {
        let mut world = World::new(&OldBucket {
            commits: vec![OldCommit {
                contents: [2, 0],
                on_the_last: false,
                is_hidden: false,
                lost: Some(Part::File(0)),
            }],
            is_compacted: false,
        });
        world.compact(Compactor::Second, false, None);
        if restarts {
            world.start();
        }
        world.upload([0, 0], Parent::Old(0));
        world.publish(0, None);
        world.lose_disk();
    }
}
