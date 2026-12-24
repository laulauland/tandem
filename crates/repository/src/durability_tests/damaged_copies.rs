//! A compaction deletes the entries of what it packs, so it packs only bytes
//! that give the id of their object.

use super::compactions::{pack_like_an_old_release, pack_with, pack_wrong};
use super::gaps::local_file;
use super::incremental::{contents, History};
use super::raw_objects::{import_tree, raw_commit, tree_of, upload_commit_of};
use super::*;
use crate::closure::ObjectKey;
use crate::record::is_loss;
use crate::storage_v2::catalog_kind;
use crate::NotFound;

const KINDS: [RecordKind; 6] = [
    RecordKind::File,
    RecordKind::Symlink,
    RecordKind::Tree,
    RecordKind::Commit,
    RecordKind::View,
    RecordKind::Operation,
];

#[derive(Debug, Clone, Copy)]
enum Damage {
    /// An empty view is valid, as is an empty operation.
    Empty,
    Truncated,
    /// The good contents of another object of this kind.
    Other,
}

const DAMAGES: [Damage; 3] = [Damage::Empty, Damage::Truncated, Damage::Other];

/// An operation that adds one object of each kind, and more history on top.
struct Saved {
    operation: Vec<u8>,
    /// What the entry of the operation has.
    objects: Vec<(ObjectKey, Vec<u8>)>,
    /// Another object of each kind.
    others: Vec<ObjectKey>,
    later: History,
}

impl Saved {
    fn new(repo: &Repository) -> Self {
        let mut later = History::new(repo);
        let mut commits = [b"other", b"saved"].map(|bytes| {
            let file = upload_file(repo, bytes);
            let target = [b"to-", &bytes[..]].concat();
            let link = repo.put_object_sync("symlink", &target).unwrap().0;
            let raw = tree_of(&[("120000", "link", &link), ("100644", "note", &file)]);
            let commit = upload_commit_of(repo, None, &[&import_tree(repo, &raw)]);
            let op = upload_operation(repo, &later.parent, &commit);
            publish(repo, &op);
            later.parent.clone_from(&op.id);
            let entry = repo.fetch_wal_entry(&to_hex(&op.id)).unwrap();
            let records = entry.records.into_iter();
            let objects: Vec<_> = records.map(|r| ((r.kind, r.id), r.data)).collect();
            assert_eq!(objects.len(), KINDS.len());
            (op.id, objects)
        });
        let (operation, objects) = std::mem::take(&mut commits[1]);
        let others = commits[0].1.iter().map(|(key, _)| key.clone()).collect();
        later.save(repo);
        later.save(repo);
        Self {
            operation,
            objects,
            others,
            later,
        }
    }

    fn entry_key(&self) -> String {
        wal_key(&to_hex(&self.operation))
    }

    fn object(&self, kind: RecordKind) -> &(ObjectKey, Vec<u8>) {
        let mut objects = self.objects.iter();
        objects.find(|((of, _), _)| *of == kind).unwrap()
    }

    /// Damage the local copy. Returns the file and what it had.
    fn damage(
        &self,
        repo: &Repository,
        kind: RecordKind,
        damage: Damage,
    ) -> (std::path::PathBuf, Vec<u8>) {
        let file = local_copy(repo, &self.object(kind).0);
        let good = std::fs::read(&file).unwrap();
        let other = self.others.iter().find(|(of, _)| *of == kind).unwrap();
        let bad = match damage {
            Damage::Empty => Vec::new(),
            Damage::Truncated => good[..good.len() / 2].to_vec(),
            Damage::Other => std::fs::read(local_copy(repo, other)).unwrap(),
        };
        assert_ne!(bad, good);
        replace(&file, &bad);
        // It may have the good contents of a file.
        let cache = repo.repo_dir().join("tandem/nvme-cache");
        if cache.exists() {
            std::fs::remove_dir_all(cache).unwrap();
        }
        (file, good)
    }

