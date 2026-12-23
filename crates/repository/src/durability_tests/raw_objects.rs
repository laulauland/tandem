//! Git allows commits and trees that jj reads but cannot write again. They must
//! come back from the bucket with the same bytes, because the id is their hash.

use super::*;
use crate::InvalidRequest;
use proptest::prelude::*;

fn is_raw(repo: &Repository, id: &[u8]) -> bool {
    let record = repo.read_record(&(RecordKind::Commit, id.to_vec()));
    git_object::raw_contents(Kind::Commit, &record.unwrap().unwrap().data).is_some()
}

pub(super) fn raw_commit(repo: &Repository, id: &[u8]) -> Vec<u8> {
    local_git_object(repo.git_backend().unwrap(), Kind::Commit, id).unwrap()
}

pub(super) fn upload_raw(repo: &Repository, raw: &[u8]) -> Vec<u8> {
    let data = git_object::raw_record(Kind::Commit, raw);
    repo.put_object_sync("commit", &data).unwrap().0
}

/// Add `line` as the last header.
pub(super) fn with_header(mut raw: Vec<u8>, line: &[u8]) -> Vec<u8> {
    let end = raw.windows(2).position(|w| w == b"\n\n").unwrap();
    raw.splice(end..end, [b"\n", line].concat());
    raw
}

#[test]
fn a_commit_with_a_change_id_and_another_header_survives_disk_loss() {
    let host = Host::new();
    let repo = host.start();
    let file = upload_file(&repo, b"promised");
    let template = upload_commit(&repo, 1, None, &[("note", &file)]);
    let raw = with_header(raw_commit(&repo, &template), b"encoding UTF-8");
    let id = upload_raw(&repo, &raw);
    publish(&repo, &upload_operation(&repo, &initial_op(&repo), &id));
    drop(repo);

    let cold = host.start_on_new_disk().unwrap();
    assert_eq!(read(&cold, &to_hex(&id), "note"), Ok(b"promised".to_vec()));
    assert_eq!(raw_commit(&cold, &id), raw);
}

/// The bucket has the parent only in a segment, and the child in the WAL.
#[test]
fn raw_history_replays_on_top_of_a_compaction() {
    let host = Host::new();
    let repo = host.start();
    let mut op = initial_op(&repo);
    let mut tip = None;
    let mut commits = Vec::new();
    for change in 1..=4 {
        let bytes = vec![change; 9];
        let file = upload_file(&repo, &bytes);
        let made = upload_commit(&repo, change, tip.as_deref(), &[("note", &file)]);
        // Commits that jj can write, and others, one on the other.
        let id = match change % 2 {
            0 => made,
            _ => upload_raw(&repo, &with_header(raw_commit(&repo, &made), b"encoding x")),
        };
        let next = upload_operation(&repo, &op, &id);
        publish(&repo, &next);
        op = next.id;
        if change == 3 {
            repo.compact_sync(true).unwrap();
        }
        tip = Some(id.clone());
        commits.push((id, bytes));
    }
    let raws: Vec<_> = commits
        .iter()
        .map(|(id, _)| raw_commit(&repo, id))
        .collect();
    drop(repo);

    let cold = host.start_on_new_disk().unwrap();
    // The newest first, so that nothing below it is on the disk yet.
    for ((id, bytes), raw) in commits.iter().zip(raws).rev() {
        assert_eq!(read(&cold, &to_hex(id), "note").as_ref(), Ok(bytes));
        assert_eq!(raw_commit(&cold, id), raw);
    }
}

