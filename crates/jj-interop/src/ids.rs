//! Construction and recognition of jj identifiers at Tandem boundaries.

use anyhow::Context as _;
use gix_object::tree::{Entry, EntryKind};
use jj_lib::backend::{ChangeId, CommitId, FileId, TreeId};
use jj_lib::content_hash::blake2b_hash;
use jj_lib::op_store::{Operation, OperationId, View, ViewId};
use prost::Message as _;

use crate::proto_convert;
use crate::protos::simple_op_store;

/// GitBackend writes files as unmodified Git blobs. Use the same upstream
/// object framing and collision-detecting hash implementation before upload.
pub fn git_file(data: &[u8]) -> anyhow::Result<FileId> {
    let id = gix_object::compute_hash(gix_hash::Kind::Sha1, gix_object::Kind::Blob, data)?;
    Ok(FileId::from_bytes(id.as_bytes()))
}

/// The Git id of a tree in jj's encoding, as `GitBackend::write_tree` stores it.
///
/// Git sorts a directory as if its name ended in a slash, so the entry order
/// here is not jj's. jj keeps only one bit of a file's mode; a tree that Git
/// wrote with an older mode, such as 100664, therefore has a different id than
/// the one this returns.
pub fn git_tree(tree: &crate::protos::simple_store::Tree) -> anyhow::Result<TreeId> {
    use crate::protos::simple_store::tree_value::Value;

    proto_convert::validate_git_tree(tree)?;
    let mut entries = Vec::with_capacity(tree.entries.len());
    for entry in &tree.entries {
        let (kind, id) = match entry.value.as_ref().and_then(|value| value.value.as_ref()) {
            Some(Value::TreeId(id)) => (EntryKind::Tree, id),
            Some(Value::SymlinkId(id)) => (EntryKind::Link, id),
            Some(Value::File(file)) if file.executable => (EntryKind::BlobExecutable, &file.id),
            Some(Value::File(file)) => (EntryKind::Blob, &file.id),
            None => anyhow::bail!("tree entry has no value"),
        };
        entries.push(Entry {
            mode: kind.into(),
            filename: entry.name.as_str().into(),
            oid: gix_hash::ObjectId::try_from(id.as_slice())?,
        });
    }
    hash_entries(entries)
}

/// The id that `git_tree` gives for jj's form of the raw Git tree `raw`, once
/// `raw` is proved to be the tree `id`.
///
/// jj reads a tree that has an old file mode without any loss that matters to
/// it, but cannot write the same bytes again. This connects the two ids.
pub fn normalized_git_tree(id: &[u8], raw: &[u8]) -> anyhow::Result<TreeId> {
    let actual = gix_object::compute_hash(gix_hash::Kind::Sha1, gix_object::Kind::Tree, raw)?;
    anyhow::ensure!(actual.as_bytes() == id, "raw Git tree hashes to {actual}");
    let entries = gix_object::TreeRefIter::from_bytes(raw, gix_hash::Kind::Sha1)
        .map(|entry| {
            let entry = entry?;
            Ok(Entry {
                mode: entry.mode.kind().into(),
                filename: entry.filename.into(),
                oid: entry.oid.into(),
            })
        })
        .collect::<anyhow::Result<_>>()?;
    hash_entries(entries)
}

fn hash_entries(mut entries: Vec<Entry>) -> anyhow::Result<TreeId> {
    use gix_object::WriteTo as _;

    entries.sort_unstable();
    let mut bytes = Vec::new();
    gix_object::Tree { entries }.write_to(&mut bytes)?;
    let id = gix_object::compute_hash(gix_hash::Kind::Sha1, gix_object::Kind::Tree, &bytes)?;
    Ok(TreeId::from_bytes(id.as_bytes()))
}

// jj hashes the meaning of an operation or a view, not its protobuf bytes.
// Whoever checks such an id, on any side of the wire, must use the same
// decoding and hashing, also when two protobuf encodings differ.

pub fn operation_with_id(data: &[u8]) -> anyhow::Result<(Vec<u8>, Operation)> {
    let proto = simple_op_store::Operation::decode(data).context("decode operation proto")?;
    let operation =
        proto_convert::operation_from_proto(proto).context("convert operation from proto")?;
    Ok((blake2b_hash(&operation).to_vec(), operation))
}

pub fn view_with_id(data: &[u8]) -> anyhow::Result<(Vec<u8>, View)> {
    let proto = simple_op_store::View::decode(data).context("decode view proto")?;
    let view = proto_convert::view_from_proto(proto).context("convert view from proto")?;
    Ok((blake2b_hash(&view).to_vec(), view))
}

pub fn commit(bytes: Vec<u8>) -> CommitId {
    CommitId::new(bytes)
}

pub fn change(bytes: Vec<u8>) -> ChangeId {
    ChangeId::new(bytes)
}

pub fn tree(bytes: Vec<u8>) -> TreeId {
    TreeId::new(bytes)
}

pub fn operation(bytes: Vec<u8>) -> OperationId {
    OperationId::new(bytes)
}

pub fn root_view(length: usize) -> ViewId {
    ViewId::from_bytes(&vec![0; length])
}

