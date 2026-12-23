//! Serving many immutable objects as one bounded stream.
//!
//! The caller names the ids; nothing here walks a tree, and nothing outlives
//! the request. At most one object and one chunk are in memory at a time.

use anyhow::{ensure, Context as _, Result};
use jj_lib::object_id::ObjectId as _;
use jj_tandem_jj::ids;
use jj_tandem_jj::protos::simple_store;
use jj_tandem_protocol::object_stream::{self, Answer, ObjectKey};
use prost::Message as _;

use crate::{storage_v2, NotFound, Repository};

/// Once a response holds this many bytes it ends after the current object, and
/// the caller asks again for the rest. That keeps one large clone from holding
/// a stream for minutes, and bounds what an interrupted response wastes.
pub const RESPONSE_BYTE_BUDGET: usize = 32 * 1024 * 1024;

/// Small objects are gathered into chunks of at least this size.
const CHUNK_BYTES: usize = 64 * 1024;

/// What a record costs besides its object.
const RECORD_BYTES: usize = 5;

/// How a stream ended, for the request log.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StreamSummary {
    pub answered: usize,
    pub bytes: usize,
}

impl Repository {
    /// `Found`, `NormalizedTree` or `Missing`.
    pub fn read_object(&self, kind: &str, id: &[u8]) -> Result<Answer> {
        let data = match self.get_object_sync(kind, id) {
            Ok(data) => data,
            Err(error) if error.is::<NotFound>() => return Ok(Answer::Missing),
            Err(error) => return Err(error),
        };
        if kind == "tree" && self.is_normalized_tree(id, &data)? {
            return Ok(Answer::NormalizedTree(data));
        }
        Ok(Answer::Found(data))
    }

    /// Whether `data` is the normalized form of the Git tree `id` instead of
    /// the tree itself. Anything else that does not hash to `id` is an error.
    fn is_normalized_tree(&self, id: &[u8], data: &[u8]) -> Result<bool> {
        let served = ids::git_tree(&simple_store::Tree::decode(data).context("decode tree")?)?;
        if served.as_bytes() == id {
            return Ok(false);
        }
        let git = self.git_backend()?.git_repo();
        let raw = git.try_find_object(gix_hash::ObjectId::try_from(id)?)?;
        match raw {
            Some(raw) => ensure!(
                ids::normalized_git_tree(id, &raw.data)? == served,
                "the stored tree hashes to {served} and is not its normalized form"
            ),
            // A checkpoint keeps only the normalized form, so on a server that
            // started from one the Git bytes are gone. What is left is the
            // segment, whose content hash the catalog checks, and the server
            // that wrote it from an imported Git tree.
            None => ensure!(
                self.catalog.contains(storage_v2::KIND_TREE, id),
                "the stored tree hashes to {served}, and no checkpoint has it"
            ),
        }
        Ok(true)
    }

    /// Whether an object is known to be larger than `limit` without reading
    /// it. An object that is only in a checkpoint has to be read to know.
    fn is_known_to_exceed(&self, id: &[u8], limit: usize) -> bool {
        let size = || {
            let id = gix_hash::ObjectId::try_from(id).ok()?;
            let header = self.git_backend().ok()?.git_repo().try_find_header(id);
            Some(header.ok()??.size())
        };
        size().is_some_and(|size| size > limit as u64)
    }

    /// Answer `keys` in order through `emit`, which returns false once nobody
    /// is listening any more.
    pub fn stream_objects(
        &self,
        keys: &[ObjectKey],
        byte_budget: usize,
        emit: impl FnMut(Vec<u8>) -> bool,
    ) -> StreamSummary {
        write_answers(keys, byte_budget, |key| self.answer(key), emit)
    }

    fn answer(&self, key: &ObjectKey) -> Answer {
        if self.is_known_to_exceed(&key.id, object_stream::MAX_OBJECT_BYTES) {
            return Answer::Unavailable;
        }
        self.read_object(key.kind.name(), &key.id)
            // One unreadable object must not cost the caller the others. The
            // single-object read that follows reports the reason.
            .unwrap_or_else(|error| {
                tracing::warn!(kind = key.kind.name(), error = %format!("{error:#}"), "cannot stream an object");
                Answer::Unavailable
            })
    }
}