/// To read the raw commit, jj goes down to its parent in the local repository.
#[test]
fn a_raw_commit_is_read_when_only_the_checkpoint_has_its_parent() {
    let host = Host::new();
    let repo = host.start();
    let file = upload_file(&repo, b"promised");
    let parent = upload_commit(&repo, 1, None, &[("note", &file)]);
    let child = upload_commit(&repo, 2, Some(&parent), &[("note", &file)]);
    let child = upload_raw(
        &repo,
        &with_header(raw_commit(&repo, &child), b"encoding x"),
    );
    assert!(!is_raw(&repo, &parent));
    publish(&repo, &upload_operation(&repo, &initial_op(&repo), &child));
    repo.compact_sync(true).unwrap();
    drop(repo);

    let cold = host.start_on_new_disk().unwrap();
    let commit = cold.store.get_commit(&CommitId::new(child)).unwrap();
    assert_eq!(commit.parent_ids(), [CommitId::new(parent)]);
}

/// The compact form is for the commits that jj makes. Conflicts, empty names and
/// zones west of Greenwich are ordinary.
#[test]
fn commits_that_jj_makes_are_stored_in_its_own_form() {
    let host = Host::new();
    let repo = host.start();
    let trees: Vec<_> = [b"1", b"2", b"3"]
        .map(|bytes| {
            let file = upload_file(&repo, bytes);
            let commit = upload_commit(&repo, 1, None, &[("note", &file)]);
            let commit = repo.commit_by_hex(&to_hex(&commit)).unwrap();
            commit.tree_ids().first().to_bytes()
        })
        .into();
    let signature = |name: &str, tz_offset| {
        Some(protos::simple_store::commit::Signature {
            name: name.into(),
            email: "someone@example.com".into(),
            timestamp: Some(protos::simple_store::commit::Timestamp {
                millis_since_epoch: 1_700_000_000_000,
                tz_offset,
            }),
        })
    };
    for root_tree in [trees[..1].to_vec(), trees.clone()] {
        let conflict_labels = match root_tree.len() {
            1 => vec![],
            _ => ["left", "base", "right"].map(String::from).to_vec(),
        };
        for (name, tz_offset) in [("Someone", -210), ("", 0), ("Zoë", 345)] {
            let commit = protos::simple_store::Commit {
                parents: vec![repo.store.root_commit_id().to_bytes()],
                root_tree: root_tree.clone(),
                conflict_labels: conflict_labels.clone(),
                change_id: vec![7; 16],
                description: format!("by {name}"),
                author: signature(name, tz_offset),
                committer: signature(name, tz_offset),
                ..Default::default()
            };
            let id = repo
                .put_object_sync("commit", &commit.encode_to_vec())
                .unwrap()
                .0;
            assert!(!is_raw(&repo, &id), "{commit:?}");
            let raw = with_header(raw_commit(&repo, &id), b"encoding x");
            assert!(is_raw(&repo, &upload_raw(&repo, &raw)));
        }
    }
}

// ─── Trees ───────────────────────────────────────────────────────────────────

/// A tree object with these entries, in this order.
pub(super) fn tree_of(entries: &[(&str, &str, &[u8])]) -> Vec<u8> {
    let entry = |(mode, name, id): &(&str, &str, &[u8])| {
        [mode.as_bytes(), b" ", name.as_bytes(), b"\0", id].concat()
    };
    entries.iter().flat_map(entry).collect()
}

/// Put a tree where an import from Git leaves it.
pub(super) fn import_tree(repo: &Repository, raw: &[u8]) -> Vec<u8> {
    let git_repo = repo.git_backend().unwrap().git_repo();
    let id = git_object::write_raw(&git_repo, Kind::Tree, raw).unwrap();
    id.as_bytes().to_vec()
}

pub(super) fn upload_commit_of(
    repo: &Repository,
    parent: Option<&[u8]>,
    trees: &[&[u8]],
) -> Vec<u8> {
    let parent = parent.unwrap_or(repo.store.root_commit_id().as_bytes());
    let commit = protos::simple_store::Commit {
        parents: vec![parent.to_vec()],
        root_tree: trees.iter().map(|id| id.to_vec()).collect(),
        change_id: vec![trees.len() as u8; 16],
        ..Default::default()
    };
    repo.put_object_sync("commit", &commit.encode_to_vec())
        .unwrap()
        .0
}

