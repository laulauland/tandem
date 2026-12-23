use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jj_lib::repo_path::RepoPathBuf;
use jj_tandem_jj::ids;
use jj_tandem_jj::protos::simple_store::{tree, tree_value, TreeValue};
use jj_tandem_protocol::object_stream::{self, OBJECT_ID_LEN};

use super::*;
use crate::cache::{DiskCache, RepositoryCache};
use crate::mock_server::{self, MockServer, Reply};

/// A server that knows the handshake and the batch route, and records which
/// ids each batch asked for.
struct FakeServer {
    http: MockServer,
    batches: Arc<Mutex<Vec<Vec<ObjectKey>>>>,
}

impl FakeServer {
    fn start(
        reply: impl Fn(usize, &[ObjectKey]) -> (u16, Vec<u8>) + Send + Sync + 'static,
    ) -> Self {
        Self::with_capabilities(&["objectStream"], move |turn, keys| {
            let (status, body) = reply(turn, keys);
            Reply::new(status, body)
        })
    }

    fn with_capabilities(
        capabilities: &[&str],
        reply: impl Fn(usize, &[ObjectKey]) -> Reply + Send + Sync + 'static,
    ) -> Self {
        let info = mock_server::repo_info(capabilities);
        let batches = Arc::new(Mutex::new(Vec::new()));
        let seen = batches.clone();
        let http = MockServer::start(move |request| {
            if request.path == "/api/info" {
                return Reply::json(&info);
            }
            assert_eq!(
                (request.method.as_str(), request.path.as_str()),
                ("POST", "/api/objects:stream")
            );
            let keys = object_stream::decode_request(&request.body).unwrap();
            let turn = {
                let mut seen = seen.lock().unwrap();
                seen.push(keys.clone());
                seen.len() - 1
            };
            reply(turn, &keys)
        });
        Self { http, batches }
    }

    fn client(&self, cache: Option<Arc<DiskCache>>) -> Arc<TandemClient> {
        let mut client =
            TandemClient::connect_with_cache(&self.http.addr, &[], cache, None).unwrap();
        Arc::get_mut(&mut client).unwrap().first_wait = Duration::from_millis(1);
        client
    }

    fn batches(&self) -> Vec<Vec<ObjectKey>> {
        self.batches.lock().unwrap().clone()
    }
}

/// A body that answers `answers` in order, with the end mark or without.
fn body(answers: &[Answer], finished: bool) -> Vec<u8> {
    let mut out = Vec::new();
    object_stream::push_header(&mut out);
    for answer in answers {
        object_stream::push_answer(&mut out, answer);
    }
    if finished {
        object_stream::push_end(&mut out, answers.len());
    }
    out
}

fn contents(count: u8) -> Vec<Vec<u8>> {
    (0..count)
        .map(|n| format!("file {n}\n").into_bytes())
        .collect()
}

fn file_key(data: &[u8]) -> ObjectKey {
    key(ObjectKind::File, ids::git_file(data).unwrap().as_bytes())
}

fn key(kind: ObjectKind, id: &[u8]) -> ObjectKey {
    ObjectKey {
        kind,
        id: id.try_into().unwrap(),
    }
}

/// The right answer for a key out of `objects`.
fn answer(objects: &[(ObjectKey, Vec<u8>)], key: &ObjectKey) -> Answer {
    objects
        .iter()
        .find(|(known, _)| known == key)
        .map_or(Answer::Missing, |(_, data)| Answer::Found(data.clone()))
}

fn files(contents: &[Vec<u8>]) -> Vec<(ObjectKey, Vec<u8>)> {
    contents
        .iter()
        .map(|data| (file_key(data), data.clone()))
        .collect()
}

/// Collects what `fetch_leaves` delivers.
fn fetch(
    server: &FakeServer,
    keys: &[ObjectKey],
) -> (Result<FetchSummary>, Vec<(ObjectKey, Vec<u8>)>) {
    let mut received = Vec::new();
    let result = server
        .client(None)
        .fetch_leaves(keys.iter().copied(), |key, data| {
            received.push((key, data));
            Ok(())
        });
    (result, received)
}