fn write_answers(
    keys: &[ObjectKey],
    byte_budget: usize,
    mut read: impl FnMut(&ObjectKey) -> Answer,
    mut emit: impl FnMut(Vec<u8>) -> bool,
) -> StreamSummary {
    let mut summary = StreamSummary::default();
    let mut chunk = Vec::new();
    object_stream::push_header(&mut chunk);
    for key in keys {
        // Checked before a read, so the first object is always sent: a budget
        // can slow a caller down but never stop its progress.
        if summary.answered > 0 && summary.bytes >= byte_budget {
            break;
        }
        let answer = read(key);
        // What was read counts, also when the object turns out too large to
        // send: a request for many of those must end like any other.
        summary.bytes += RECORD_BYTES + answer.data().len();
        object_stream::push_answer(&mut chunk, &answer);
        summary.answered += 1;
        if chunk.len() >= CHUNK_BYTES && !emit(std::mem::take(&mut chunk)) {
            return summary;
        }
    }
    object_stream::push_end(&mut chunk, summary.answered);
    emit(chunk);
    summary
}

#[cfg(test)]
mod tests {
    use super::*;
    use jj_tandem_protocol::object_stream::{AnswerReader, ObjectKind};

    fn keys(count: u8) -> Vec<ObjectKey> {
        (0..count)
            .map(|byte| ObjectKey {
                kind: ObjectKind::File,
                id: [byte; 20],
            })
            .collect()
    }

    fn collect(
        keys: &[ObjectKey],
        budget: usize,
        size: usize,
    ) -> (StreamSummary, Vec<Vec<u8>>, Vec<Answer>) {
        let mut chunks = Vec::new();
        let summary = write_answers(
            keys,
            budget,
            |key| Answer::Found(vec![key.id[0]; size]),
            |chunk| {
                chunks.push(chunk);
                true
            },
        );
        let bytes = chunks.concat();
        let mut reader = AnswerReader::new(&bytes[..], keys.len()).unwrap();
        let answers = std::iter::from_fn(|| reader.next_answer().unwrap()).collect();
        (summary, chunks, answers)
    }

    #[test]
    fn a_response_is_about_32_mebibytes() {
        // What one interrupted response can waste.
        assert_eq!(RESPONSE_BYTE_BUDGET, 33_554_432);
    }

    #[test]
    fn answers_come_back_in_request_order() {
        let (summary, _, answers) = collect(&keys(3), usize::MAX, 4);
        assert_eq!(answers, [0, 1, 2].map(|byte| Answer::Found(vec![byte; 4])));
        assert_eq!(
            summary,
            StreamSummary {
                answered: 3,
                bytes: 3 * (5 + 4)
            }
        );
    }

    #[test]
    fn the_byte_budget_ends_a_response_after_the_object_that_reaches_it() {
        // Every record is ten bytes.
        for (budget, answered) in [(0, 1), (1, 1), (10, 1), (11, 2), (20, 2), (21, 3)] {
            let (summary, _, answers) = collect(&keys(5), budget, 5);
            assert_eq!(answers.len(), answered, "budget {budget}");
            assert_eq!(summary.answered, answered, "budget {budget}");
        }
    }

    #[test]
    fn small_objects_share_a_chunk_and_large_ones_do_not_pile_up() {
        let (_, chunks, _) = collect(&keys(100), usize::MAX, 10);
        assert_eq!(chunks.len(), 1);
        let (_, chunks, _) = collect(&keys(4), usize::MAX, CHUNK_BYTES);
        assert_eq!(chunks.len(), 5, "one per object and one for the end");
    }

    #[test]
    fn a_departed_reader_stops_the_reads() {
        let mut reads = 0;
        let summary = write_answers(
            &keys(5),
            usize::MAX,
            |_| {
                reads += 1;
                Answer::Found(vec![0; CHUNK_BYTES])
            },
            |_| false,
        );
        assert_eq!((reads, summary.answered), (1, 1));
    }

