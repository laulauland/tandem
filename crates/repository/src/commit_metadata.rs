//! What jj keeps about a commit beside its Git object: the change id and the
//! predecessors.
//!
//! jj has these in a table that it reads and writes as a stack of files, and
//! it syncs a file for each commit. The bucket has the same data, so the
//! server adds its commits to the table here without a sync. The files are the
//! same as those of jj, which is still the one that reads them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context as _, Result};
use jj_lib::backend::{Commit, CommitId};
use jj_lib::content_hash::blake2b_hash;
use jj_lib::object_id::ObjectId as _;
use jj_lib::stacked_table::{TableSegment as _, TableStore};
use jj_tandem_protocol::hex::to_hex;
use prost::Message as _;

use crate::storage_v2::RawHashBytes;
use crate::write_bytes_if_missing;

const COMMIT_ID_LENGTH: usize = 20;

/// The part of jj's `git_store.proto` that it still writes.
#[derive(Clone, PartialEq, prost::Message)]
struct Metadata {
    #[prost(bytes = "vec", repeated, tag = "2")]
    predecessors: Vec<Vec<u8>>,
    #[prost(bytes = "vec", tag = "4")]
    change_id: Vec<u8>,
    #[prost(bool, tag = "10")]
    uses_tree_conflict_format: bool,
}

impl Metadata {
    fn of(commit: &Commit) -> Self {
        let predecessors = commit.predecessors.iter();
        Self {
            predecessors: predecessors.map(|id| id.to_bytes()).collect(),
            change_id: commit.change_id.to_bytes(),
            uses_tree_conflict_format: true,
        }
    }
}

pub(super) struct CommitMetadata {
    dir: PathBuf,
    table: TableStore,
}

impl CommitMetadata {
    /// The table of the Git backend whose store is at `store_path`.
    pub(super) fn load(store_path: &Path) -> Self {
        let dir = store_path.join("extra");
        let table = TableStore::load(dir.clone(), COMMIT_ID_LENGTH);
        Self { dir, table }
    }

    /// Record the metadata of `commit`. The result is false, and nothing is
    /// recorded, if there is other metadata for this id.
    pub(super) fn add(&self, id: &CommitId, commit: &Commit) -> Result<bool> {
        let metadata = Metadata::of(commit).encode_to_vec();
        let locked = self.table.get_head_locked();
        let (head, _lock) = locked.map_err(|e| anyhow!("read the commit metadata: {e}"))?;
        if let Some(known) = head.get_value(id.as_bytes()) {
            return Ok(known == metadata);
        }

        // A new file also takes the place of small files below it, by the same
        // rule as jj, so that the stack stays low.
        let mut below = "";
        let mut merged = Vec::new();
        let mut count = 1;
        for file in head.ancestor_segments() {
            if 2 * count < file.segment_num_entries() {
                below = file.name();
                break;
            }
            count += file.segment_num_entries();
            merged.push(self.entries(file.name())?);
        }
        let mut entries: BTreeMap<Vec<u8>, Vec<u8>> = merged.into_iter().rev().flatten().collect();
        entries.insert(id.to_bytes(), metadata);

        let bytes = encode(below, &entries)?;
        let name = to_hex(&blake2b_hash(&RawHashBytes(&bytes)));
        write_bytes_if_missing(&self.dir.join(&name), &bytes)?;
        let heads = self.dir.join("heads");
        std::fs::write(heads.join(&name), "").context("add a head of the commit metadata")?;
        std::fs::remove_file(heads.join(head.name()))
            .context("remove a head of the commit metadata")?;
        Ok(true)
    }

    fn entries(&self, name: &str) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let path = self.dir.join(name);
        let bytes = std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        decode(&bytes).with_context(|| format!("{} is damaged", path.display()))
    }
}

fn encode(below: &str, entries: &BTreeMap<Vec<u8>, Vec<u8>>) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    out.extend(u32::try_from(below.len())?.to_le_bytes());
    out.extend(below.as_bytes());
    out.extend(u32::try_from(entries.len())?.to_le_bytes());
    let mut offset = 0_usize;
    for (key, value) in entries {
        out.extend(key);
        out.extend(u32::try_from(offset)?.to_le_bytes());
        offset += value.len();
    }
    entries.values().for_each(|value| out.extend(value));
    Ok(out)
}

/// The entries of one file, or `None` if it is not complete.
fn decode(bytes: &[u8]) -> Option<Vec<(Vec<u8>, Vec<u8>)>> {
    let (below, rest) = split_u32(bytes)?;
    let (count, rest) = split_u32(rest.get(below as usize..)?)?;
    let row = COMMIT_ID_LENGTH + 4;
    let (index, values) = rest.split_at_checked((count as usize).checked_mul(row)?)?;
    let rows = index.chunks_exact(row).map(|row| {
        let (key, offset) = row.split_at(COMMIT_ID_LENGTH);
        Some((key.to_vec(), split_u32(offset)?.0 as usize))
    });
    let rows: Vec<_> = rows.collect::<Option<_>>()?;
    let ends = rows.iter().skip(1).map(|(_, offset)| *offset);
    let ends: Vec<_> = ends.chain([values.len()]).collect();
    let entries = rows.into_iter().zip(ends);
    entries
        .map(|((key, start), end)| Some((key, values.get(start..end)?.to_vec())))
        .collect()
}

