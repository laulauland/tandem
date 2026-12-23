//! Requests that cannot be restored are refused before any write.

use super::*;
use crate::InvalidRequest;

/// `publish` is refused as a bad request, and the bucket stays as it is.
#[track_caller]
fn assert_refused<T>(repo: &Repository, publish: impl FnOnce() -> anyhow::Result<T>) {
    let state = || (index(repo), repo.bucket.list_prefix("wal/").unwrap());
    let before = state();
    let error = publish().err().expect("the request must be refused");
    assert!(error.is::<InvalidRequest>(), "{error:#}");
    assert_eq!(state(), before);
}

#[test]
fn ids_of_another_length_are_refused() {
    let host = Host::new();
    let repo = host.start();
    let file = upload_file(&repo, b"bytes");
    let commit = upload_commit(&repo, 1, None, &[("note", &file)]);
    let parent = initial_op(&repo);
    for id in [&[][..], &[0], &[0; 63], &[0; 65]] {
        assert_refused(&repo, || {
            repo.update_op_heads_sync(id.to_vec(), 0, None, &ADMIN)
        });
        let view = |head: &[u8]| {
            protos::simple_op_store::View {
                head_ids: vec![head.to_vec()],
                ..Default::default()
            }
            .encode_to_vec()
        };
        assert_refused(&repo, || repo.put_view_sync(&view(id)));
        let operation = protos::simple_op_store::Operation {
            view_id: repo.put_view_sync(&view(&commit)).unwrap(),
            parents: vec![parent.clone(), id.to_vec()],
            ..Default::default()
        };
        repo.put_operation_sync(&operation.encode_to_vec())
            .unwrap_err();
    }
}

/// The bytes would be hashed and stored, but no host could read them again.
#[test]
fn bytes_that_are_not_a_git_commit_are_refused() {
    let host = Host::new();
    let repo = host.start();
    let tree = format!("tree {}\n", "00".repeat(20));
    let bad_signature = format!("{tree}author nobody\ncommitter nobody\n\n");
    for raw in ["", &tree, &bad_signature] {
        let data = git_object::raw_record(Kind::Commit, raw.as_bytes());
        repo.put_object_sync("commit", &data).unwrap_err();
    }
}

/// Only the root operation has no parent, and the server makes that one.
#[test]
fn an_operation_without_a_parent_is_refused() {
    let host = Host::new();
    let repo = host.start();
    let file = upload_file(&repo, b"bytes");
    let commit = upload_commit(&repo, 1, None, &[("note", &file)]);
    let view = protos::simple_op_store::View {
        head_ids: vec![commit],
        ..Default::default()
    };
    let operation = protos::simple_op_store::Operation {
        view_id: repo.put_view_sync(&view.encode_to_vec()).unwrap(),
        parents: vec![],
        ..Default::default()
    };
    assert_refused(&repo, || {
        repo.put_operation_sync(&operation.encode_to_vec())
    });
}

/// A head goes away only in favour of a descendant. The root is an ancestor of
/// all heads, so a request to go back to it changes nothing.
#[test]
fn a_publish_of_the_root_operation_changes_nothing() {
    let host = Host::new();
    let repo = host.start();
    let file = upload_file(&repo, b"promised");
    let (a, first) = save_note(&repo, &initial_op(&repo), 1, &file);
    let before = index(&repo);
    let root = repo.repo_loader.op_store().root_operation_id().to_bytes();

    let answer = repo
        .update_op_heads_sync(root.clone(), before.version, None, &ADMIN)
        .unwrap();

    assert!(answer.ok);
    assert_eq!(answer.heads, [a.id]);
    assert_eq!(index(&repo), before);
    let (_, second) = save_note(&repo, &root, 2, &file);
    for rev in [first, second] {
        assert_eq!(
            host.read_after_disk_loss(&rev, "note"),
            Ok(b"promised".to_vec())
        );
    }
}