fn sorted<T: Ord>(mut items: Vec<T>) -> Vec<T> {
    items.sort();
    items
}

#[test]
fn an_interrupted_transfer_asks_only_for_the_rest() {
    let objects = files(&contents(5));
    let known = objects.clone();
    let server = FakeServer::start(move |turn, keys| {
        let answers: Vec<_> = keys.iter().map(|key| answer(&known, key)).collect();
        match turn {
            0 => (200, body(&answers[..2], false)),
            1 => (502, b"broken".to_vec()),
            // The connection dies in the middle of an object.
            2 => {
                let mut cut = body(&answers[..2], false);
                cut.truncate(cut.len() - 1);
                (200, cut)
            }
            _ => (200, body(&answers, true)),
        }
    });
    let keys: Vec<_> = objects.iter().map(|(key, _)| *key).collect();
    let (result, received) = fetch(&server, &keys);

    let bytes = objects.iter().map(|(_, data)| data.len() as u64).sum();
    assert_eq!(
        result.unwrap(),
        FetchSummary {
            requests: 4,
            objects: 5,
            bytes,
            refused: 0
        }
    );
    assert_eq!(
        sorted(received),
        sorted(objects),
        "each object exactly once"
    );
    let batches = server.batches();
    let asked: Vec<_> = batches.iter().map(Vec::len).collect();
    assert_eq!(asked, [5, 3, 3, 2]);
    assert_eq!(batches[1], batches[0][2..]);
    assert_eq!(batches[3], batches[0][3..]);
}

#[test]
fn a_busy_server_is_asked_again_and_not_forever() {
    let objects = files(&contents(1));
    let busy = || Reply {
        headers: vec![("Retry-After", "0".to_string())],
        ..Reply::new(503, Vec::new())
    };
    let known = objects.clone();
    let server = FakeServer::with_capabilities(&["objectStream"], move |turn, keys| {
        if turn < 5 {
            return busy();
        }
        Reply::new(200, body(&[answer(&known, &keys[0])], true))
    });
    let (result, received) = fetch(&server, &[objects[0].0]);
    assert_eq!(result.unwrap().objects, 1);
    assert_eq!(received, objects);

    let server = FakeServer::with_capabilities(&["objectStream"], move |_, _| busy());
    let (result, _) = fetch(&server, &[objects[0].0]);
    assert!(format!("{:#}", result.unwrap_err()).contains("busy"));
    assert_eq!(server.batches().len(), 10);
}

/// Progress makes the count of failures start again.
#[test]
fn a_transfer_that_breaks_after_every_object_still_ends() {
    let objects = files(&contents(12));
    let known = objects.clone();
    let server = FakeServer::start(move |_, keys| (200, body(&[answer(&known, &keys[0])], false)));
    let keys: Vec<_> = objects.iter().map(|(key, _)| *key).collect();
    let (result, received) = fetch(&server, &keys);
    // The last one also lacks its mark, but nothing is left to ask for.
    assert_eq!(result.unwrap().requests, 12);
    assert_eq!(sorted(received), sorted(objects));
}

#[test]
fn a_short_but_finished_answer_is_continued_without_an_error() {
    let objects = files(&contents(3));
    let known = objects.clone();
    let server = FakeServer::start(move |_, keys| (200, body(&[answer(&known, &keys[0])], true)));
    let keys: Vec<_> = objects.iter().map(|(key, _)| *key).collect();
    let (result, received) = fetch(&server, &keys);
    assert_eq!(result.unwrap().requests, 3);
    assert_eq!(sorted(received), sorted(objects));
}

#[test]
fn a_transfer_without_progress_gives_up() {
    for reply in [
        (502, Vec::new()),
        (503, Vec::new()),
        (504, Vec::new()),
        (200, Vec::new()),
        (200, body(&[], false)),
        (200, body(&[], true)),
    ] {
        let server = FakeServer::start(move |_, _| reply.clone());
        let (result, received) = fetch(&server, &[file_key(b"a")]);
        assert!(format!("{:#}", result.unwrap_err()).contains("no progress"));
        assert!(received.is_empty());
        assert_eq!(server.batches().len(), 6);
    }
}