    #[test]
    fn an_object_too_large_to_send_is_charged_for_the_read() {
        let mut reads = 0;
        let mut body = Vec::new();
        let summary = write_answers(
            &keys(3),
            object_stream::MAX_OBJECT_BYTES,
            |_| {
                reads += 1;
                Answer::Found(vec![0; object_stream::MAX_OBJECT_BYTES + 1])
            },
            |chunk| {
                body.extend(chunk);
                true
            },
        );
        assert_eq!((reads, summary.answered), (1, 1));
        let mut reader = AnswerReader::new(&body[..], 3).unwrap();
        assert_eq!(reader.next_answer().unwrap(), Some(Answer::Unavailable));
        assert_eq!(reader.next_answer().unwrap(), None);
    }

    /// Store a tree as another Git client could have written it.
    fn write_raw_tree(repository: &Repository, mode: &str, target: &[u8]) -> ObjectKey {
        use std::io::Write as _;
        use std::process::{Command, Stdio};
        let raw = [mode.as_bytes(), b" entry\0", target].concat();
        let mut child = Command::new("git")
            .arg("--git-dir")
            .arg(repository.git_backend().unwrap().git_repo_path())
            .args(["hash-object", "-w", "-t", "tree", "--literally", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(&raw).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        let hex = String::from_utf8(output.stdout).unwrap();
        let id = jj_tandem_protocol::hex::from_hex(hex.trim()).unwrap();
        ObjectKey {
            kind: ObjectKind::Tree,
            id: id.try_into().unwrap(),
        }
    }

    #[test]
    fn a_repository_says_why_an_object_is_not_what_was_asked_for() {
        let root = tempfile::tempdir().unwrap();
        let bucket = root.path().join("bucket");
        std::fs::create_dir_all(&bucket).unwrap();
        let settings = jj_lib::settings::UserSettings::from_config_and_home_dir(
            jj_lib::config::StackedConfig::with_defaults(),
            None,
        )
        .unwrap();
        let repository =
            Repository::new(&settings, root.path().join("cache"), bucket.to_str()).unwrap();
        let (file, _) = repository.put_object_sync("file", b"exact\0bytes").unwrap();

        let normal = write_raw_tree(&repository, "100644", &file);
        let old_mode = write_raw_tree(&repository, "100664", &file);
        let submodule = write_raw_tree(&repository, "160000", &file);
        let file = ObjectKey {
            kind: ObjectKind::File,
            id: file.try_into().unwrap(),
        };
        let unknown = ObjectKey {
            kind: ObjectKind::Tree,
            id: [7; 20],
        };

        let expected = simple_store::Tree {
            entries: vec![simple_store::tree::Entry {
                name: "entry".into(),
                value: Some(simple_store::TreeValue {
                    value: Some(simple_store::tree_value::Value::File(
                        simple_store::tree_value::File {
                            id: file.id.to_vec(),
                            executable: false,
                            copy_id: Vec::new(),
                        },
                    )),
                }),
            }],
        }
        .encode_to_vec();
        let keys = [normal, old_mode, submodule, unknown, file];
        let mut body = Vec::new();
        let summary = repository.stream_objects(&keys, usize::MAX, |chunk| {
            body.extend(chunk);
            true
        });
        assert_eq!(summary.answered, keys.len());
        let mut reader = AnswerReader::new(&body[..], keys.len()).unwrap();
        let answers: Vec<_> = std::iter::from_fn(|| reader.next_answer().unwrap()).collect();
        assert_eq!(
            answers,
            [
                Answer::Found(expected.clone()),
                Answer::NormalizedTree(expected),
                Answer::Unavailable,
                Answer::Missing,
                Answer::Found(b"exact\0bytes".to_vec()),
            ]
        );
        let is_normalized = |key: ObjectKey| {
            let object = repository.read_object(key.kind.name(), &key.id).unwrap();
            matches!(object, Answer::NormalizedTree(_))
        };
        assert_eq!(
            [normal, old_mode, file].map(is_normalized),
            [false, true, false]
        );

        let exceeds = |limit| repository.is_known_to_exceed(&file.id, limit);
        assert_eq!([10, 11, 12].map(exceeds), [true, false, false]);
        assert!(!repository.is_known_to_exceed(&unknown.id, 0));

        // Bytes of another tree are neither the tree nor its normalized form.
        let other = simple_store::Tree::default().encode_to_vec();
        for key in [normal, old_mode, unknown] {
            assert!(repository.is_normalized_tree(&key.id, &other).is_err());
        }
    }
}