    /// Let the entry of the operation have other bytes under the id.
    fn damage_entry(&self, repo: &Repository, kind: RecordKind) {
        let bytes = repo.bucket.get(&self.entry_key()).unwrap().unwrap();
        let mut entry = WalEntry::decode(&bytes).unwrap();
        let record = entry.records.iter_mut().find(|record| record.kind == kind);
        record.unwrap().data.clear();
        let bytes = entry.encode().unwrap();
        repo.bucket
            .put_overwrite(&self.entry_key(), &bytes)
            .unwrap();
    }

    /// What a host without a disk gives for the objects is what was published.
    fn assert_is_in_the_bucket(&self, host: &Host, except: Option<RecordKind>) {
        let cold = host.start_on_new_disk().unwrap();
        for ((kind, id), data) in &self.objects {
            if Some(*kind) == except {
                continue;
            }
            let found = match kind {
                RecordKind::View => cold.get_view_sync(id).unwrap(),
                RecordKind::Operation => cold.get_operation_sync(id).unwrap(),
                _ => {
                    let record = cold.read_record(&(*kind, id.clone())).unwrap();
                    record.unwrap().data
                }
            };
            assert_eq!(&found, data, "{kind:?}");
        }
        self.later.assert_is_in(&cold);
    }
}

/// The file that this disk has for an object.
pub(super) fn local_copy(repo: &Repository, (kind, id): &ObjectKey) -> std::path::PathBuf {
    match kind {
        RecordKind::View => repo.op_store_path.join("views").join(to_hex(id)),
        RecordKind::Operation => repo.op_store_path.join("operations").join(to_hex(id)),
        _ => local_file(repo, id),
    }
}

/// Git makes its files read-only.
pub(super) fn replace(file: &Path, bytes: &[u8]) {
    std::fs::remove_file(file).unwrap();
    std::fs::write(file, bytes).unwrap();
}

/// The checkpoint does not know of anything that is lost.
fn assert_is_whole(repo: &Repository, case: impl std::fmt::Debug) {
    let checkpoint = repo.catalog.checkpoint();
    let unfinished = checkpoint.unfinished_operations().count();
    let parts = checkpoint.objects().filter(|(_, _, at)| at.incomplete);
    let parts: Vec<u8> = parts.map(|(kind, _, _)| kind).collect();
    assert_eq!((unfinished, parts), (0, Vec::new()), "{case:?}");
}

/// The entry has the good copy, and the compaction deletes it.
#[test]
fn a_damaged_local_copy_is_not_packed() {
    for kind in KINDS {
        for damage in DAMAGES {
            let host = Host::new();
            let repo = host.start();
            let saved = Saved::new(&repo);
            let (file, _) = saved.damage(&repo, kind, damage);
            drop(repo);

            let repo = host.start();
            repo.compact_sync(true).unwrap();
            assert!(!repo.bucket.exists(&saved.entry_key()).unwrap());
            assert_is_whole(&repo, (kind, damage));
            saved.assert_is_in_the_bucket(&host, None);
            // The disk has a good copy again.
            let (key, data) = saved.object(kind);
            if matches!(kind, RecordKind::View | RecordKind::Operation) {
                assert_eq!(&std::fs::read(file).unwrap(), data);
            } else {
                assert!(repo.has_sound_copy(&key.1).unwrap(), "{kind:?} {damage:?}");
            }
        }
    }
}

/// The checkpoint of an old release has the good copy.
#[test]
fn a_conversion_takes_the_good_copy_from_a_segment() {
    for kind in KINDS {
        for damage in DAMAGES {
            let host = Host::new();
            let repo = host.start();
            let saved = Saved::new(&repo);
            repo.compact_sync(true).unwrap();
            pack_like_an_old_release(&repo);
            saved.damage(&repo, kind, damage);
            drop(repo);

            let repo = host.start();
            repo.compact_sync(true).unwrap();
            assert_eq!(repo.catalog.checkpoint().legacy_key(), None);
            assert_is_whole(&repo, (kind, damage));
            let (key, _) = saved.object(kind);
            // The walk follows these. It does not read a file that is packed.
            if matches!(kind, RecordKind::Tree | RecordKind::Commit) {
                assert!(repo.has_sound_copy(&key.1).unwrap(), "{kind:?} {damage:?}");
            }
            saved.assert_is_in_the_bucket(&host, None);
        }
    }
}