#[test]
fn a_refused_request_is_not_repeated() {
    for status in [403, 500] {
        let server = FakeServer::start(move |_, _| (status, Vec::new()));
        let (result, _) = fetch(&server, &[file_key(b"a")]);
        assert!(result.is_err());
        assert_eq!(server.batches().len(), 1);
    }
}

#[test]
fn wrong_missing_and_unavailable_objects_are_left_out_once() {
    let objects = files(&contents(4));
    let keys: Vec<_> = objects.iter().map(|(key, _)| *key).collect();
    let good = objects[0].clone();
    let known = good.clone();
    let server = FakeServer::start(move |_, asked| {
        let mut bad = vec![
            Answer::Found(b"something else".to_vec()),
            Answer::Missing,
            Answer::Unavailable,
        ];
        let answers: Vec<_> = asked
            .iter()
            .map(|key| {
                if *key == known.0 {
                    Answer::Found(known.1.clone())
                } else {
                    bad.pop().unwrap()
                }
            })
            .collect();
        (200, body(&answers, true))
    });
    let (result, received) = fetch(&server, &keys);
    let summary = result.unwrap();
    assert_eq!(
        (summary.requests, summary.objects, summary.refused),
        (1, 1, 3)
    );
    assert_eq!(received, [good]);
}

#[test]
fn an_error_from_the_receiver_stops_the_transfer() {
    let objects = files(&contents(3));
    let known = objects.clone();
    let server = FakeServer::start(move |_, keys| {
        let answers: Vec<_> = keys.iter().map(|key| answer(&known, key)).collect();
        (200, body(&answers, true))
    });
    let mut calls = 0;
    let result = server
        .client(None)
        .fetch_leaves(objects.iter().map(|(key, _)| *key), |_, _| {
            calls += 1;
            bail!("disk full")
        });
    assert!(format!("{:#}", result.unwrap_err()).contains("disk full"));
    assert_eq!((calls, server.batches().len()), (1, 1));
}

#[test]
fn a_server_without_the_capability_is_not_asked() {
    let server = FakeServer::with_capabilities(&[], |_, _| Reply::new(200, Vec::new()));
    let (result, _) = fetch(&server, &[file_key(b"a")]);
    assert!(result.is_err());
    assert!(server.batches().is_empty());

    let (result, _) = fetch(&server, &[]);
    assert_eq!(result.unwrap(), FetchSummary::default());
}

#[test]
fn only_verified_leaves_are_delivered_and_cached() {
    let objects = files(&contents(2));
    let known = objects.clone();
    let bad = objects[1].0;
    let server = FakeServer::start(move |_, keys| {
        let answers: Vec<_> = keys
            .iter()
            .map(|key| match *key == bad {
                true => Answer::Found(b"something else".to_vec()),
                false => answer(&known, key),
            })
            .collect();
        (200, body(&answers, true))
    });
    let dir = tempfile::tempdir().unwrap();
    let cache = cache_at(dir.path(), 1 << 30);
    let mut received = Vec::new();
    server
        .client(Some(cache.clone()))
        .fetch_leaves(objects.iter().map(|(key, _)| *key), |key, data| {
            received.push((key, data));
            Ok(())
        })
        .unwrap();
    assert_eq!(received, objects[..1]);
    let held = scope(&cache, &server);
    assert_eq!(cached(&held, &objects[0].0), Some(objects[0].1.clone()));
    assert_eq!(cached(&held, &bad), None);
}

// ─── Trees and the cache ─────────────────────────────────────────────────────

fn tree_of(entries: Vec<(&str, tree_value::Value)>) -> (ObjectKey, Vec<u8>) {
    let tree = simple_store::Tree {
        entries: entries
            .into_iter()
            .map(|(name, value)| tree::Entry {
                name: name.to_string(),
                value: Some(TreeValue { value: Some(value) }),
            })
            .collect(),
    };
    let id = ids::git_tree(&tree).unwrap();
    (key(ObjectKind::Tree, id.as_bytes()), tree.encode_to_vec())
}

fn file(key: &ObjectKey) -> tree_value::Value {
    tree_value::Value::File(tree_value::File {
        id: key.id.to_vec(),
        executable: false,
        copy_id: Vec::new(),
    })
}