pub(super) fn publish_commit(repo: &Repository, commit: &[u8]) {
    publish(repo, &upload_operation(repo, &initial_op(repo), commit));
}

pub(super) fn raw_tree(repo: &Repository, id: &[u8]) -> Vec<u8> {
    // The first read of an object brings it from the checkpoint.
    repo.get_object_sync("tree", id).unwrap();
    local_git_object(repo.git_backend().unwrap(), Kind::Tree, id).unwrap()
}

pub(super) fn assert_has_commit(repo: &Repository, id: &[u8], raw: &[u8]) {
    let as_read = repo.get_object_sync("commit", id).unwrap();
    match local_git_object(repo.git_backend().unwrap(), Kind::Commit, id) {
        Some(local) => assert_eq!(local, raw),
        // The checkpoint has it in jj's form, so jj must write it.
        None => assert_eq!(repo.put_object_sync("commit", &as_read).unwrap().0, id),
    }
}

pub(super) fn assert_has_tree(repo: &Repository, id: &[u8], raw: &[u8]) {
    let as_read = repo.get_object_sync("tree", id).unwrap();
    match local_git_object(repo.git_backend().unwrap(), Kind::Tree, id) {
        Some(local) => assert_eq!(local, raw),
        // The checkpoint has it in jj's form, so jj must write it.
        None => assert_eq!(repo.put_object_sync("tree", &as_read).unwrap().0, id),
    }
}

/// A Git repository as an old Git client left it: group-writable files, also
/// below a directory.
pub(super) struct OldRepository {
    pub(super) path: std::path::PathBuf,
    pub(super) commit: String,
    pub(super) trees: Vec<(Vec<u8>, Vec<u8>)>,
}

pub(super) fn old_repository(host: &Host) -> OldRepository {
    let path = host.root.path().join("source");
    std::fs::create_dir(&path).unwrap();
    git(&path, &["init", "-q", "-b", "main"]);
    std::fs::write(path.join("note"), b"old\x00\xff").unwrap();
    std::fs::write(path.join("run"), b"#!/bin/sh\n").unwrap();
    let blob = |name| from_hex(git(&path, &["hash-object", "-w", name]).trim()).unwrap();
    let (note, run) = (blob("note"), blob("run"));
    let mut trees = Vec::new();
    let mut write_tree = |raw: Vec<u8>| {
        std::fs::write(path.join("tree"), &raw).unwrap();
        let args = ["hash-object", "-w", "-t", "tree", "--literally", "tree"];
        let id = git(&path, &args).trim().to_owned();
        trees.push((from_hex(&id).unwrap(), raw));
        id
    };
    let below = write_tree(tree_of(&[
        ("100664", "note", &note),
        ("100775", "run", &run),
    ]));
    let below = from_hex(&below).unwrap();
    let root = write_tree(tree_of(&[
        ("40000", "dir", &below),
        ("100664", "note", &note),
        ("100775", "run", &run),
    ]));
    let commit = git(&path, &["commit-tree", "-m", "old", &root])
        .trim()
        .to_owned();
    git(&path, &["update-ref", "refs/heads/main", &commit]);
    OldRepository {
        path,
        commit,
        trees,
    }
}

pub(super) fn import(host: &Host, source: &Path) -> anyhow::Result<Repository> {
    let disk = host.root.path().join("disk");
    Repository::import_local_git(&settings(), disk, Some(&host.bucket), source, None)
        .map(|(repo, _)| repo)
}

fn assert_has_the_old_repository(repo: &Repository, old: &OldRepository) {
    for path in ["note", "dir/note"] {
        assert_eq!(read(repo, &old.commit, path), Ok(b"old\x00\xff".to_vec()));
    }
    for (id, raw) in &old.trees {
        assert_eq!(&raw_tree(repo, id), raw);
    }
}