/// jj's synthetic root operation is represented by an all-zero identifier.
pub fn is_root_operation_hex(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte == b'0')
}

#[cfg(test)]
mod tests {
    use super::*;
    use jj_lib::object_id::ObjectId as _;

    use jj_lib::backend::{Backend as _, CopyId, SymlinkId, Tree, TreeValue};
    use jj_lib::git_backend::GitBackend;
    use jj_lib::repo_path::{RepoPath, RepoPathComponentBuf};

    fn git_backend(dir: &std::path::Path) -> GitBackend {
        use jj_lib::config::StackedConfig;
        use jj_lib::settings::UserSettings;

        let settings =
            UserSettings::from_config_and_home_dir(StackedConfig::with_defaults(), None).unwrap();
        let git_settings =
            jj_lib::default_backend_factories::git_backend_settings(&settings).unwrap();
        GitBackend::init_internal(&git_settings, dir, gix_hash::Kind::Sha1).unwrap()
    }

    #[test]
    fn predicted_tree_ids_match_jjs_git_backend() {
        let dir = tempfile::tempdir().unwrap();
        let backend = git_backend(dir.path());
        let file = |byte: u8, executable| TreeValue::File {
            id: FileId::new(vec![byte; 20]),
            executable,
            copy_id: CopyId::placeholder(),
        };
        // `foo.txt` and `foo-bar` sort differently against a directory `foo`
        // than against a file `foo`.
        let all = vec![
            ("foo", TreeValue::Tree(TreeId::new(vec![1; 20]))),
            ("foo-bar", file(2, true)),
            ("foo.txt", file(3, false)),
            ("foo0", TreeValue::Symlink(SymlinkId::new(vec![4; 20]))),
            ("žalias", file(5, false)),
        ];
        for count in 0..=all.len() {
            let tree = Tree::from_sorted_entries(
                all[..count]
                    .iter()
                    .map(|(name, value)| (RepoPathComponentBuf::new(*name).unwrap(), value.clone()))
                    .collect(),
            );
            let expected = pollster::block_on(backend.write_tree(RepoPath::root(), &tree)).unwrap();
            let proto = crate::proto_convert::tree_to_proto(&tree);
            assert_eq!(git_tree(&proto).unwrap(), expected, "{count} entries");
        }
    }

    #[test]
    fn a_raw_tree_is_normalized_only_if_it_has_the_id() {
        let raw = |mode: &str| [mode.as_bytes(), b" a\0", &[7; 20][..]].concat();
        let id = |raw: &[u8]| {
            gix_object::compute_hash(gix_hash::Kind::Sha1, gix_object::Kind::Tree, raw).unwrap()
        };
        let (modern, old) = (raw("100644"), raw("100664"));
        assert_ne!(id(&modern), id(&old));
        for raw in [&modern, &old] {
            let normalized = normalized_git_tree(id(raw).as_bytes(), raw).unwrap();
            assert_eq!(normalized.as_bytes(), id(&modern).as_bytes());
        }
        assert!(normalized_git_tree(id(&modern).as_bytes(), &old).is_err());
        assert!(normalized_git_tree(id(b"junk").as_bytes(), b"junk").is_err());
        // The executable bit is kept.
        let script = raw("100775");
        let normalized = normalized_git_tree(id(&script).as_bytes(), &script).unwrap();
        assert_eq!(normalized.as_bytes(), id(&raw("100755")).as_bytes());
    }

    #[test]
    fn a_malformed_tree_has_no_id() {
        use crate::protos::simple_store::{tree, Tree};
        let entry = |name: &str| tree::Entry {
            name: name.into(),
            value: None,
        };
        assert!(git_tree(&Tree {
            entries: vec![entry("a")]
        })
        .is_err());
    }

    #[test]
    fn predicted_file_ids_match_jjs_git_backend() {
        let dir = tempfile::tempdir().unwrap();
        let backend = git_backend(dir.path());
        let payloads = [
            Vec::new(),
            b"hello\n".to_vec(),
            (0..=255).collect(),
            vec![42; 65537],
        ];
        for bytes in payloads {
            let mut input = bytes.as_slice();
            let actual =
                pollster::block_on(backend.write_file(RepoPath::root(), &mut input)).unwrap();
            assert_eq!(git_file(&bytes).unwrap(), actual);
        }
    }

    #[test]
    fn root_ids_keep_their_exact_bytes() {
        assert_eq!(commit(vec![1, 2]).as_bytes(), &[1, 2]);
        assert_eq!(change(vec![3, 4]).as_bytes(), &[3, 4]);
        assert_eq!(tree(vec![5, 6]).as_bytes(), &[5, 6]);
        assert_eq!(operation(vec![7, 8]).as_bytes(), &[7, 8]);
        assert_eq!(root_view(4).as_bytes(), &[0; 4]);
    }

    #[test]
    fn only_nonempty_all_zero_hex_is_the_root_operation() {
        assert!(is_root_operation_hex("0000"));
        assert!(!is_root_operation_hex(""));
        assert!(!is_root_operation_hex("0001"));
    }
}