fn split_u32(bytes: &[u8]) -> Option<(u32, &[u8])> {
    let (value, rest) = bytes.split_first_chunk::<4>()?;
    Some((u32::from_le_bytes(*value), rest))
}

#[cfg(test)]
mod tests {
    use jj_lib::backend::{ChangeId, MillisSinceEpoch, Signature, SigningFn, Timestamp, TreeId};
    use jj_lib::config::StackedConfig;
    use jj_lib::conflict_labels::ConflictLabels;
    use jj_lib::default_backend_factories::default_backend_factories;
    use jj_lib::merge::Merge;
    use jj_lib::settings::UserSettings;
    use jj_lib::store::Store;
    use proptest::prelude::*;

    use super::*;
    use crate::Repository;

    /// There are few different values, so that commits get the id of another.
    #[derive(Clone, Debug)]
    struct Draft {
        parents: Vec<usize>,
        predecessors: Vec<usize>,
        change: u8,
        milliseconds: i64,
        name: &'static str,
        conflict: bool,
        signed: bool,
    }

    fn drafts() -> impl Strategy<Value = Vec<Draft>> {
        let draft = (
            prop::collection::btree_set(0..4usize, 1..4),
            prop::collection::vec(0..4usize, 0..2),
            0..2u8,
            prop::sample::select(vec![-1500, 0, 999, 1000, 1500]),
            prop::sample::select(vec!["", "someone"]),
            prop::bool::weighted(0.2),
            prop::bool::weighted(0.1),
        );
        let draft = draft.prop_map(|fields| Draft {
            parents: fields.0.into_iter().collect(),
            predecessors: fields.1,
            change: fields.2,
            milliseconds: fields.3,
            name: fields.4,
            conflict: fields.5,
            signed: fields.6,
        });
        prop::collection::vec(draft, 1..24)
    }