/// Git once wrote group-writable files. jj reads them as ordinary ones, and
/// would write the tree under another id.
#[test]
fn an_import_with_old_file_modes_survives_disk_loss() {
    for compactions in 0..3 {
        let host = Host::new();
        let old = old_repository(&host);
        let mut repo = import(&host, &old.path).unwrap();
        for _ in 0..compactions {
            repo.compact_sync(true).unwrap();
            drop(repo);
            // Each compaction but the first works from the checkpoint alone.
            repo = host.start_on_new_disk().unwrap();
        }
        // New work next to the old trees. Its shard relies on them.
        let saved = snapshot_on(&repo, "agent", Some("main"), "dir/new", b"new").unwrap();
        drop(repo);

        let cold = host.start_on_new_disk().unwrap();
        assert_has_the_old_repository(&cold, &old);
        assert_eq!(read(&cold, &saved, "dir/new"), Ok(b"new".to_vec()));
        assert_eq!(read(&cold, &saved, "note"), Ok(b"old\x00\xff".to_vec()));

        // Out again, as Git had it.
        let bundle = cold.export_git_bundle_sync(None, None).unwrap();
        std::fs::write(host.root.path().join("bundle"), bundle).unwrap();
        git(
            host.root.path(),
            &["clone", "-q", "-b", "main", "bundle", "out"],
        );
        let out = host.root.path().join("out");
        git(&out, &["fsck", "--full"]);
        assert_eq!(git(&out, &["rev-parse", "HEAD"]).trim(), old.commit);
        assert_eq!(std::fs::read(out.join("dir/note")).unwrap(), b"old\x00\xff");
    }
}

/// jj stores a conflicted commit as a Git tree that copies the first side, and
/// looks for that side only on the local disk.
#[test]
fn a_conflict_with_a_raw_side_survives_disk_loss() {
    for compact in [false, true] {
        let host = Host::new();
        let repo = host.start();
        let sides = [b"1", b"2", b"3"].map(|bytes| {
            let file = upload_file(&repo, bytes);
            import_tree(&repo, &tree_of(&[("100664", "note", &file)]))
        });
        let sides = sides.each_ref().map(Vec::as_slice);
        let commit = upload_commit_of(&repo, None, &sides);
        publish_commit(&repo, &commit);
        if compact {
            repo.compact_sync(true).unwrap();
        }
        drop(repo);

        let cold = host.start_on_new_disk().unwrap();
        // A child that has the same conflict is written on the cold host.
        let child = upload_commit_of(&cold, Some(&commit), &sides);
        publish_commit(&cold, &child);
        drop(cold);
        let cold = host.start_on_new_disk().unwrap();
        for id in [&commit, &child] {
            let commit = cold.commit_by_hex(&to_hex(id)).unwrap();
            let trees: Vec<_> = commit.tree_ids().iter().map(|id| id.to_bytes()).collect();
            assert_eq!(trees, sides);
        }
        for side in sides {
            raw_tree(&cold, side);
        }
        // An export has the tree that the commit names for Git.
        let main = ("refs/heads/main".to_owned(), CommitId::new(child));
        let (_export, git_dir) = cold.materialize_git_refs_to_temp_repo(&[main]).unwrap();
        git(&git_dir, &["fsck", "--full"]);
    }
}