/// `a` and `dir/b`, as root tree, sub tree, file `a`, file `b`.
fn repository() -> Vec<(ObjectKey, Vec<u8>)> {
    let leaves = files(&[b"content a\n".to_vec(), b"content b\n".to_vec()]);
    let dir = tree_of(vec![("b", file(&leaves[1].0))]);
    let root = tree_of(vec![
        ("a", file(&leaves[0].0)),
        ("dir", tree_value::Value::TreeId(dir.0.id.to_vec())),
    ]);
    vec![root, dir, leaves[0].clone(), leaves[1].clone()]
}

fn serve_repository(mark: fn(Answer) -> Answer) -> FakeServer {
    let known = repository();
    FakeServer::start(move |_, keys| {
        let answers: Vec<_> = keys.iter().map(|key| mark(answer(&known, key))).collect();
        (200, body(&answers, true))
    })
}

fn cache_at(dir: &Path, max_bytes: u64) -> Arc<DiskCache> {
    Arc::new(DiskCache::with_max_bytes(dir, max_bytes))
}

fn scope(cache: &Arc<DiskCache>, server: &FakeServer) -> RepositoryCache {
    cache.repository(&format!("http://{}", server.http.addr))
}

fn cached(cache: &RepositoryCache, key: &ObjectKey) -> Option<Vec<u8>> {
    cache.get(key.kind.name(), &key.id)
}

fn root_id() -> TreeId {
    TreeId::new(repository()[0].0.id.to_vec())
}

fn everything() -> Vec<RepoPathBuf> {
    vec![RepoPathBuf::root()]
}

#[test]
fn a_prefetch_fills_the_cache_level_by_level_and_only_once() {
    let server = serve_repository(|answer| answer);
    let dir = tempfile::tempdir().unwrap();
    let cache = cache_at(dir.path(), 1 << 30);
    let client = server.client(Some(cache.clone()));

    let summary = client.prefetch_trees(&[root_id()], &everything()).unwrap();
    assert_eq!((summary.objects, summary.refused), (4, 0));
    for (key, data) in repository() {
        assert_eq!(cached(&scope(&cache, &server), &key), Some(data));
    }
    let requests = server.batches().len();
    assert_eq!(server.batches()[0], [repository()[0].0]);
    assert_eq!(summary.requests, requests);

    // Another process, the same directory.
    let again = server
        .client(Some(cache_at(dir.path(), 1 << 30)))
        .prefetch_trees(&[root_id()], &everything())
        .unwrap();
    assert_eq!(again, FetchSummary::default());
    assert_eq!(server.batches().len(), requests);
}

#[test]
fn a_prefetch_fetches_only_what_is_absent_or_corrupt() {
    let server = serve_repository(|answer| answer);
    let dir = tempfile::tempdir().unwrap();
    let cache = cache_at(dir.path(), 1 << 30);
    let [root, sub, a, b] = <[_; 4]>::try_from(repository()).unwrap();
    let held = scope(&cache, &server);
    for (key, data) in [&root, &a, &b] {
        held.put(key.kind.name(), &key.id, data).unwrap();
    }
    // An entry that is intact on disk, but is no tree.
    held.put("tree", &sub.0.id, &[0xff; 9]).unwrap();

    let summary = server
        .client(Some(cache.clone()))
        .prefetch_trees(&[root_id()], &everything())
        .unwrap();
    assert_eq!((summary.requests, summary.objects), (1, 1));
    assert_eq!(server.batches(), [vec![sub.0]]);
}

#[test]
fn a_sparse_prefetch_leaves_the_rest_on_the_server() {
    let server = serve_repository(|answer| answer);
    let dir = tempfile::tempdir().unwrap();
    let cache = cache_at(dir.path(), 1 << 30);
    let client = server.client(Some(cache.clone()));
    let sparse = [RepoPathBuf::from_internal_string("dir").unwrap()];
    assert_eq!(
        client
            .prefetch_trees(&[root_id()], &sparse)
            .unwrap()
            .objects,
        3
    );
    let held = scope(&cache, &server);
    let [_, _, a, b] = <[_; 4]>::try_from(repository()).unwrap();
    assert_eq!(cached(&held, &a.0), None);
    assert_eq!(cached(&held, &b.0), Some(b.1));

    let nothing = client.prefetch_trees(&[root_id()], &[]).unwrap();
    assert_eq!(nothing, FetchSummary::default());
}