    fn commit(draft: &Draft, known: &[CommitId], empty_tree: &TreeId) -> Commit {
        let pick = |numbers: &[usize]| -> Vec<CommitId> {
            let mut ids: Vec<CommitId> = Vec::new();
            for number in numbers {
                let id = &known[number % known.len()];
                if !ids.contains(id) {
                    ids.push(id.clone());
                }
            }
            ids
        };
        let signature = Signature {
            name: draft.name.to_string(),
            email: draft.name.to_string(),
            timestamp: Timestamp {
                timestamp: MillisSinceEpoch(draft.milliseconds),
                tz_offset: 60,
            },
        };
        Commit {
            parents: pick(&draft.parents),
            predecessors: pick(&draft.predecessors),
            root_tree: match draft.conflict {
                true => Merge::from_vec(vec![empty_tree.clone(); 3]),
                false => Merge::resolved(empty_tree.clone()),
            },
            conflict_labels: ConflictLabels::unlabeled().into_merge(),
            change_id: ChangeId::new(vec![draft.change; 16]),
            description: String::new(),
            author: signature.clone(),
            committer: signature,
            secure_sig: None,
        }
    }

    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let to = to.join(entry.file_name());
            match entry.file_type().unwrap().is_dir() {
                true => copy(&entry.path(), &to),
                false => drop(std::fs::copy(entry.path(), to).unwrap()),
            }
        }
    }

    fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = BTreeMap::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = PathBuf::from(path.file_name().unwrap());
            match path.is_dir() {
                true => {
                    let below = self::files(&path).into_iter();
                    files.extend(below.map(|(below, bytes)| (name.join(below), bytes)));
                }
                false => drop(files.insert(name, std::fs::read(&path).unwrap())),
            }
        }
        files
    }

    async fn check(drafts: &[Draft]) {
        let dir = tempfile::tempdir().unwrap();
        let (ours, jjs) = (dir.path().join("ours"), dir.path().join("jjs"));
        let settings = UserSettings::from_config_and_home_dir(StackedConfig::with_defaults(), None);
        let settings = settings.unwrap();
        let repo = Repository::new(&settings, ours.clone(), None).unwrap();
        copy(&ours, &jjs);
        let stock = default_backend_factories().load_repo(&settings, &jjs.join(".jj/repo"));
        let (store, stock) = (repo.repo_loader.store(), stock.unwrap().store().clone());

        let mut known = vec![store.root_commit_id().clone()];
        let mut stored: Vec<(CommitId, Commit)> = Vec::new();
        for draft in drafts {
            let commit = commit(draft, &known, store.empty_tree_id());
            let write = async |store: &Store, commit| {
                let mut sign = |_: &[u8]| Ok(b"a signature".to_vec());
                let sign: Option<&mut SigningFn> = match draft.signed {
                    true => Some(&mut sign),
                    false => None,
                };
                store.backend().write_commit(commit, sign).await.unwrap()
            };
            let (id, written) = write(store, commit.clone()).await;
            assert_eq!(written.secure_sig.is_some(), draft.signed);
            // jj adds a commit that it has already to its table a second time,
            // and it is also jj that writes a signed one here.
            let again = stored.iter().find(|(known, _)| *known == id);
            if let Some((_, first)) = again.filter(|_| !draft.signed) {
                // The result still has the milliseconds of the author.
                assert_eq!(Metadata::of(&written), Metadata::of(first));
                continue;
            }
            let expected = write(&stock, commit).await;
            assert_eq!((&id, &written), (&expected.0, &expected.1));
            known.push(id.clone());
            stored.push((id, written));
        }
        for part in [".jj/repo/store/extra", ".git/refs", ".git/objects"] {
            let (ours, jjs) = (files(&ours.join(part)), files(&jjs.join(part)));
            assert_eq!(
                ours.keys().collect::<Vec<_>>(),
                jjs.keys().collect::<Vec<_>>()
            );
            assert!(ours == jjs, "a file in {part} has other bytes");
        }
        // Both what jj has in memory and a new process read the commits.
        let git = repo.git_backend().unwrap();
        for id in &known {
            use jj_lib::backend::Backend as _;
            let expected = stock.backend().read_commit(id).await.unwrap();
            assert_eq!(git.read_commit(id).await.unwrap(), expected);
        }
    }

    #[test]
    fn a_commit_with_the_id_of_another_gets_the_time_that_jj_gives() {
        let draft = |parents: &[usize], predecessors: &[usize], milliseconds| Draft {
            parents: parents.to_vec(),
            predecessors: predecessors.to_vec(),
            change: 0,
            milliseconds,
            name: "",
            conflict: false,
            signed: false,
        };
        let signed = |milliseconds| Draft {
            signed: true,
            ..draft(&[0], &[], milliseconds)
        };
        for drafts in [
            vec![
                draft(&[0], &[], 5000),
                draft(&[0], &[0], 5000),
                draft(&[0], &[1], 5000),
            ],
            // Git has no milliseconds, so these two are one commit.
            vec![
                draft(&[0], &[], -1500),
                draft(&[0, 1], &[], 1500),
                draft(&[0, 1], &[], 1000),
            ],
            // The same signed commit, two times.
            vec![signed(0), signed(0)],
        ] {
            pollster::block_on(check(&drafts));
        }
    }

    #[test]
    fn concurrent_writers_lose_no_metadata() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("extra")).unwrap();
        TableStore::init(dir.path().join("extra"), COMMIT_ID_LENGTH);
        let signature = Signature {
            name: String::new(),
            email: String::new(),
            timestamp: Timestamp {
                timestamp: MillisSinceEpoch(0),
                tz_offset: 0,
            },
        };
        let commit = |n: u8| Commit {
            parents: vec![],
            predecessors: vec![],
            root_tree: jj_lib::merge::Merge::resolved(TreeId::new(vec![0; 20])),
            conflict_labels: jj_lib::conflict_labels::ConflictLabels::unlabeled().into_merge(),
            change_id: ChangeId::new(vec![n; 16]),
            description: String::new(),
            author: signature.clone(),
            committer: signature.clone(),
            secure_sig: None,
        };
        std::thread::scope(|scope| {
            for thread in 0..6u8 {
                let (commit, dir) = (&commit, dir.path());
                scope.spawn(move || {
                    let store = CommitMetadata::load(dir);
                    for n in 0..30u8 {
                        let id = CommitId::new([vec![thread, n], vec![7; 18]].concat());
                        assert!(store.add(&id, &commit(n)).unwrap());
                    }
                });
            }
        });
        // An id has only one entry. The caller finds another id for other metadata.
        let store = CommitMetadata::load(dir.path());
        let id = CommitId::new([vec![0, 0], vec![7; 18]].concat());
        assert!(store.add(&id, &commit(0)).unwrap());
        assert!(!store.add(&id, &commit(1)).unwrap());
        let stock = TableStore::load(dir.path().join("extra"), COMMIT_ID_LENGTH);
        let head = stock.get_head().unwrap();
        for thread in 0..6u8 {
            for n in 0..30u8 {
                let id = [vec![thread, n], vec![7; 18]].concat();
                assert_eq!(
                    head.get_value(&id).unwrap(),
                    Metadata::of(&commit(n)).encode_to_vec()
                );
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]

        #[test]
        fn writes_what_jj_writes(drafts in drafts()) {
            pollster::block_on(check(&drafts));
        }

        #[test]
        fn an_incomplete_file_is_no_table(cut in 0..100usize) {
            let entries = BTreeMap::from([
                (vec![1; COMMIT_ID_LENGTH], vec![1; 9]),
                (vec![2; COMMIT_ID_LENGTH], vec![2; 7]),
            ]);
            let bytes = encode("below", &entries).unwrap();
            assert_eq!(decode(&bytes).unwrap(), entries.into_iter().collect::<Vec<_>>());
            // The table has no length of its last value.
            prop_assume!(cut < bytes.len() - 7);
            assert_eq!(decode(&bytes[..cut]), None);
        }
    }
}