/// v0.5.0 packed the form that jj reads, so the bytes of the original are lost
/// with the disk. A compaction while the disk is there saves them.
#[test]
fn a_compaction_corrects_the_trees_of_an_old_release() {
    let host = Host::new();
    let old = old_repository(&host);
    let repo = import(&host, &old.path).unwrap();
    repo.compact_sync(true).unwrap();
    compactions::pack_like_an_old_release(&repo);
    drop(repo);

    let cold = host.start_on_new_disk().unwrap();
    assert_eq!(read(&cold, "main", "dir/note"), Ok(b"old\x00\xff".to_vec()));
    let git = cold.git_backend().unwrap();
    assert_eq!(local_git_object(git, Kind::Tree, &old.trees[0].0), None);
    // Nobody has the bytes of the old tree here. New work can still name it,
    // because the checkpoint gives back what jj reads in it.
    let saved = snapshot_on(&cold, "agent", Some("main"), "new", b"new").unwrap();
    drop(cold);
    let cold = host.start_on_new_disk().unwrap();
    assert_eq!(read(&cold, &saved, "new"), Ok(b"new".to_vec()));
    assert_eq!(read(&cold, &saved, "dir/note"), Ok(b"old\x00\xff".to_vec()));
    drop(cold);

    let repo = host.start();
    // The disk cannot be read at this moment, so the compaction has to wait.
    let file = gaps::local_file(&repo, &old.trees[0].0);
    gaps::set_mode(&file, 0o000);
    repo.compact_sync(true).unwrap_err();
    gaps::set_mode(&file, 0o444);
    assert!(repo.compact_sync(true).unwrap().packed_objects > 0);
    // Once is enough.
    assert_eq!(repo.compact_sync(true).unwrap().packed_objects, 0);
    drop(repo);
    let cold = host.start_on_new_disk().unwrap();
    assert_has_the_old_repository(&cold, &old);
}

/// No disk has the originals. The history stays readable, but such a tree has no
/// record.
#[test]
fn a_compaction_keeps_the_trees_that_nobody_can_correct() {
    let host = Host::new();
    let old = old_repository(&host);
    let repo = import(&host, &old.path).unwrap();
    repo.compact_sync(true).unwrap();
    compactions::pack_like_an_old_release(&repo);
    drop(repo);

    let cold = host.start_on_new_disk().unwrap();
    cold.compact_sync(true).unwrap();
    let cold = host.start_on_new_disk().unwrap();
    assert_eq!(read(&cold, "main", "dir/note"), Ok(b"old\x00\xff".to_vec()));
    let key = (RecordKind::Tree, old.trees[0].0.clone());
    let error = cold.read_record(&key).err().unwrap();
    assert!(error.is::<InvalidRequest>(), "{error:#}");
    let message = format!("{error:#}");
    assert!(message.contains(&to_hex(&key.1)), "{message}");
    assert!(!message.contains("delete that file"), "{message}");
}

/// Git reads these, and `git fsck` reports some of them.
#[test]
fn an_import_of_unusual_objects_survives_disk_loss() {
    let host = Host::new();
    let path = host.root.path().join("source");
    std::fs::create_dir(&path).unwrap();
    git(&path, &["init", "-q", "-b", "main"]);
    std::fs::write(path.join("note"), b"one\x00\xff").unwrap();
    let write = |kind: &str, raw: &[u8]| {
        std::fs::write(path.join("object"), raw).unwrap();
        let args = ["hash-object", "--literally", "-w", "-t", kind, "object"];
        git(&path, &args).trim().to_owned()
    };
    let note = from_hex(&write("blob", b"one\x00\xff")).unwrap();
    let trees = [
        tree_of(&[("100644", "note", &note), ("100644", "a", &note)]),
        tree_of(&[("0100644", "note", &note)]),
        tree_of(&[("100644", "a\nb", &note), ("100644", "note", &note)]),
    ];
    let who = "A U Thor <a@example.com> 1700000000";
    let mut parent = String::new();
    let mut commits = Vec::new();
    for (number, (zone, headers, message)) in [
        ("-0000", "", &b"zone\n"[..]),
        ("+0530", "encoding ISO-8859-1\n", b"caf\xe9\n"),
        ("+0000", "gpgsig -----BEGIN\n \n iQ\n -----END\n", b"signed\n"),
        (
            "+0000",
            "mergetag object 0707070707070707070707070707070707070707\n type commit\n \n parent 1\n",
            b"merge\n",
        ),
        ("+0000", "HG:extra branch:default\nHG:rename x\n", b""),
        ("+0000", "parent of nobody\n", b"late\n"),
        ("+0000", "parent 0707070707070707070707070707070707070707\n", b"late\n"),
        ("+1400", "", b"no newline"),
    ]
    .into_iter()
    .enumerate()
    {
        let tree = write("tree", &trees[number % trees.len()]);
        let head = format!(
            "tree {tree}\n{parent}author {who} {zone}\ncommitter {who} {zone}\n{headers}\n"
        );
        let raw = [head.as_bytes(), message].concat();
        let id = write("commit", &raw);
        parent = format!("parent {id}\n");
        commits.push((from_hex(&id).unwrap(), from_hex(&tree).unwrap(), raw));
    }
    let tip = to_hex(&commits.last().unwrap().0);
    git(&path, &["update-ref", "refs/heads/main", &tip]);

    let mut repo = import(&host, &path).unwrap();
    for _ in 0..3 {
        drop(repo);
        repo = host.start_on_new_disk().unwrap();
        for (number, (id, tree, raw)) in commits.iter().enumerate() {
            assert_eq!(
                read(&repo, &to_hex(id), "note"),
                Ok(b"one\x00\xff".to_vec())
            );
            assert_eq!(&raw_commit(&repo, id), raw);
            assert_has_tree(&repo, tree, &trees[number % trees.len()]);
        }
        repo.compact_sync(true).unwrap();
    }
}