/// A release that packed the disk without a check has a bad copy, and the entry
/// is still there because it kept the entries.
#[test]
fn a_conversion_replaces_a_damaged_record_of_a_segment() {
    for kind in [RecordKind::View, RecordKind::Operation, RecordKind::File] {
        let host = Host::new();
        let repo = host.start();
        let saved = Saved::new(&repo);
        repo.compact_sync(false).unwrap();
        let (key, _) = saved.object(kind);
        super::compactions::pack_with(&repo, &key.1, b"");
        saved.damage(&repo, kind, Damage::Empty);
        drop(repo);

        host.start().compact_sync(true).unwrap();
        saved.assert_is_in_the_bucket(&host, None);
    }
}

/// Read an object as a client does.
fn get(repo: &Repository, (kind, id): &ObjectKey) -> anyhow::Result<Vec<u8>> {
    match kind {
        RecordKind::View => repo.get_view_sync(id),
        RecordKind::Operation => repo.get_operation_sync(id),
        _ => repo.get_object_sync(crate::bucket::object_kind_for_record(*kind).unwrap(), id),
    }
}

/// The segment is intact, so its hash and checksums say nothing. A read must not
/// give the bytes of another object, and the answer is the one for a lost object.
#[test]
fn wrong_bytes_in_a_segment_are_a_lost_object() {
    for (kind, is_old) in KINDS
        .iter()
        .flat_map(|kind| [(*kind, false), (*kind, true)])
    {
        let host = Host::new();
        let repo = host.start();
        let saved = Saved::new(&repo);
        repo.compact_sync(true).unwrap();
        let (key, _) = saved.object(kind);
        let good = get(&repo, key).unwrap();
        let other = saved.others.iter().find(|(of, _)| *of == kind).unwrap();
        let packed_other = repo.catalog.fetch_unchecked(catalog_kind(kind), &other.1);
        let mut bads = vec![b"damaged".to_vec(), Vec::new()];
        match kind {
            RecordKind::Tree => bads.push(git_object::raw_record(Kind::Tree, b"")),
            RecordKind::Commit => {
                let raw = raw_commit(&repo, &other.1);
                bads.push(git_object::raw_record(Kind::Commit, &raw));
            }
            _ => {}
        }
        // jj's form of another tree or commit is what v0.5.0 made of an import,
        // and its checkpoints do not say where they did that.
        if !is_old || !matches!(kind, RecordKind::Tree | RecordKind::Commit) {
            bads.push(packed_other.unwrap().unwrap());
        }
        for bad in &bads {
            if is_old {
                pack_with(&repo, &key.1, bad);
            } else {
                pack_wrong(&repo, key, bad);
            }
            let cold = host.start_on_new_disk().unwrap();
            for _ in 0..2 {
                let counted = lost_objects(&cold);
                let error = get(&cold, key).expect_err(&format!("{kind:?}: {bad:?}"));
                assert!(error.is::<NotFound>(), "{kind:?}: {error:#}");
                assert!(lost_objects(&cold) > counted, "{kind:?}: {bad:?}");
            }
            if !matches!(kind, RecordKind::View | RecordKind::Operation) {
                let error = cold.why_missing(key);
                assert!(is_loss(&error), "{kind:?}: {error:#}");
            }
            // The disk that wrote it has a good copy.
            assert_eq!(get(&host.start(), key).unwrap(), good, "{kind:?}");
        }
    }
}

/// Nobody has a good copy, and the entry is gone.
#[test]
fn a_conversion_goes_on_without_a_view() {
    let host = Host::new();
    let repo = host.start();
    let saved = Saved::new(&repo);
    repo.compact_sync(true).unwrap();
    let (key, _) = saved.object(RecordKind::View);
    super::compactions::pack_with(&repo, &key.1, b"");
    saved.damage(&repo, RecordKind::View, Damage::Empty);
    drop(repo);

    let repo = host.start();
    repo.compact_sync(true).unwrap();
    assert!(repo.catalog.checkpoint().unfinished_operations().count() > 0);
    saved.assert_is_in_the_bucket(&host, Some(RecordKind::View));
}

