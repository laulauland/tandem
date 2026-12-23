//! What an upload is worth before its publish: the server's disk keeps it, and
//! a publish without it is refused.

use super::*;
use crate::MissingObject;
use jj_lib::op_store::OperationId;

/// What a client uploads for one new file.
struct Upload {
    file: (Vec<u8>, Vec<u8>),
    tree: (Vec<u8>, Vec<u8>),
    commit: (Vec<u8>, Vec<u8>),
    view: (Vec<u8>, Vec<u8>),
    operation: (Vec<u8>, Vec<u8>),
}

impl Upload {
    /// Build the objects on a repository of their own, as a client does.
    fn new(parent: &[u8], bytes: &[u8]) -> Self {
        let client = Host::new();
        let repo = client.start();
        let object = |kind: &str, id: Vec<u8>| {
            let data = repo.get_object_sync(kind, &id).unwrap();
            (id, data)
        };
        let file = object("file", upload_file(&repo, bytes));
        let commit = upload_commit(&repo, 9, None, &[("note", &file.0)]);
        let node = repo.commit_by_hex(&to_hex(&commit)).unwrap();
        let tree = node.tree_ids().first().to_bytes();
        let view = protos::simple_op_store::View {
            head_ids: vec![commit.clone()],
            ..Default::default()
        }
        .encode_to_vec();
        let view_id = repo.put_view_sync(&view).unwrap();
        let operation = protos::simple_op_store::Operation {
            view_id: view_id.clone(),
            parents: vec![parent.to_vec()],
            ..Default::default()
        }
        .encode_to_vec();
        let operation_id = repo.put_operation_sync(&operation).unwrap();
        Self {
            tree: object("tree", tree),
            commit: object("commit", commit),
            file,
            view: (view_id, view),
            operation: (operation_id, operation),
        }
    }