/// A replay would store these bytes under another id.
#[test]
fn a_damaged_raw_tree_is_not_published() {
    let host = Host::new();
    let repo = host.start();
    let file = upload_file(&repo, b"bytes");
    let tree = import_tree(&repo, &tree_of(&[("100664", "note", &file)]));
    let commit = upload_commit_of(&repo, None, &[&tree]);
    let op = upload_operation(&repo, &initial_op(&repo), &commit);
    let other = import_tree(&repo, &tree_of(&[("100664", "other", &file)]));
    gaps::replace_object(&repo, &tree, &other);
    drop(repo);

    let repo = host.start();
    let before = index(&repo);
    let error = publish_at(&repo, &op, before.version).err().unwrap();
    assert!(error.is::<InvalidRequest>(), "{error:#}");
    assert_eq!(index(&repo), before);
}

/// Clients read trees in jj's form, which has no submodules.
#[test]
fn a_tree_with_a_submodule_is_refused() {
    let host = Host::new();
    let repo = host.start();
    let tree = import_tree(&repo, &tree_of(&[("160000", "module", &[7; 20])]));
    let commit = upload_commit_of(&repo, None, &[&tree]);
    let op = upload_operation(&repo, &initial_op(&repo), &commit);

    let before = index(&repo);
    let error = publish_at(&repo, &op, before.version).err().unwrap();
    assert!(error.is::<InvalidRequest>(), "{error:#}");
    assert_eq!(index(&repo), before);
}

#[test]
fn a_raw_tree_is_no_upload() {
    let host = Host::new();
    let repo = host.start();
    let data = git_object::raw_record(Kind::Tree, b"");
    let error = repo.put_object_sync("tree", &data).unwrap_err();
    assert!(error.is::<InvalidRequest>(), "{error:#}");
}

prop_compose! {
    fn signature()(
        name in "[^\\p{Cc}<>]{0,12}",
        email in "[^\\p{Cc}<> ]{0,12}",
        seconds in prop_oneof![0..10_i64, 0..5_000_000_000_i64],
        zone in "[+-](0[0-9]|1[0-4])[0-5][0-9]",
    ) -> Vec<u8> {
        format!("{} <{email}> {seconds} {zone}", name.trim()).into_bytes()
    }
}