/// The replay stops at an operation of the checkpoint, so it checks that one.
#[test]
fn an_open_repairs_the_operation_that_a_replay_stops_at() {
    for kind in [RecordKind::View, RecordKind::Operation] {
        let host = Host::new();
        let repo = host.start();
        let saved = Saved::new(&repo);
        repo.compact_sync(true).unwrap();
        let entry = repo.fetch_wal_entry(&to_hex(&saved.later.parent)).unwrap();
        let record = entry.records.iter().find(|record| record.kind == kind);
        let record = record.unwrap();
        let file = local_copy(&repo, &(kind, record.id.clone()));
        drop(repo);
        let mut later = saved.later;
        later.save(&host.start_on_new_disk().unwrap());

        replace(&file, b"");
        later.assert_is_in(&host.start());
        assert_eq!(std::fs::read(file).unwrap(), record.data);
    }
}

/// Nobody can say that a file is damaged if the disk does not give it.
#[test]
fn a_file_that_cannot_be_read_is_not_a_damaged_one() {
    let host = Host::new();
    let repo = host.start();
    let saved = Saved::new(&repo);
    let (key, _) = saved.object(RecordKind::View);
    let file = local_copy(&repo, key);
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    assert!(repo.local_metadata(key).is_err());
}

/// Nobody has a good copy. The entry stays, all other work goes on, and the
/// object is packed when it comes back.
#[test]
fn an_object_without_a_good_copy_waits_in_its_entry() {
    for kind in KINDS {
        let host = Host::new();
        let repo = host.start();
        let mut saved = Saved::new(&repo);
        // jj has indexed the commit, as each reader and each land make it do.
        saved.later.assert_is_in(&repo);
        let (file, good) = saved.damage(&repo, kind, Damage::Empty);
        saved.damage_entry(&repo, kind);
        // The compaction after a restart reads the disk again.
        drop(repo);

        let repo = host.start();
        let done = repo.compact_sync(true).unwrap();
        // Nobody knows what is below a lost operation, so those entries stay too.
        let is_history_cut = kind == RecordKind::Operation;
        assert!(done.packed_objects > 0, "{kind:?}");
        assert_eq!(done.swept_wal_entries == 0, is_history_cut, "{kind:?}");
        assert!(repo.bucket.exists(&saved.entry_key()).unwrap(), "{kind:?}");
        assert!(!repo.needs_background_compaction().unwrap());
        repo.compact_sync(true).unwrap();
        let before = contents(&host);
        repo.compact_sync(true).unwrap();
        assert!(contents(&host) == before, "{kind:?}");

        saved.later.save(&repo);
        repo.compact_sync(true).unwrap();
        assert!(repo.bucket.exists(&saved.entry_key()).unwrap(), "{kind:?}");
        assert!(repo.catalog.checkpoint().unfinished_operations().count() > 0);
        if is_history_cut {
            saved.later.assert_is_in(&host.start_on_new_disk().unwrap());
        } else {
            saved.assert_is_in_the_bucket(&host, Some(kind));
        }

        replace(&file, &good);
        drop(repo);
        let repo = host.start();
        repo.compact_sync(true).unwrap();
        assert!(!repo.bucket.exists(&saved.entry_key()).unwrap(), "{kind:?}");
        assert_is_whole(&repo, kind);
        saved.assert_is_in_the_bucket(&host, None);
    }
}

/// An entry that cannot be decoded is not a reason to stop, but nobody can say
/// what it has, so it stays.
#[test]
fn an_entry_that_cannot_be_decoded_stays() {
    let host = Host::new();
    let repo = host.start();
    let saved = Saved::new(&repo);
    let damaged = b"not an entry";
    repo.bucket
        .put_overwrite(&saved.entry_key(), damaged)
        .unwrap();
    for _ in 0..2 {
        repo.compact_sync(true).unwrap();
        let stored = repo.bucket.get(&saved.entry_key()).unwrap();
        assert_eq!(stored.as_deref(), Some(&damaged[..]));
    }
    saved.assert_is_in_the_bucket(&host, None);
}

