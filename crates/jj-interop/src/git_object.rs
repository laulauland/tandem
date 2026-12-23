//! Git objects with their exact bytes.
//!
//! The id of a commit or a tree is the hash of its Git bytes. jj reads what Git
//! accepts, but it writes back only what its own data model holds: another
//! header, a signature, an unusual time zone or an old file mode is lost, and
//! the object then has another id. Such an object is kept in the raw form here.

use anyhow::{anyhow, ensure, Result};
use gix_hash::ObjectId;
pub use gix_object::Kind;
use gix_object::{CommitRef, TreeRefIter};
use jj_lib::backend::CommitId;
use jj_lib::repo_path::RepoPathComponent;
use std::collections::HashSet;

const HASH: gix_hash::Kind = gix_hash::Kind::Sha1;

/// Marks a record whose remaining bytes are a Git object as it is. The kind of
/// the object and a zero byte come next. A leading zero byte cannot start a
/// valid protobuf record, which is the other form.
const RAW_PREFIX: &[u8] = b"\0tandem-raw-git-";

/// The record that keeps a Git object with its exact bytes.
pub fn raw_record(kind: Kind, contents: &[u8]) -> Vec<u8> {
    [RAW_PREFIX, kind.as_bytes(), b"\0", contents].concat()
}

/// The Git object in `record`, if that is a raw one of this kind.
pub fn raw_contents(kind: Kind, record: &[u8]) -> Option<&[u8]> {
    record
        .strip_prefix(RAW_PREFIX)?
        .strip_prefix(kind.as_bytes())?
        .strip_prefix(b"\0")
}

/// The id of a Git object with these contents.
pub fn id(kind: Kind, contents: &[u8]) -> Result<ObjectId> {
    gix_object::compute_hash(HASH, kind, contents).map_err(|e| anyhow!("hash an object: {e}"))
}

/// Store an object as it is.
pub fn write_raw(store: &impl gix_object::Write, kind: Kind, contents: &[u8]) -> Result<ObjectId> {
    store
        .write_buf(kind, contents)
        .map_err(|e| anyhow!("write a raw Git {kind}: {e}"))
}

fn parse_commit(raw: &[u8]) -> Result<CommitRef<'_>> {
    CommitRef::from_bytes(raw, HASH).map_err(|e| anyhow!("parse a Git commit: {e}"))
}

/// Refuse bytes that Git cannot read as a commit.
pub fn check_raw_commit(raw: &[u8]) -> Result<()> {
    let commit = parse_commit(raw)?;
    commit
        .author()
        .and_then(|_| commit.committer())
        .map_err(|e| anyhow!("parse the signatures of a Git commit: {e}"))?;
    Ok(())
}

/// The parents that the header of a raw commit names.
pub fn raw_commit_parents(raw: &[u8]) -> Result<Vec<CommitId>> {
    let commit = parse_commit(raw)?;
    // Another header with the name `parent` can come after these. To Git, and
    // to jj, that is no parent.
    let parents = commit.parents();
    Ok(parents
        .map(|id| CommitId::from_bytes(id.as_bytes()))
        .collect())
}

/// Refuse a tree that Git stores and that jj cannot use: with a name that jj
/// does not allow, with the same name twice, or with a submodule.
pub fn check_raw_tree(raw: &[u8]) -> Result<()> {
    let mut names = HashSet::new();
    for entry in TreeRefIter::from_bytes(raw, HASH) {
        let entry = entry.map_err(|e| anyhow!("parse a Git tree: {e}"))?;
        let name = std::str::from_utf8(entry.filename)
            .map_err(|_| anyhow!("the name {:?} is not UTF-8", entry.filename))?;
        RepoPathComponent::new(name)?;
        ensure!(!entry.mode.is_commit(), "{name:?} is a Git submodule");
        ensure!(names.insert(name), "the name {name:?} is there twice");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_raw_record_says_what_it_holds() {
        // Do not change this: buckets have commits in this form.
        let commit = raw_record(Kind::Commit, b"tree");
        assert_eq!(commit, b"\0tandem-raw-git-commit\0tree");
        assert_eq!(raw_contents(Kind::Commit, &commit), Some(&b"tree"[..]));
        assert_eq!(raw_contents(Kind::Tree, &commit), None);

        let tree = raw_record(Kind::Tree, b"");
        assert_eq!(raw_contents(Kind::Tree, &tree), Some(&b""[..]));
        for other in [&b""[..], b"tree", &tree[1..], &tree[..tree.len() - 1]] {
            assert_eq!(raw_contents(Kind::Tree, other), None);
        }
    }

    #[test]
    fn a_header_after_the_committer_is_no_parent() {
        let parent = "0707070707070707070707070707070707070707";
        let commit = |late: &str| {
            format!(
                "tree {parent}\nparent {parent}\nauthor a <a> 1 +0000\n\
                 committer a <a> 1 +0000\n{late}\nparent {parent}\n"
            )
        };
        for late in ["", "parent of nobody\n", &format!("parent {parent}\n")] {
            let parents = raw_commit_parents(commit(late).as_bytes()).unwrap();
            assert_eq!(parents, [CommitId::from_bytes(&[7; 20])], "{late}");
        }
    }

    #[test]
    fn a_commit_without_a_valid_signature_is_refused() {
        let author = "author a <a> 1 +0000\n";
        let check = |committer: &str| {
            let tree = "07".repeat(20);
            check_raw_commit(format!("tree {tree}\n{author}{committer}\n").as_bytes())
        };
        check("committer a <a> 1 +0000\n").unwrap();
        check("").unwrap_err();
        check("committer nobody\n").unwrap_err();
    }

    #[test]
    fn a_tree_that_jj_cannot_use_is_refused() {
        let check = |entries: &[(&str, &[u8])]| {
            let entry = |(mode, name): &(&str, &[u8])| {
                [mode.as_bytes(), b" ", name, b"\0", &[7; 20]].concat()
            };
            let raw: Vec<u8> = entries.iter().flat_map(entry).collect();
            check_raw_tree(&raw).map_err(|error| error.to_string())
        };
        // Old modes and an order that jj corrects are no loss.
        check(&[]).unwrap();
        check(&[("100664", b"b"), ("40000", b"a"), ("120000", b"c")]).unwrap();
        for (entries, reason) in [
            (&[("100644", &b"a"[..]), ("100755", b"a")][..], "twice"),
            (&[("160000", b"a")], "submodule"),
            (&[("100644", b"\xff")], "UTF-8"),
            (&[("100644", b"a/b")], "a/b"),
        ] {
            let error = check(entries).unwrap_err();
            assert!(error.contains(reason), "{error}");
        }
        assert!(check_raw_tree(b"junk").is_err());
    }
}