/// Headers after the committer: known ones, repeated ones, unknown ones, and
/// values of more than one line.
fn headers() -> impl Strategy<Value = Vec<Vec<u8>>> {
    let line = "[ -~]{0,20}";
    let value = prop::collection::vec(line, 1..4).prop_map(|lines| lines.join("\n "));
    let header = prop_oneof![
        "[k-z]{32}".prop_map(|id| format!("change-id {id}")),
        "[a-z]{1,32}".prop_map(|id| format!("change-id {id}")),
        Just("encoding ISO-8859-1".to_string()),
        value.clone().prop_map(|value| format!("gpgsig {value}")),
        ("[a-zA-Z][a-zA-Z:-]{0,8}", value).prop_map(|(name, value)| format!("x-{name} {value}")),
    ];
    prop::collection::vec(header.prop_map(String::into_bytes), 0..4)
}

/// Entries that Git accepts, by name: a mode, and the number of a file or of an
/// earlier tree. jj reads all of these modes, and writes only some.
fn entries() -> impl Strategy<Value = Vec<(String, &'static str, usize)>> {
    let modes = [
        "100644", "100755", "120000", "40000", // as jj writes them
        "100664", "100775", "100600", "100700", "100777", "040000",
    ];
    let entry = (
        "[a-c.é-]{1,3}",
        prop::sample::select(modes.to_vec()),
        0..8_usize,
    );
    prop::collection::vec(entry, 0..6)
        .prop_map(|mut entries| {
            entries.retain(|(name, ..)| name != "." && name != "..");
            entries.sort();
            entries.dedup_by(|a, b| a.0 == b.0);
            entries
        })
        // Git reads any order. jj corrects it.
        .prop_shuffle()
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, failure_persistence: None, ..Default::default() })]

    /// Each valid Git commit comes back from the bucket with its exact bytes,
    /// from the WAL and from a checkpoint.
    #[test]
    fn any_git_commit_comes_back_with_its_bytes(
        commits in prop::collection::vec(
            (signature(), signature(), headers(), prop::collection::vec(any::<u8>(), 0..24)),
            1..4,
        ),
        compact in any::<bool>(),
    ) {
        let host = Host::new();
        let repo = host.start();
        let file = upload_file(&repo, b"promised");
        let template = upload_commit(&repo, 1, None, &[("note", &file)]);
        let tree = raw_commit(&repo, &template)[..45].to_vec();
        let mut op = initial_op(&repo);
        let mut written: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        for (author, committer, headers, message) in commits {
            let mut lines = vec![tree.clone()];
            lines.extend(written.last().map(|(id, _)| format!("parent {}", to_hex(id)).into_bytes()));
            lines.push([b"author ", author.as_slice()].concat());
            lines.push([b"committer ", committer.as_slice()].concat());
            lines.extend(headers);
            let raw = [lines.join(&b'\n'), message].join(b"\n\n".as_slice());
            let id = upload_raw(&repo, &raw);
            written.push((id, raw));
        }
        let tip = &written.last().unwrap().0;
        let next = upload_operation(&repo, &op, tip);
        publish(&repo, &next);
        op = next.id;
        if compact {
            repo.compact_sync(true).unwrap();
        }
        drop(repo);

        let cold = host.start_on_new_disk().unwrap();
        prop_assert_eq!(initial_op(&cold), op);
        for (id, raw) in written.iter().rev() {
            prop_assert_eq!(read(&cold, &to_hex(id), "note"), Ok(b"promised".to_vec()));
            // jj's own form is read from the checkpoint without a local copy.
            if !is_raw(&cold, id) {
                let data = cold.get_object_sync("commit", id).unwrap();
                prop_assert_eq!(&cold.put_object_sync("commit", &data).unwrap().0, id);
            }
            prop_assert_eq!(&raw_commit(&cold, id), raw);
        }
    }
    /// Each tree that jj can read from Git comes back with its exact bytes, from
    /// the WAL and from a checkpoint, and jj reads the same in it.
    #[test]
    fn any_git_tree_comes_back_with_its_bytes(
        trees in prop::collection::vec(entries(), 1..5),
        compactions in 0..3,
    ) {
        let host = Host::new();
        let repo = host.start();
        let files = [b"one", b"two"].map(|bytes| upload_file(&repo, bytes));
        let mut written: Vec<(Vec<u8>, Vec<u8>, Vec<u8>)> = Vec::new();
        let mut tip = None;
        for entries in trees {
            let mut parts = Vec::new();
            for (name, mode, number) in &entries {
                let is_tree = mode.ends_with("40000");
                let id = match written.len() {
                    0 if is_tree => continue,
                    count if is_tree => written[number % count].0.as_slice(),
                    _ => files[number % files.len()].as_slice(),
                };
                parts.push((*mode, name.as_str(), id));
            }
            let raw = tree_of(&parts);
            let id = import_tree(&repo, &raw);
            let as_read = repo.get_object_sync("tree", &id).unwrap();
            // Only a tree that jj cannot write again is kept in its raw form.
            let record = repo.read_record(&(RecordKind::Tree, id.clone())).unwrap().unwrap();
            let jj_writes = repo.put_object_sync("tree", &as_read).unwrap().0;
            let kept = git_object::raw_contents(Kind::Tree, &record.data);
            prop_assert_eq!(kept, (jj_writes != id).then_some(raw.as_slice()));
            // Each is the root of a commit. Some are also below another tree.
            tip = Some(upload_commit_of(&repo, tip.as_deref(), &[&id]));
            written.push((id, raw, as_read));
        }
        publish_commit(&repo, &tip.unwrap());
        let mut last = repo;
        for _ in 0..compactions {
            last.compact_sync(true).unwrap();
            drop(last);
            last = host.start_on_new_disk().unwrap();
        }
        drop(last);

        let cold = host.start_on_new_disk().unwrap();
        for (id, raw, as_read) in written.iter().rev() {
            prop_assert_eq!(&cold.get_object_sync("tree", id).unwrap(), as_read);
            assert_has_tree(&cold, id, raw);
        }
    }
}

