//! Whether bytes from the server are the object that was asked for.

use anyhow::{ensure, Context as _, Result};
use jj_lib::object_id::ObjectId as _;
use jj_tandem_jj::protos::simple_store;
use jj_tandem_jj::{ids, proto_convert};
use jj_tandem_protocol::hex::to_hex;
use jj_tandem_protocol::object_stream::{ObjectKey, ObjectKind};
use prost::Message as _;

/// How a tree is known to be the one its id names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TreeId {
    /// The bytes hash back to the id.
    Exact,
    /// The Git tree has file modes that jj does not keep, so what jj reads
    /// cannot hash back to the id. The server says that it checked the Git
    /// tree itself.
    Normalized,
}

/// The decoded tree for a tree, and `None` for a file or symlink.
pub(crate) fn object(
    key: &ObjectKey,
    data: &[u8],
    tree_id: TreeId,
) -> Result<Option<simple_store::Tree>> {
    if key.kind != ObjectKind::Tree {
        let actual = ids::git_file(data)?;
        same_id(key.kind.name(), &key.id, actual.as_bytes())?;
        return Ok(None);
    }
    let tree = simple_store::Tree::decode(data).context("decode tree")?;
    let actual = ids::git_tree(&tree)?;
    if tree_id == TreeId::Exact {
        same_id("tree", &key.id, actual.as_bytes())?;
    }
    Ok(Some(tree))
}

/// Whether jj can use the bytes as a commit. They do not hash to its id, so the
/// server is trusted to have given the right one.
pub(crate) fn commit(id: &[u8], data: &[u8]) -> Result<()> {
    simple_store::Commit::decode(data)
        .context("decode commit")
        .and_then(|commit| proto_convert::validate_commit(&commit))
        .with_context(|| format!("commit {} is malformed", to_hex(id)))
}

pub(crate) fn same_id(kind: &str, id: &[u8], actual: &[u8]) -> Result<()> {
    ensure!(
        id == actual,
        "content of {kind} {} hashes to {}",
        to_hex(id),
        to_hex(actual)
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(kind: ObjectKind, id: &[u8]) -> ObjectKey {
        ObjectKey {
            kind,
            id: id.try_into().unwrap(),
        }
    }

    #[test]
    fn files_and_symlinks_must_hash_to_their_id() {
        let id = ids::git_file(b"hello\n").unwrap();
        for kind in [ObjectKind::File, ObjectKind::Symlink] {
            let key = key(kind, id.as_bytes());
            assert!(object(&key, b"hello\n", TreeId::Exact).unwrap().is_none());
            for tree_id in [TreeId::Exact, TreeId::Normalized] {
                assert!(object(&key, b"hello", tree_id).is_err());
            }
        }
    }

    #[test]
    fn a_commit_must_be_one_that_jj_can_use() {
        let mut proto = simple_store::Commit {
            root_tree: vec![vec![4; 20]],
            change_id: vec![5; 16],
            ..Default::default()
        };
        commit(&[1; 20], &proto.encode_to_vec()).unwrap();
        proto.root_tree.clear();
        for data in [proto.encode_to_vec(), b"\xff".to_vec()] {
            let error = commit(&[1; 20], &data).unwrap_err();
            assert!(error.to_string().contains(&"01".repeat(20)), "{error:#}");
        }
    }

    #[test]
    fn a_tree_must_hash_to_its_id_unless_it_is_marked() {
        let tree = simple_store::Tree {
            entries: vec![simple_store::tree::Entry {
                name: "a".into(),
                value: Some(simple_store::TreeValue {
                    value: Some(simple_store::tree_value::Value::SymlinkId(vec![1; 20])),
                }),
            }],
        };
        let data = tree.encode_to_vec();
        let right = key(ObjectKind::Tree, ids::git_tree(&tree).unwrap().as_bytes());
        let wrong = key(ObjectKind::Tree, &[9; 20]);
        assert_eq!(
            object(&right, &data, TreeId::Exact).unwrap(),
            Some(tree.clone())
        );
        assert!(object(&wrong, &data, TreeId::Exact).is_err());
        assert_eq!(
            object(&wrong, &data, TreeId::Normalized).unwrap(),
            Some(tree)
        );
        assert!(object(&wrong, b"\xff", TreeId::Normalized).is_err());
    }
}