#[test]
fn content_with_the_wrong_hash_never_enters_the_cache() {
    let server = serve_repository(|answer| match answer {
        Answer::Found(mut data) if data.starts_with(b"content b") => {
            data[0] ^= 1;
            Answer::Found(data)
        }
        answer => answer,
    });
    let dir = tempfile::tempdir().unwrap();
    let cache = cache_at(dir.path(), 1 << 30);
    let summary = server
        .client(Some(cache.clone()))
        .prefetch_trees(&[root_id()], &everything())
        .unwrap();
    assert_eq!((summary.objects, summary.refused), (3, 1));
    assert_eq!(cached(&scope(&cache, &server), &repository()[3].0), None);
}

#[test]
fn a_tree_whose_id_does_not_match_needs_the_servers_word() {
    let (_, data) = repository()[1].clone();
    let old_id = key(ObjectKind::Tree, &[7; OBJECT_ID_LEN]);
    for (normalized, objects) in [(true, 2), (false, 0)] {
        let data = data.clone();
        let leaf = repository()[3].clone();
        let server = FakeServer::start(move |_, keys| {
            let answer = match keys[0] {
                key if key == leaf.0 => Answer::Found(leaf.1.clone()),
                _ if normalized => Answer::NormalizedTree(data.clone()),
                _ => Answer::Found(data.clone()),
            };
            (200, body(&[answer], true))
        });
        let dir = tempfile::tempdir().unwrap();
        let summary = server
            .client(Some(cache_at(dir.path(), 1 << 30)))
            .prefetch_trees(&[TreeId::new(old_id.id.to_vec())], &everything())
            .unwrap();
        assert_eq!(summary.objects, objects);
        assert_eq!(summary.refused, usize::from(!normalized));
    }
}

#[test]
fn a_prefetch_stops_at_half_of_the_cache() {
    // Four small entries take a block of 4 KiB each.
    let total: usize = repository().iter().map(|(_, data)| data.len()).sum();
    for (max_bytes, fits) in [(32 * 1024, true), (32 * 1024 - 1, false)] {
        let server = serve_repository(|answer| answer);
        let dir = tempfile::tempdir().unwrap();
        let result = server
            .client(Some(cache_at(dir.path(), max_bytes)))
            .prefetch_trees(&[root_id()], &everything());
        match result {
            Ok(summary) => assert!(fits && summary.bytes == total as u64),
            Err(error) => {
                assert!(!fits);
                assert!(format!("{error:#}").contains("half"), "{error:#}");
            }
        }
    }
}

#[test]
fn a_prefetch_needs_a_cache_and_a_tree() {
    let server = serve_repository(|answer| answer);
    let nothing = FetchSummary::default();
    let without = server.client(None);
    assert_eq!(
        without.prefetch_trees(&[root_id()], &everything()).unwrap(),
        nothing
    );

    let dir = tempfile::tempdir().unwrap();
    let client = server.client(Some(cache_at(dir.path(), 1 << 30)));
    let empty_tree = TreeId::new(vec![1; 20]);
    assert_eq!(
        client.prefetch_trees(&[empty_tree], &everything()).unwrap(),
        nothing
    );
    assert!(client
        .prefetch_trees(&[TreeId::new(vec![1; 3])], &everything())
        .is_err());
    assert!(server.batches().is_empty());
}

#[test]
fn a_cache_that_cannot_be_written_stops_the_prefetch() {
    let server = serve_repository(|answer| answer);
    let dir = tempfile::tempdir().unwrap();
    let blocked = dir.path().join("file");
    std::fs::write(&blocked, b"").unwrap();
    let result = server
        .client(Some(cache_at(&blocked, 1 << 30)))
        .prefetch_trees(&[root_id()], &everything());
    assert!(result.is_err());
    assert_eq!(server.batches().len(), 1);
}