/// Without the heads nobody can open the repository.
#[test]
fn a_compaction_does_not_go_on_without_a_head() {
    for directory in ["views", "operations"] {
        let host = Host::new();
        let repo = host.start();
        let mut saved = Saved::new(&repo);
        let head = saved.later.parent.clone();
        saved.operation.clone_from(&head);
        let entry = repo.fetch_wal_entry(&to_hex(&head)).unwrap();
        let kind = if directory == "views" {
            RecordKind::View
        } else {
            RecordKind::Operation
        };
        let record = entry.records.iter().find(|record| record.kind == kind);
        let id = to_hex(&record.unwrap().id);
        std::fs::write(repo.op_store_path.join(directory).join(&id), b"").unwrap();
        saved.damage_entry(&repo, kind);
        let before = contents(&host);

        let error = format!("{:#}", repo.compact_sync(true).unwrap_err());
        assert!(error.contains(&id), "{error}");
        assert!(contents(&host) == before);
    }
}

/// Without the commit and without an index that has it, jj cannot load the
/// repository. The index of the checkpoint before can be all that is left of
/// other lost commits, so a new checkpoint must not go without one.
#[test]
fn a_compaction_does_not_go_on_without_an_index() {
    let host = Host::new();
    let repo = host.start();
    let saved = Saved::new(&repo);
    saved.damage(&repo, RecordKind::Commit, Damage::Empty);
    saved.damage_entry(&repo, RecordKind::Commit);
    drop(repo);
    let repo = host.start();
    let entries = repo.bucket.list_prefix("wal/").unwrap();
    let error = format!("{:#}", repo.compact_sync(true).unwrap_err());
    let commit = to_hex(&saved.object(RecordKind::Commit).0 .1);
    assert!(error.contains(&commit), "{error}");
    assert_eq!(repo.bucket.list_prefix("wal/").unwrap(), entries);
    assert_eq!(repo.catalog.checkpoint().id(), None);
}

/// The contents of one segment have a limit, so many go into several.
#[test]
fn a_large_delta_takes_several_segments() {
    let host = Host::new();
    let repo = host.start();
    let mut head = initial_op(&repo);
    let mut commits = Vec::new();
    for change in 0..5 {
        let bytes = vec![change; 7 << 20];
        let (op, commit) = save_note(&repo, &head, change, &upload_file(&repo, &bytes));
        head = op.id;
        commits.push((commit, bytes));
    }
    let done = repo.compact_sync(true).unwrap();
    assert_eq!(done.new_segment_ids.len(), 2);
    assert_eq!(done.live_segments, 2);
    assert!(done.packed_raw_bytes > 35 << 20);
    let objects = repo.catalog.checkpoint().objects().count();
    assert_eq!(done.packed_objects, objects);
    drop(repo);
    let cold = host.start_on_new_disk().unwrap();
    for (commit, bytes) in commits {
        assert!(read(&cold, &commit, "note") == Ok(bytes));
    }
}

/// The user looks at an old operation after the host changed.
#[test]
fn an_old_operation_still_shows_its_commits() {
    let host = Host::new();
    let repo = host.start();
    let saved = Saved::new(&repo);
    saved.damage(&repo, RecordKind::View, Damage::Empty);
    drop(repo);
    host.start().compact_sync(true).unwrap();

    let cold = host.start_on_new_disk().unwrap();
    let id = jj_lib::op_store::OperationId::new(saved.operation.clone());
    let heads = pollster::block_on(async {
        let operation = cold.repo_loader.load_operation(&id).await.unwrap();
        let repo = cold.repo_loader.load_at(&operation).await.unwrap();
        repo.view().heads().clone()
    });
    let heads: Vec<_> = heads.iter().map(|id| id.to_bytes()).collect();
    assert_eq!(heads, [saved.object(RecordKind::Commit).0 .1.clone()]);
}