/// Two commits with the same bytes and other predecessors, in two entries.
#[test]
fn the_same_commit_with_other_predecessors() {
    let host = Host::new();
    let repo = host.start();
    let file = upload_file(&repo, b"x");
    let old = upload_commit(&repo, 1, None, &[("note", &file)]);
    let made = |repo: &Repository, predecessors: Vec<Vec<u8>>| {
        let base = upload_commit(repo, 2, None, &[("note", &file)]);
        let data = repo.get_object_sync("commit", &base).unwrap();
        let mut data = protos::simple_store::Commit::decode(&data[..]).unwrap();
        data.predecessors = predecessors;
        data.description = "same".into();
        repo.put_object_sync("commit", &data.encode_to_vec())
            .unwrap()
            .0
    };
    let root = initial_op(&repo);
    let one = made(&repo, vec![old.clone()]);
    publish(&repo, &upload_operation(&repo, &root, &one));
    let two = made(&repo, vec![]);
    let three = made(&repo, vec![one.clone()]);
    assert!(one != two && two != three && one != three);
    publish(&repo, &upload_operation(&repo, &root, &two));
    repo.compact_sync(true).unwrap();
    drop(repo);
    let cold = host.start_on_new_disk().unwrap();
    let again = made(&cold, vec![one.clone()]);
    publish(&cold, &upload_operation(&cold, &root, &again));
    drop(cold);
    let cold = host.start_on_new_disk().unwrap();
    for (id, want) in [
        (&one, vec![old]),
        (&two, vec![]),
        (&again, vec![one.clone()]),
    ] {
        let commit = cold.store.get_commit(&CommitId::new(id.clone())).unwrap();
        let got: Vec<_> = commit
            .store_commit()
            .predecessors
            .iter()
            .map(|p| p.to_bytes())
            .collect();
        assert_eq!(got, want, "{}", to_hex(id));
    }
}