    fn parts(&self) -> [(&'static str, &(Vec<u8>, Vec<u8>)); 5] {
        [
            ("file", &self.file),
            ("tree", &self.tree),
            ("commit", &self.commit),
            ("view", &self.view),
            ("operation", &self.operation),
        ]
    }

    fn send(&self, repo: &Repository, wanted: impl Fn(&str) -> bool) {
        for (kind, (id, data)) in self.parts() {
            if !wanted(kind) {
                continue;
            }
            let stored = match kind {
                "view" => repo.put_view_sync(data).unwrap(),
                "operation" => repo.put_operation_sync(data).unwrap(),
                _ => repo.put_object_sync(kind, data).unwrap().0,
            };
            assert_eq!(&stored, id);
        }
    }

    fn operation(&self) -> Operation {
        Operation {
            id: self.operation.0.clone(),
        }
    }
}

/// A client uploads to one host, and another host with an empty disk takes over
/// before the publish. Some of the objects can have arrived there.
#[test]
fn a_publish_names_the_object_that_was_lost_and_can_be_repeated() {
    for lost in ["file", "tree", "commit", "view", "operation"] {
        let host = Host::new();
        let first = host.start();
        let old_file = upload_file(&first, b"old");
        let (base, old) = save_note(&first, &initial_op(&first), 1, &old_file);
        let bytes = b"new\x00\xff";
        let upload = Upload::new(&base.id, bytes);
        upload.send(&first, |_| true);
        drop(first);

        let second = host.start_on_new_disk().unwrap();
        upload.send(&second, |kind| kind != lost);
        let before = (index(&second), second.get_heads_sync().unwrap().heads);
        let version = before.0.version;
        let op = upload.operation();

        let error = publish_at(&second, &op, version).err().unwrap();

        let missing = error.downcast_ref::<MissingObject>();
        let (_, (id, _)) = upload
            .parts()
            .into_iter()
            .find(|part| part.0 == lost)
            .unwrap();
        assert_eq!(
            missing,
            Some(&MissingObject {
                kind: lost,
                id: to_hex(id)
            }),
            "{lost}: {error:#}"
        );
        let text = format!("{error:#}");
        assert!(text.contains(lost) && text.contains(&to_hex(id)), "{text}");
        assert!(text.contains("nothing was published"), "{text}");
        let after = (index(&second), second.get_heads_sync().unwrap().heads);
        assert_eq!(after, before, "{lost}: a refused publish changed the heads");

        // The client runs its command again.
        upload.send(&second, |_| true);
        publish(&second, &op);
        drop(second);
        let commit = to_hex(&upload.commit.0);
        assert_eq!(
            host.read_after_disk_loss(&commit, "note"),
            Ok(bytes.to_vec())
        );
        assert_eq!(host.read_after_disk_loss(&old, "note"), Ok(b"old".to_vec()));
    }
}

/// The NVMe cache is bounded and holds nothing here. An upload has to be
/// readable without it, also in a repository that came from a checkpoint.
#[test]
fn an_upload_does_not_depend_on_the_bounded_cache() {
    for from_checkpoint in [false, true] {
        let host = Host::new();
        let repo = host.start();
        let old_file = upload_file(&repo, b"old");
        let (base, _) = save_note(&repo, &initial_op(&repo), 1, &old_file);
        if from_checkpoint {
            repo.compact_sync(true).unwrap();
        }
        drop(repo);
        let disk = host.root.path().join("small-cache");
        let start = || {
            Repository::new_with_cache_limit(&settings(), disk.clone(), Some(&host.bucket), 0)
                .unwrap()
        };

        let repo = start();
        let bytes = b"new\x00\xff";
        let upload = Upload::new(&base.id, bytes);
        upload.send(&repo, |_| true);
        assert_eq!(repo.nvme.stats().used_bytes, 0);
        drop(repo);

        let repo = start();
        for (kind, (id, data)) in &upload.parts()[..3] {
            assert_eq!(&repo.get_object_sync(kind, id).unwrap(), data, "{kind}");
        }
        publish(&repo, &upload.operation());
        drop(repo);
        let commit = to_hex(&upload.commit.0);
        assert_eq!(
            host.read_after_disk_loss(&commit, "note"),
            Ok(bytes.to_vec())
        );
    }
}

/// The client gets a head back that is not its own operation. It accepts that
/// if the head descends from its operation, as after a server merge.
#[test]
fn a_client_publish_larger_than_an_entry_returns_a_child_of_its_operation() {
    let host = Host::new();
    let repo = host.start();
    let contents = [b'a', b'b', b'c'].map(|byte| vec![byte; 3000]);
    let files = contents.each_ref().map(|bytes| upload_file(&repo, bytes));
    let names = ["0", "1", "2"];
    let entries: Vec<(&str, &[u8])> = names
        .iter()
        .copied()
        .zip(files.iter().map(|id| &id[..]))
        .collect();
    let commit = upload_commit(&repo, 1, None, &entries);
    let op = upload_operation(&repo, &initial_op(&repo), &commit);
    let limit = 4000;
    repo.entry_limit
        .store(limit, std::sync::atomic::Ordering::Relaxed);

    let version = repo.get_heads_sync().unwrap().version;
    let response = publish_at(&repo, &op, version).unwrap();

    assert!(response.ok);
    assert_eq!(
        response.version,
        version + 1,
        "all entries are in one index write"
    );
    let [head] = &response.heads[..] else {
        panic!("one head expected");
    };
    let mut ancestor = head.clone();
    let mut continuations = 0;
    while ancestor != op.id {
        let id = OperationId::new(ancestor);
        let read = repo.repo_loader.op_store().read_operation(&id);
        let operation = pollster::block_on(read).unwrap();
        ancestor = operation.parents[0].to_bytes();
        continuations += 1;
    }
    assert_eq!(continuations, 2);
    assert_eq!(index(&repo).op_heads, [to_hex(head)]);

    // The next publish of the same client builds on the head it got.
    let next_file = upload_file(&repo, b"next");
    let (_, next) = save_note(&repo, head, 2, &next_file);
    drop(repo);
    let commit = to_hex(&commit);
    for (name, bytes) in names.iter().zip(&contents) {
        assert_eq!(host.read_after_disk_loss(&commit, name).as_ref(), Ok(bytes));
    }
    assert_eq!(
        host.read_after_disk_loss(&next, "note"),
        Ok(b"next".to_vec())
    );
}

#[test]
fn an_import_into_a_bucket_with_a_repository_is_refused() {
    let host = Host::new();
    let repo = host.start();
    let file = upload_file(&repo, b"kept");
    let (_, commit) = save_note(&repo, &initial_op(&repo), 1, &file);
    let before = index(&repo);
    drop(repo);
    let source = host.root.path().join("source");
    std::fs::create_dir(&source).unwrap();
    git(&source, &["init", "-q", "-b", "main"]);
    std::fs::write(source.join("other"), "other").unwrap();
    git(&source, &["add", "--all"]);
    git(&source, &["commit", "-q", "-m", "other"]);

    let import = Repository::import_local_git(
        &settings(),
        host.root.path().join("import"),
        Some(&host.bucket),
        &source,
        None,
    );

    let error = import
        .err()
        .expect("the import must be refused")
        .to_string();
    assert!(error.contains("already holds a repository"), "{error}");
    assert_eq!(index(&host.start()), before);
    assert_eq!(
        host.read_after_disk_loss(&commit, "note"),
        Ok(b"kept".to_vec())
    );
}

/// The disk of the first host has the operation, but not what it names.
#[test]
fn an_upload_on_the_local_disk_does_not_end_the_replay() {
    let host = Host::new();
    let repo = host.start();
    let parent = initial_op(&repo);
    let upload = Upload::new(&parent, b"promised");
    upload.send(&repo, |kind| matches!(kind, "view" | "operation"));
    drop(repo);

    let other = host.start_on_new_disk().unwrap();
    upload.send(&other, |_| true);
    publish(&other, &upload.operation());
    let f = upload_file(&other, b"second");
    save_note(&other, &upload.operation.0, 2, &f);
    drop(other);

    let rev = to_hex(&upload.commit.0);
    assert_eq!(
        host.read_after_disk_loss(&rev, "note"),
        Ok(b"promised".to_vec())
    );
    let warm = host.start();
    assert!(warm.lag().is_none());
    assert_eq!(read(&warm, &rev, "note"), Ok(b"promised".to_vec()));
}

/// A second set of continuations would make a second set of heads and entries.
#[test]
fn a_retry_of_a_divided_publish_finds_its_own_entries() {
    let host = Host::new();
    let repo = host.start();
    let commits = (1..=8)
        .map(|i| {
            let file = upload_file(&repo, &vec![i; 3000]);
            upload_commit(&repo, i, None, &[("note", &file)])
        })
        .collect();
    let view = protos::simple_op_store::View {
        head_ids: commits,
        ..Default::default()
    };
    let operation = protos::simple_op_store::Operation {
        view_id: repo.put_view_sync(&view.encode_to_vec()).unwrap(),
        parents: vec![initial_op(&repo)],
        ..Default::default()
    };
    let id = repo.put_operation_sync(&operation.encode_to_vec()).unwrap();
    repo.entry_limit
        .store(4000, std::sync::atomic::Ordering::Relaxed);
    let attempt = || {
        let result = repo.make_restorable(&[to_hex(&id)]).unwrap();
        (
            result.heads().to_vec(),
            repo.bucket.list_prefix("wal/").unwrap().len(),
        )
    };
    let first = attempt();
    for _ in 0..8 {
        assert_eq!(attempt(), first);
    }
}
