use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jj_lib::op_heads_store::OpHeadsStore as _;
use jj_tandem_jj::protos::simple_op_store::{
    CommitPredecessors, Operation as OperationProto, OperationMetadata, Timestamp, View,
};
use jj_tandem_jj::protos::simple_store;
use jj_tandem_protocol::hex::{from_hex, to_hex};
use jj_tandem_protocol::history_stream;
use jj_tandem_repository::history_transfer::HistoryLimits;
use jj_tandem_repository::Repository;
use proptest::prelude::*;
use proptest::sample::Index;
use prost::Message as _;

use super::*;
use crate::cache::DiskCache;
use crate::mock_server::{self, MockServer, Reply, Request};
use crate::op_heads_store::TandemOpHeadsStore;
use crate::repo_link;

const WORKSPACE: &str = "mine";

fn connect(server: &MockServer, cache: Option<Arc<DiskCache>>) -> Arc<TandemClient> {
    let mut client = TandemClient::connect_with_cache(&server.addr, &[], cache, None).unwrap();
    Arc::get_mut(&mut client).unwrap().first_wait = Duration::from_millis(1);
    client
}

/// An operation that ended at `ended`, and its id.
fn operation(
    parents: Vec<Vec<u8>>,
    view_id: Vec<u8>,
    commits: &[Vec<u8>],
    ended: i64,
) -> (OperationKey, Vec<u8>) {
    let time = Timestamp {
        millis_since_epoch: ended,
        tz_offset: 0,
    };
    let data = OperationProto {
        view_id,
        parents,
        metadata: Some(OperationMetadata {
            start_time: Some(time),
            end_time: Some(time),
            ..Default::default()
        }),
        commit_predecessors: commits
            .iter()
            .map(|id| CommitPredecessors {
                commit_id: id.clone(),
                predecessor_ids: Vec::new(),
            })
            .collect(),
        stores_commit_predecessors: true,
    }
    .encode_to_vec();
    let (id, _) = ids::operation_with_id(&data).unwrap();
    (id.try_into().unwrap(), data)
}

fn view(heads: Vec<Vec<u8>>) -> (Vec<u8>, Vec<u8>) {
    let data = View {
        head_ids: heads,
        ..Default::default()
    }
    .encode_to_vec();
    (ids::view_with_id(&data).unwrap().0, data)
}

/// A commit that jj can use.
fn commit(description: &str) -> Vec<u8> {
    simple_store::Commit {
        root_tree: vec![vec![4; 20]],
        change_id: vec![5; 16],
        description: description.into(),
        ..Default::default()
    }
    .encode_to_vec()
}

// ─── Against a real repository ───────────────────────────────────────────────

#[derive(Debug, Clone)]
struct Node {
    parents: Vec<usize>,
    ended: i64,
    commits: usize,
    /// The view names one more commit, and the operation does not say that it
    /// wrote it. A land on the server is like that.
    landed: bool,
}

#[derive(Debug, Clone, Copy)]
enum Damage {
    Missing,
    Garbage,
    /// The contents of an entry that is not in the graph. Were it in there, the
    /// stream could give it although it is missing in its own place.
    Swapped,
}

/// A repository with one stored operation, view and commits per node.
struct Stored {
    _directory: tempfile::TempDir,
    repository: Repository,
    operations: Vec<(OperationKey, Vec<u8>)>,
}

impl Stored {
    fn new(graph: &[Node], damaged: &[(Index, bool, Damage)]) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let settings = jj_lib::settings::UserSettings::from_config_and_home_dir(
            jj_lib::config::StackedConfig::with_defaults(),
            None,
        )
        .unwrap();
        let bucket = directory.path().join("bucket");
        std::fs::create_dir_all(&bucket).unwrap();
        let root = directory.path().join("cache");
        let repository = Repository::new(&settings, root.clone(), bucket.to_str()).unwrap();
        let first = repository.get_object_sync("commit", &[0; 20]).unwrap();
        let mut commit = simple_store::Commit::decode(&*first).unwrap();
        commit.parents = vec![vec![0; 20]];
        let mut operations: Vec<(OperationKey, Vec<u8>)> = Vec::new();
        let mut views = Vec::new();
        for (at, node) in graph.iter().enumerate() {
            let mut commits: Vec<Vec<u8>> = (0..node.commits + usize::from(node.landed))
                .map(|nth| {
                    commit.change_id = vec![at as u8 + 1; 16];
                    commit.description = format!("commit {nth} of {at}");
                    let data = commit.encode_to_vec();
                    repository.put_object_sync("commit", &data).unwrap().0
                })
                .collect();
            let landed = commits.split_off(node.commits);
            let first = commits.first().cloned().unwrap_or(vec![0; 20]);
            let (view_id, view) = view([vec![first], landed].concat());
            repository.put_view_sync(&view).unwrap();
            if node.commits > 2 {
                commits.push(vec![0xee; 20]); // not on the server
            }
            let mut parents: Vec<_> = node
                .parents
                .iter()
                .map(|parent| operations[*parent].0.to_vec())
                .collect();
            if parents.is_empty() {
                parents.push(vec![0; 64]);
            }
            let (id, data) = operation(parents, view_id.clone(), &commits, node.ended);
            repository.put_operation_sync(&data).unwrap();
            operations.push((id, data));
            views.push(view_id);
        }
        let stored = |kind: &str, id: &[u8]| {
            let store = walk_to(&root, "op_store");
            store.join(kind).join(to_hex(id))
        };
        let (foreign_view_id, foreign_view) = view(vec![vec![0x77; 20]]);
        let (_, foreign_operation) = operation(vec![vec![0; 64]], foreign_view_id, &[], 0);
        for (at, is_view, damage) in damaged {
            let at = at.index(graph.len());
            let (path, swapped) = match is_view {
                true => (stored("views", &views[at]), &foreign_view),
                false => (stored("operations", &operations[at].0), &foreign_operation),
            };
            assert!(path.parent().unwrap().is_dir());
            let _ = match damage {
                Damage::Missing => std::fs::remove_file(path),
                Damage::Garbage => std::fs::write(path, b"\xff\xff"),
                Damage::Swapped => std::fs::write(path, swapped),
            };
        }
        Self {
            _directory: directory,
            repository,
            operations,
        }
    }

    fn heads(&self, nodes: &BTreeSet<usize>) -> Vec<String> {
        let id = |node: &usize| to_hex(&self.operations[*node].0);
        nodes.iter().map(id).collect()
    }
}

/// The only directory with this name below `from`.
fn walk_to(from: &Path, name: &str) -> std::path::PathBuf {
    let mut pending = vec![from.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                if entry.file_name() == name {
                    return entry.path();
                }
                pending.push(entry.path());
            }
        }
    }
    panic!("no {name}")
}

/// The routes that a load uses, as the server answers them.
struct Served {
    _http: MockServer,
    /// The paths of all requests.
    log: Arc<Mutex<Vec<String>>>,
    client: Arc<TandemClient>,
    store: TandemOpHeadsStore,
    _directory: tempfile::TempDir,
}

/// How the server and the network cut a stream short.
#[derive(Debug, Clone)]
struct Cuts {
    limits: HistoryLimits,
    /// Where the first streams break.
    breaks: Vec<Index>,
}

impl Served {
    fn new(
        stored: Arc<Stored>,
        heads: Arc<Mutex<wire::HeadsBody>>,
        capabilities: &[&str],
        cuts: Cuts,
    ) -> Self {
        let info = mock_server::repo_info(capabilities);
        let log = Arc::new(Mutex::new(Vec::new()));
        let seen = log.clone();
        let mut breaks = cuts.breaks.into_iter();
        let breaks = Mutex::new(move || breaks.next());
        let http = MockServer::start(move |request: Request| {
            seen.lock().unwrap().push(request.path.clone());
            let read = |result: Result<Vec<u8>>| match result {
                Ok(data) => Reply::new(200, data),
                Err(_) => Reply::new(404, Vec::new()),
            };
            let repository = &stored.repository;
            let path: Vec<&str> = request.path.split('/').skip(2).collect();
            match path[..] {
                ["info"] => Reply::json(&info),
                ["heads"] => Reply::json(&*heads.lock().unwrap()),
                ["ops", id] => read(repository.get_operation_sync(&from_hex(id).unwrap())),
                ["views", id] => read(repository.get_view_sync(&from_hex(id).unwrap())),
                ["objects", kind, id] => {
                    read(repository.get_object_sync(kind, &from_hex(id).unwrap()))
                }
                ["ops:stream"] => {
                    let asked = HistoryRequest::decode(&request.body).unwrap();
                    let mut body = Vec::new();
                    repository.stream_history(asked, cuts.limits, |chunk| {
                        body.extend(chunk);
                        true
                    });
                    if let Some(at) = (breaks.lock().unwrap())() {
                        body.truncate(at.index(body.len()));
                    }
                    Reply::new(200, body)
                }
                _ => panic!("unexpected {}", request.path),
            }
        });
        let directory = tempfile::tempdir().unwrap();
        let cache = DiskCache::open(directory.path().join("cache"));
        let client = connect(&http, Some(Arc::new(cache)));
        let link = directory.path();
        std::fs::write(link.join(repo_link::WORKSPACE_ID_FILE), WORKSPACE).unwrap();
        let store = TandemOpHeadsStore::from_client(client.clone(), link).unwrap();
        Self {
            _http: http,
            log,
            client,
            store,
            _directory: directory,
        }
    }

    /// What jj gets when it loads the current heads: the heads, and every
    /// operation, view and commit that it can reach, or `None` for an error.
    fn load(&self) -> Loaded {
        let heads = futures::executor::block_on(self.store.get_op_heads()).unwrap();
        let mut loaded = BTreeMap::new();
        let mut pending: Vec<Vec<u8>> = heads.iter().map(|id| id.to_bytes()).collect();
        while let Some(id) = pending.pop() {
            if id.iter().all(|byte| *byte == 0) || loaded.contains_key(&("operation", id.clone())) {
                continue;
            }
            let data = self.client.get_operation(&id).ok();
            loaded.insert(("operation", id), data.clone());
            let Some(data) = data else { continue };
            let operation = OperationProto::decode(&*data).unwrap();
            pending.extend(operation.parents);
            let view = self.client.get_view(&operation.view_id).ok();
            let named = view
                .iter()
                .flat_map(|data| View::decode(&data[..]).unwrap().head_ids);
            let written = operation.commit_predecessors.into_iter();
            for id in written.map(|commit| commit.commit_id).chain(named) {
                let data = self.client.get_object(wire::KIND_COMMIT, &id);
                loaded.insert(("commit", id), data.ok());
            }
            loaded.insert(("view", operation.view_id), view);
        }
        Loaded {
            heads: heads.iter().map(|id| id.to_bytes()).collect(),
            entries: loaded,
        }
    }
}

struct Loaded {
    heads: Vec<Vec<u8>>,
    entries: BTreeMap<(&'static str, Vec<u8>), Option<Vec<u8>>>,
}

fn graph() -> impl Strategy<Value = Vec<Node>> {
    let node = (
        proptest::collection::vec(any::<Index>(), 0..3),
        prop_oneof![4 => Just(None), 1 => (0..2000i64).prop_map(Some)],
        0..4usize,
        any::<bool>(),
    );
    proptest::collection::vec(node, 1..14).prop_map(|nodes| {
        let nodes = nodes.into_iter().enumerate();
        nodes
            .map(|(at, (parents, wrong_clock, commits, landed))| {
                let parents: BTreeSet<_> = match at {
                    0 => BTreeSet::new(),
                    _ => parents.iter().map(|index| index.index(at)).collect(),
                };
                Node {
                    parents: parents.into_iter().collect(),
                    ended: wrong_clock.unwrap_or(at as i64 * 100),
                    commits,
                    landed,
                }
            })
            .collect()
    })
}

fn cuts() -> impl Strategy<Value = Cuts> {
    let limit = |few: std::ops::Range<usize>| prop_oneof![few, Just(usize::MAX)];
    let breaks = proptest::collection::vec(any::<Index>(), 0..3);
    (limit(1..4000), limit(1..12), breaks).prop_map(|(bytes, operation_reads, breaks)| Cuts {
        limits: HistoryLimits {
            bytes,
            operation_reads,
        },
        breaks,
    })
}

fn damage() -> impl Strategy<Value = Vec<(Index, bool, Damage)>> {
    let kind = prop_oneof![
        Just(Damage::Missing),
        Just(Damage::Garbage),
        Just(Damage::Swapped)
    ];
    proptest::collection::vec((any::<Index>(), any::<bool>(), kind), 0..3)
}

fn heads_body(version: u64, heads: Vec<String>, own: &str) -> wire::HeadsBody {
    wire::HeadsBody {
        version,
        heads,
        workspace_heads: BTreeMap::from([(WORKSPACE.to_string(), own.to_string())]),
        unseen_workspaces: Vec::new(),
    }
}

/// What one load gave with and without the stream, and its requests.
struct Round {
    one_by_one: (Loaded, Vec<String>),
    streamed: (Loaded, Vec<String>),
}

/// Load the heads of a part of the graph, and then those of all of it.
fn load_twice(
    graph: &[Node],
    [split, own]: [Index; 2],
    damaged: &[(Index, bool, Damage)],
    cuts: Cuts,
) -> [Round; 2] {
    let stored = Arc::new(Stored::new(graph, damaged));
    let heads = Arc::new(Mutex::new(heads_body(0, Vec::new(), "")));
    let old = Served::new(stored.clone(), heads.clone(), &[], cuts.clone());
    let new = Served::new(stored.clone(), heads.clone(), &["historyStream"], cuts);
    let split = split.index(graph.len()) + 1;
    let tips = |count: usize| -> BTreeSet<usize> {
        let named: BTreeSet<_> = graph[..count].iter().flat_map(|n| &n.parents).collect();
        (0..count).filter(|at| !named.contains(at)).collect()
    };
    let own = to_hex(&stored.operations[own.index(split)].0);
    [split, graph.len()].map(|count| {
        *heads.lock().unwrap() = heads_body(count as u64, stored.heads(&tips(count)), &own);
        let load = |served: &Served| {
            let loaded = served.load();
            let mut log = std::mem::take(&mut *served.log.lock().unwrap());
            log.retain(|path| path != "/api/info" && path != "/api/heads");
            (loaded, log)
        };
        Round {
            one_by_one: load(&old),
            streamed: load(&new),
        }
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn a_streamed_load_gives_what_single_reads_give(
        graph in graph(),
        picks in any::<[Index; 2]>(),
        damaged in damage(),
        cuts in cuts(),
    ) {
        for round in load_twice(&graph, picks, &damaged, cuts) {
            let (one_by_one, streamed) = (&round.one_by_one.0, &round.streamed.0);
            // The walk starts at the heads, so equal entries mean that a head
            // that only one of them has is behind another one.
            prop_assert_eq!(&one_by_one.entries, &streamed.entries);
            // Only more history in the cache can prove a head superfluous.
            prop_assert!(streamed.heads.iter().all(|head| one_by_one.heads.contains(head)));
            let singles = round.streamed.1.iter().filter(|path| !path.ends_with(":stream"));
            prop_assert!(singles.count() <= round.one_by_one.1.len());
        }
    }

    /// Whatever the clocks say, and also over a connection that breaks.
    #[test]
    fn a_whole_history_leaves_nothing_for_single_reads(
        graph in graph(),
        picks in any::<[Index; 2]>(),
        breaks in proptest::collection::vec(any::<Index>(), 0..3),
    ) {
        let limits = HistoryLimits { bytes: usize::MAX, operation_reads: usize::MAX };
        let most_streams = 1 + breaks.len();
        let not_on_the_server = format!("/api/objects/commit/{}", "ee".repeat(20));
        for round in load_twice(&graph, picks, &[], Cuts { limits, breaks }) {
            let mut requests = round.streamed.1;
            requests.retain(|path| *path != not_on_the_server);
            prop_assert!(requests.iter().all(|path| path == "/api/ops:stream"), "{requests:?}");
            prop_assert!(requests.len() <= most_streams);
        }
    }
}

#[test]
fn the_loaded_history_shows_that_the_workspace_head_is_behind() {
    let resolved = |commits: usize| {
        let node = |at: usize| Node {
            parents: at.checked_sub(1).into_iter().collect(),
            ended: at as i64,
            commits,
            landed: false,
        };
        let stored = Arc::new(Stored::new(&[0, 1, 2].map(node), &[]));
        let ids = stored.heads(&BTreeSet::from([0, 1, 2]));
        let heads = heads_body(1, vec![ids[2].clone()], &ids[0]);
        let limits = HistoryLimits {
            bytes: usize::MAX,
            operation_reads: usize::MAX,
        };
        let breaks = Vec::new();
        let served = Served::new(
            stored,
            Arc::new(Mutex::new(heads)),
            &["historyStream"],
            Cuts { limits, breaks },
        );
        let heads = futures::executor::block_on(served.store.get_op_heads()).unwrap();
        let at = |id: &jj_lib::op_store::OperationId| {
            let id = to_hex(id.as_bytes());
            ids.iter().position(|known| *known == id).unwrap()
        };
        heads.iter().map(at).collect::<Vec<_>>()
    };
    assert_eq!(resolved(1), [2]);
    // Without commits all have the same view. That changes nothing.
    assert_eq!(resolved(0), [2]);
}

// ─── Against a server that does as the test says ─────────────────────────────

/// Operations in a row, the newest first, with a view and a commit each.
fn row(count: usize) -> Vec<(OperationKey, HistoryRecord)> {
    let mut parent = vec![0; 64];
    let mut row: Vec<_> = (0..count)
        .map(|at| {
            let commit_id = [at as u8 + 1; 20];
            let (view_id, view) = view(vec![commit_id.to_vec()]);
            let (id, operation) = operation(
                vec![std::mem::take(&mut parent)],
                view_id,
                &[commit_id.to_vec()],
                at as i64,
            );
            parent = id.to_vec();
            let commit = commit(&format!("commit {at}"));
            let record = HistoryRecord {
                operation,
                view: Some(view),
                commits: vec![(commit_id, Some(commit))],
            };
            (id, record)
        })
        .collect();
    row.reverse();
    row
}

fn body<'a>(records: impl IntoIterator<Item = &'a HistoryRecord>, end: Option<bool>) -> Vec<u8> {
    let mut out = Vec::new();
    history_stream::push_header(&mut out);
    let mut count = 0;
    for record in records {
        history_stream::push_record(&mut out, record);
        count += 1;
    }
    if let Some(more) = end {
        history_stream::push_end(&mut out, count, more);
    }
    out
}

struct FakeServer {
    http: MockServer,
    requests: Arc<Mutex<Vec<HistoryRequest>>>,
    directory: tempfile::TempDir,
}

impl FakeServer {
    fn start(reply: impl Fn(usize, &HistoryRequest) -> Reply + Send + Sync + 'static) -> Self {
        Self::with_capabilities(&["historyStream"], reply)
    }

    fn with_capabilities(
        capabilities: &[&str],
        reply: impl Fn(usize, &HistoryRequest) -> Reply + Send + Sync + 'static,
    ) -> Self {
        let info = mock_server::repo_info(capabilities);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        let http = MockServer::start(move |request| {
            if request.path == "/api/info" {
                return Reply::json(&info);
            }
            let route = (request.method.as_str(), request.path.as_str());
            assert_eq!(route, ("POST", "/api/ops:stream"));
            let asked = HistoryRequest::decode(&request.body).unwrap();
            let turn = {
                let mut seen = seen.lock().unwrap();
                seen.push(asked.clone());
                seen.len() - 1
            };
            reply(turn, &asked)
        });
        Self {
            http,
            requests,
            directory: tempfile::tempdir().unwrap(),
        }
    }

    fn client(&self) -> Arc<TandemClient> {
        self.client_with(DiskCache::open(self.directory.path()))
    }

    fn client_with(&self, cache: DiskCache) -> Arc<TandemClient> {
        connect(&self.http, Some(Arc::new(cache)))
    }

    fn requests(&self) -> Vec<HistoryRequest> {
        self.requests.lock().unwrap().clone()
    }
}

fn heads(ids: &[OperationKey]) -> HeadsState {
    HeadsState {
        heads: ids.iter().map(|id| id.to_vec()).collect(),
        version: 1,
        workspace_heads: BTreeMap::new(),
        unseen_workspaces: Vec::new(),
    }
}

/// Which of a record's operation, view and commits are in the cache.
fn cached(client: &TandemClient, (id, record): &(OperationKey, HistoryRecord)) -> [bool; 3] {
    let cache = client.cache().unwrap();
    let (_, operation) = ids::operation_with_id(&record.operation).unwrap();
    let has = |namespace: &str, id: &[u8], data: Option<&Vec<u8>>| {
        let found = cache.get(namespace, id);
        assert!(found.is_none() || found.as_ref() == data);
        found.is_some()
    };
    let (commit_id, commit) = &record.commits[0];
    [
        has(NAMESPACE_OPERATION, id, Some(&record.operation)),
        has(
            NAMESPACE_VIEW,
            operation.view_id.as_bytes(),
            record.view.as_ref(),
        ),
        has(NAMESPACE_COMMIT, commit_id, commit.as_ref()),
    ]
}

#[test]
fn an_interrupted_stream_goes_on_where_it_broke() {
    let row = row(5);
    let known = row.clone();
    let server = FakeServer::start(move |turn, asked| {
        let from = known.iter().position(|(id, _)| *id == asked.wanted[0]);
        let rest = known[from.unwrap()..].iter().map(|(_, record)| record);
        match turn {
            0 => Reply::new(200, body(rest.take(2), None)),
            1 => Reply::new(502, b"broken".to_vec()),
            2 => Reply {
                headers: vec![("Retry-After", "0".to_string())],
                ..Reply::new(503, Vec::new())
            },
            // The server had enough.
            3 => Reply::new(200, body(rest.take(1), Some(true))),
            // Only the end mark is missing, and nobody needs it.
            _ => Reply::new(200, body(rest, None)),
        }
    });
    let client = server.client();
    let summary = client
        .fetch_history(&heads(&[row[0].0]), WORKSPACE)
        .unwrap();
    let expected = HistorySummary {
        requests: 5,
        operations: 5,
    };
    assert_eq!(summary, expected);
    let wanted: Vec<_> = server.requests().iter().map(|r| r.wanted.clone()).collect();
    assert_eq!(wanted, [0, 2, 2, 2, 3].map(|at| vec![row[at].0]));
    for operation in &row {
        assert_eq!(cached(&client, operation), [true; 3]);
    }
    // All is here, so the next load asks for nothing.
    let summary = client
        .fetch_history(&heads(&[row[0].0]), WORKSPACE)
        .unwrap();
    assert_eq!(summary, HistorySummary::default());
    assert_eq!(server.requests().len(), 5);
}

/// Failures start to count again after progress: there are more of them here
/// than a transfer without progress gets.
#[test]
fn a_stream_that_breaks_after_every_operation_still_ends() {
    let row = row(12);
    let known = row.clone();
    let server = FakeServer::start(move |_, asked| {
        let next = known.iter().find(|(id, _)| *id == asked.wanted[0]).unwrap();
        Reply::new(200, body([&next.1], None))
    });
    let client = server.client();
    let summary = client
        .fetch_history(&heads(&[row[0].0]), WORKSPACE)
        .unwrap();
    assert_eq!((summary.requests, summary.operations), (12, 12));
}

#[test]
fn what_does_not_belong_to_a_wanted_operation_is_left_out() {
    let row = row(2);
    let other = {
        let (view_id, view) = view(vec![vec![0x77; 20]]);
        let (id, operation) = operation(vec![vec![0; 64]], view_id, &[vec![0x77; 20]], 9);
        let commits = vec![([0x77; 20], Some(commit("other")))];
        let view = Some(view);
        (
            id,
            HistoryRecord {
                operation,
                view,
                commits,
            },
        )
    };
    let malformed = HistoryRecord {
        operation: b"\xff".to_vec(),
        ..other.1.clone()
    };
    let mut wrong_parts = row[0].1.clone();
    wrong_parts.view = other.1.view.clone();
    wrong_parts.commits.extend(other.1.commits.clone());
    let mut broken_parts = row[1].1.clone();
    broken_parts.view = Some(b"\xff".to_vec());
    broken_parts.commits[0].1 = Some(b"\xff".to_vec());
    let records = [malformed, other.1.clone(), wrong_parts, broken_parts];
    let server = FakeServer::start(move |_, _| Reply::new(200, body(&records, Some(false))));
    let client = server.client();
    let summary = client
        .fetch_history(&heads(&[row[0].0]), WORKSPACE)
        .unwrap();
    assert_eq!((summary.requests, summary.operations), (1, 2));
    assert_eq!(cached(&client, &other), [false; 3]);
    // One commit too many: which of them to believe?
    assert_eq!(cached(&client, &row[0]), [true, false, false]);
    assert_eq!(cached(&client, &row[1]), [true, false, false]);
}

#[test]
fn a_record_names_only_commits_of_its_operation_or_its_view() {
    let key = |byte| [byte; 20];
    let view = || {
        Some(View {
            head_ids: vec![key(2).to_vec(), key(3).to_vec()],
            ..Default::default()
        })
    };
    let (_, data) = operation(vec![vec![0; 64]], vec![7; 64], &[key(1).to_vec()], 0);
    let (_, operation) = ids::operation_with_id(&data).unwrap();
    let accepts = |view: Option<View>, named: &[u8]| {
        let view = view.map(|view| ids::view_with_id(&view.encode_to_vec()).unwrap().1);
        let commits: Vec<_> = named.iter().map(|byte| (key(*byte), None)).collect();
        check_commit_keys(&operation, view, &commits).is_ok()
    };
    // jj reads what is not named on its own.
    for named in [&[][..], &[1], &[3], &[3, 1, 2]] {
        assert!(accepts(view(), named), "{named:?}");
    }
    for named in [&[4][..], &[1, 4], &[1, 1], &[2, 2]] {
        assert!(!accepts(view(), named), "{named:?}");
    }
    assert!(accepts(None, &[1]));
    assert!(!accepts(None, &[1, 2]));
}

/// jj then reads on its own, and reports what is wrong.
#[test]
fn a_transfer_without_progress_gives_up() {
    let busy = Reply {
        headers: vec![("Retry-After", "0".to_string())],
        ..Reply::new(503, Vec::new())
    };
    for (reply, requests, error) in [
        (
            Reply::new(200, body([], Some(true))),
            1,
            Some("no operation"),
        ),
        (Reply::new(200, body([], Some(false))), 1, None),
        (Reply::new(200, body([], None)), 6, Some("no progress")),
        (Reply::new(200, b"noise".to_vec()), 6, Some("no progress")),
        (Reply::new(502, Vec::new()), 6, Some("no progress")),
        (busy, 10, Some("busy")),
        (Reply::new(403, Vec::new()), 1, Some("403")),
    ] {
        let Reply {
            status,
            headers,
            body,
        } = reply;
        let server = FakeServer::start(move |_, _| Reply {
            status,
            headers: headers.clone(),
            body: body.clone(),
        });
        let client = server.client();
        let result = client.fetch_history(&heads(&[row(1)[0].0]), WORKSPACE);
        match (result, error) {
            (Ok(summary), None) => assert_eq!(summary.operations, 0),
            (Err(actual), Some(error)) => {
                let actual = format!("{actual:#}");
                assert!(actual.contains(error), "{actual}");
            }
            (result, _) => panic!("{status}: {result:?}"),
        }
        assert_eq!(server.requests().len(), requests);
        client.prefetch_history(&heads(&[row(1)[0].0]), WORKSPACE);
    }
}

#[test]
fn a_transfer_stops_at_half_of_the_cache() {
    let row = row(40);
    let records = row.clone();
    let server = FakeServer::start(move |_, _| {
        let records = records.iter().map(|(_, record)| record);
        Reply::new(200, body(records, Some(false)))
    });
    // The view, the commit and the operation of the first 20.
    let half: u64 = row[..20]
        .iter()
        .flat_map(|(_, record)| {
            let view = record.view.as_ref().unwrap();
            [
                &record.operation,
                view,
                record.commits[0].1.as_ref().unwrap(),
            ]
            .map(|data| entry_size(data.len()))
        })
        .sum();
    for (max_bytes, kept) in [(2 * half, 20), (2 * half - 2, 19)] {
        let directory = tempfile::tempdir().unwrap();
        let client = server.client_with(DiskCache::with_max_bytes(directory.path(), max_bytes));
        let mut arrivals = Arrivals::new(client.cache().unwrap());
        arrivals.want(&row[0].0);
        let result = client.fetch_arrivals(&[], MAX_REQUEST_IDS, &mut arrivals);
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("half"), "{error}");
        assert_eq!(arrivals.operations.len(), kept);
        assert!(row[..kept]
            .iter()
            .all(|(id, _)| arrivals.operations.contains_key(id)));
        // The oldest did not arrive, so none of them has its ancestors.
        arrivals.install();
        let kept = [false, true, true];
        assert!(row[..19]
            .iter()
            .all(|operation| cached(&client, operation) == kept));
    }
}

/// The rest of the stream here is noise, which would be an error.
#[test]
fn a_transfer_stops_when_nothing_is_missing() {
    let row = row(3);
    let mut stream = body(row.iter().map(|(_, record)| record), None);
    stream.extend(b"noise");
    let server = FakeServer::start(move |_, _| Reply::new(200, stream.clone()));
    let client = server.client();
    client.store_in_cache(NAMESPACE_OPERATION, &row[2].0, &row[2].1.operation);
    let summary = client
        .fetch_history(&heads(&[row[0].0]), WORKSPACE)
        .unwrap();
    assert_eq!((summary.requests, summary.operations), (1, 2));
    assert_eq!(cached(&client, &row[2]), [true, false, false]);
}

/// Otherwise the next load would stop at an operation whose parents are not
/// there, and jj would read all of them one by one.
#[test]
fn no_operation_is_cached_without_its_parents() {
    let row = row(4);
    let records = row.clone();
    let server = FakeServer::start(move |_, _| {
        let records = records.iter().map(|(_, record)| record);
        Reply::new(200, body(records, Some(false)))
    });
    let client = server.client();
    client.store_in_cache(NAMESPACE_OPERATION, &[0xab; 64], b"makes the directories");
    // A file where the second oldest needs a directory.
    let operations = walk_to(server.directory.path(), NAMESPACE_OPERATION);
    std::fs::write(operations.join(to_hex(&row[2].0[..1])), b"").unwrap();
    client
        .fetch_history(&heads(&[row[0].0]), WORKSPACE)
        .unwrap();
    let kept = [0, 1, 2, 3].map(|at| cached(&client, &row[at]));
    let alone = [false, true, true];
    assert_eq!(kept, [alone, alone, alone, [true; 3]]);
}

#[test]
fn only_a_client_with_a_cache_asks_and_only_a_server_with_the_route() {
    let wanted = heads(&[row(1)[0].0]);
    let old = FakeServer::with_capabilities(&["objectStream"], |_, _| panic!("asked"));
    let summary = old.client().fetch_history(&wanted, WORKSPACE).unwrap();
    assert_eq!(summary, HistorySummary::default());

    let new = FakeServer::start(|_, _| panic!("asked"));
    let without_cache = connect(&new.http, None);
    let summary = without_cache.fetch_history(&wanted, WORKSPACE).unwrap();
    assert_eq!(summary, HistorySummary::default());

    // The root operation and ids of old repositories are not on the server.
    let mut roots = heads(&[[0; 64]]);
    roots.heads.push(vec![7; 20]);
    let summary = new.client().fetch_history(&roots, WORKSPACE).unwrap();
    assert_eq!(summary, HistorySummary::default());
}

#[test]
fn a_request_names_the_heads_that_are_here_with_its_own_first() {
    let server = FakeServer::start(|_, _| Reply::new(200, body([], Some(false))));
    let client = server.client();
    let key = |n: usize| -> OperationKey {
        let mut key = [1; 64];
        key[..2].copy_from_slice(&(n as u16).to_le_bytes());
        key
    };
    let own = key(5000);
    let mut state = heads(&[key(2000), key(2001)]);
    for n in 0..=MAX_HELD {
        client.store_in_cache(NAMESPACE_OPERATION, &key(n), b"here");
        state
            .workspace_heads
            .insert(format!("a{n:04}"), key(n).to_vec());
    }
    state
        .workspace_heads
        .insert("absent".into(), key(3000).to_vec());
    state.workspace_heads.insert(WORKSPACE.into(), own.to_vec());
    client.store_in_cache(NAMESPACE_OPERATION, &own, b"here");
    client.fetch_history(&state, WORKSPACE).unwrap();
    let [request] = &server.requests()[..] else {
        panic!("one request");
    };
    assert_eq!(request.wanted, [key(2000), key(2001)]);
    assert_eq!(request.held.len(), 512);
    assert_eq!(request.held[0], own);
    assert_eq!(request.held[1], key(0));
    assert!(!request.held.contains(&key(3000)));

    // Another machine published for this workspace: its head is wanted too.
    let mut moved = heads(&[key(2000)]);
    moved
        .workspace_heads
        .insert(WORKSPACE.into(), key(2002).to_vec());
    client.fetch_history(&moved, WORKSPACE).unwrap();
    let request = server.requests().pop().unwrap();
    assert_eq!(
        (request.wanted, request.held),
        (vec![key(2000), key(2002)], vec![])
    );

    // More wanted than a request takes: the rest comes with the next one.
    let many: Vec<_> = (2000..4000).map(key).collect();
    client.fetch_history(&heads(&many), WORKSPACE).unwrap();
    let requests = server.requests();
    let named = |request: &HistoryRequest| request.wanted.len();
    assert_eq!(
        requests[2..].iter().map(named).collect::<Vec<_>>(),
        [1024, 976]
    );
}

/// `more` can come with the last operation that is missing here.
#[test]
fn nothing_more_is_asked_for_when_all_has_arrived() {
    let row = row(1);
    let record = row[0].1.clone();
    let server = FakeServer::start(move |_, _| Reply::new(200, body([&record], Some(true))));
    let summary = server
        .client()
        .fetch_history(&heads(&[row[0].0]), WORKSPACE)
        .unwrap();
    assert_eq!((summary.requests, summary.operations), (1, 1));
}

#[test]
fn a_request_names_as_many_operations_as_a_server_takes() {
    let here = row(1);
    let server = FakeServer::start(|_, _| Reply::new(200, body([], Some(false))));
    let client = server.client();
    client.store_in_cache(NAMESPACE_OPERATION, &here[0].0, &here[0].1.operation);
    let missing: Vec<OperationKey> = (0..=MAX_REQUEST_IDS)
        .map(|at| {
            let mut id = [1; 64];
            id[..8].copy_from_slice(&at.to_le_bytes());
            id
        })
        .collect();
    let mut state = heads(&missing);
    let own = (WORKSPACE.to_string(), here[0].0.to_vec());
    state.workspace_heads.extend([own]);
    client.fetch_history(&state, WORKSPACE).unwrap();
    let request = &server.requests()[0];
    assert!(!request.held.is_empty());
    assert_eq!(request.wanted.len() + request.held.len(), MAX_REQUEST_IDS);
}

#[test]
fn an_operation_without_its_parent_is_asked_for_again() {
    let row = row(2);
    let records = row.clone();
    let server = FakeServer::start(move |turn, _| {
        let records = records[..turn + 1].iter().map(|(_, record)| record);
        Reply::new(200, body(records, Some(false)))
    });
    for expected in [[false, true, true], [true; 3]] {
        let client = server.client();
        client.prefetch_history(&heads(&[row[0].0]), WORKSPACE);
        assert_eq!(cached(&client, &row[0]), expected);
        assert_eq!(cached(&client, &row[1])[0], expected[0]);
    }
}

/// The order of the answer does not matter, also when both were asked for.
#[test]
fn a_parent_that_comes_first_is_also_stored_first() {
    let row = row(2);
    let records = row.clone();
    let server = FakeServer::start(move |_, _| {
        Reply::new(200, body([&records[1].1, &records[0].1], Some(true)))
    });
    let client = server.client();
    client.store_in_cache(NAMESPACE_OPERATION, &[0xab; 64], b"makes the directories");
    // The parent cannot be stored.
    let operations = walk_to(server.directory.path(), NAMESPACE_OPERATION);
    std::fs::write(operations.join(to_hex(&row[1].0[..1])), b"").unwrap();
    client.prefetch_history(&heads(&[row[0].0, row[1].0]), WORKSPACE);
    let alone = [false, true, true];
    assert_eq!([0, 1].map(|at| cached(&client, &row[at])), [alone; 2]);
    // The child did not ask for its parent again.
    assert_eq!(server.requests().len(), 1);
}

/// Else a server that sends the same for ever would hold a save for ever.
#[test]
fn a_response_that_gives_an_operation_twice_is_read_no_further() {
    let row = row(3);
    let records = [&row[2].1, &row[0].1, &row[2].1, &row[1].1];
    let stream = body(records, Some(false));
    let server = FakeServer::start(move |_, _| Reply::new(200, stream.clone()));
    let client = server.client();
    let result = client.fetch_history(&heads(&[row[0].0]), WORKSPACE);
    let error = format!("{:#}", result.unwrap_err());
    assert!(error.contains(&to_hex(&row[2].0)), "{error}");
    let head_only = [[false, true, true], [false; 3], [false; 3]];
    assert_eq!([0, 1, 2].map(|at| cached(&client, &row[at])), head_only);
    assert_eq!(server.requests().len(), 1);
}

/// v0.5.0 cached commits without a look at their structure.
#[test]
fn a_cached_commit_that_jj_cannot_use_is_read_again() {
    let server = MockServer::start(|request| match request.path.as_str() {
        "/api/info" => Reply::json(&mock_server::repo_info(&[])),
        _ => Reply::new(200, commit("whole")),
    });
    let directory = tempfile::tempdir().unwrap();
    let client = connect(&server, Some(Arc::new(DiskCache::open(directory.path()))));
    let id = [1; 20];
    let without_tree = simple_store::Commit {
        change_id: vec![5; 16],
        ..Default::default()
    };
    client.store_in_cache(NAMESPACE_COMMIT, &id, &without_tree.encode_to_vec());
    let read = client.get_object(wire::KIND_COMMIT, &id).unwrap();
    assert_eq!(read, commit("whole"));
    let cache = client.cache().unwrap();
    assert_eq!(cache.get(NAMESPACE_COMMIT, &id), Some(commit("whole")));
    let read = client.get_cached_object(wire::KIND_COMMIT, &id);
    assert_eq!(read, Some(commit("whole")));
}

#[test]
fn heads_that_did_not_fit_in_a_request_are_asked_for_next() {
    let operations: BTreeMap<_, _> = (0..=MAX_REQUEST_IDS)
        .map(|at| operation(vec![vec![0; 64]], vec![7; 64], &[], at as i64))
        .collect();
    let ids: Vec<_> = operations.keys().copied().collect();
    let server = FakeServer::start(move |_, asked| {
        let record = |id| HistoryRecord {
            operation: operations[id].clone(),
            ..Default::default()
        };
        let records: Vec<_> = asked.wanted.iter().map(record).collect();
        Reply::new(200, body(&records, Some(false)))
    });
    let summary = server.client().fetch_history(&heads(&ids), WORKSPACE);
    let expected = HistorySummary {
        requests: 2,
        operations: 1025,
    };
    assert_eq!(summary.unwrap(), expected);
}

/// While one load waits for operations, another one sees newer heads.
#[test]
fn a_slow_stream_does_not_bring_back_an_old_version() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    const LONG: Duration = Duration::from_secs(10);
    let (begin, begun) = mpsc::channel();
    let (end, ended) = mpsc::channel::<()>();
    let ended = Mutex::new(ended);
    let loads = AtomicUsize::new(0);
    let row = row(1);
    let server = MockServer::start(move |request| match request.path.as_str() {
        "/api/info" => Reply::json(&mock_server::repo_info(&["historyStream"])),
        "/api/heads" => {
            let version = loads.fetch_add(1, Ordering::SeqCst) as u64 + 1;
            let id = to_hex(&row[0].0);
            Reply::json(&heads_body(version, vec![id.clone()], &id))
        }
        "/api/ops:stream" => {
            if loads.load(Ordering::SeqCst) == 1 {
                begin.send(()).unwrap();
                ended.lock().unwrap().recv_timeout(LONG).unwrap();
            }
            Reply::new(200, body([&row[0].1], Some(false)))
        }
        path => panic!("unexpected {path}"),
    });
    let directory = tempfile::tempdir().unwrap();
    let cache = Arc::new(DiskCache::open(directory.path().join("cache")));
    let client = connect(&server, Some(cache));
    let link = directory.path();
    std::fs::write(link.join(repo_link::WORKSPACE_ID_FILE), WORKSPACE).unwrap();
    let store = TandemOpHeadsStore::from_client(client, link).unwrap();
    let version = || std::fs::read(link.join("heads_version_cache")).unwrap();
    // Asserted at the end: a panic here would wait for the slow load.
    let versions = std::thread::scope(|scope| {
        let load = || futures::executor::block_on(store.get_op_heads()).unwrap();
        let slow = scope.spawn(load);
        begun.recv_timeout(LONG).unwrap();
        load();
        let before = version();
        end.send(()).unwrap();
        slow.join().unwrap();
        [before, version()]
    });
    assert_eq!(versions, [b"2", b"2"]);
}

// ─── Against a server that is wrong in ways that the machine chooses ─────────

/// What can be wrong with one answer.
#[derive(Debug, Clone)]
enum Fault {
    Reorder(Index, Index),
    LeaveOut(Index),
    /// An operation comes twice, the second time in another place.
    Repeat(Index, Index),
    /// The first commit of a record has two root trees.
    TwoTrees(Index),
    /// The second commit of a record has the key of the first.
    RepeatedKey(Index),
    /// A commit is missing, and the record does not say so.
    ForgottenKey(Index),
    /// The answer ends early and says that there is more.
    Stop(Index),
    Break(Index),
}

fn faults() -> impl Strategy<Value = Vec<Fault>> {
    let at = any::<Index>;
    let fault = prop_oneof![
        3 => (at(), at()).prop_map(|(a, b)| Fault::Reorder(a, b)),
        1 => at().prop_map(Fault::LeaveOut),
        1 => (at(), at()).prop_map(|(a, b)| Fault::Repeat(a, b)),
        1 => at().prop_map(Fault::TwoTrees),
        1 => at().prop_map(Fault::RepeatedKey),
        1 => at().prop_map(Fault::ForgottenKey),
        1 => at().prop_map(Fault::Stop),
        1 => at().prop_map(Fault::Break),
    ];
    proptest::collection::vec(fault, 0..4)
}

/// A record for each node, without a repository.
fn records(graph: &[Node]) -> Vec<(OperationKey, HistoryRecord)> {
    let mut made: Vec<(OperationKey, HistoryRecord)> = Vec::new();
    for (at, node) in graph.iter().enumerate() {
        let commits: Vec<(CommitKey, _)> = (0..node.commits + usize::from(node.landed))
            .map(|nth| {
                let mut id = [at as u8 + 1; 20];
                id[1] = nth as u8;
                (id, Some(commit(&format!("commit {nth} of {at}"))))
            })
            .collect();
        let mut parents: Vec<_> = node.parents.iter().map(|at| made[*at].0.to_vec()).collect();
        if parents.is_empty() {
            parents.push(vec![0; 64]);
        }
        let mut written: Vec<_> = commits.iter().map(|(id, _)| id.to_vec()).collect();
        let landed = written.split_off(node.commits);
        let (view_id, view) = view([vec![vec![at as u8 + 1; 20]], landed].concat());
        let (id, operation) = operation(parents, view_id, &written, node.ended);
        let record = HistoryRecord {
            operation,
            view: Some(view),
            commits,
        };
        made.push((id, record));
    }
    made
}

/// The wanted nodes and their ancestors, children first, and then the faults.
fn faulty_answer(
    graph: &[Node],
    records: &[(OperationKey, HistoryRecord)],
    asked: &HistoryRequest,
    faults: &[Fault],
) -> Vec<u8> {
    let mut given = vec![false; graph.len()];
    for at in (0..graph.len()).rev() {
        given[at] |= asked.wanted.contains(&records[at].0);
        if given[at] {
            graph[at].parents.iter().for_each(|at| given[*at] = true);
        }
    }
    let nodes = (0..graph.len()).rev().filter(|at| given[*at]);
    let mut answer: Vec<_> = nodes.map(|at| records[at].1.clone()).collect();
    let mut more = false;
    let mut broken = None;
    for fault in faults {
        let len = answer.len();
        if len == 0 {
            break;
        }
        match fault {
            Fault::Reorder(a, b) => answer.swap(a.index(len), b.index(len)),
            Fault::LeaveOut(at) => drop(answer.remove(at.index(len))),
            Fault::Repeat(a, b) => answer.insert(b.index(len), answer[a.index(len)].clone()),
            Fault::TwoTrees(at) => {
                if let Some((_, Some(data))) = answer[at.index(len)].commits.first_mut() {
                    let mut commit = simple_store::Commit::decode(&data[..]).unwrap();
                    commit.root_tree = vec![vec![6; 20]; 2];
                    *data = commit.encode_to_vec();
                }
            }
            Fault::RepeatedKey(at) => {
                if let [first, second, ..] = &mut answer[at.index(len)].commits[..] {
                    second.0 = first.0;
                }
            }
            Fault::ForgottenKey(at) => drop(answer[at.index(len)].commits.pop()),
            Fault::Stop(at) => {
                answer.truncate(at.index(len));
                more = true;
            }
            Fault::Break(at) => broken = Some(at),
        }
    }
    let mut bytes = body(&answer, Some(more));
    if let Some(at) = broken {
        bytes.truncate(at.index(bytes.len()));
    }
    bytes
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    /// Whatever the server does, the cache has only right entries, and an
    /// operation only with all its ancestors. A right server then gives the
    /// rest.
    #[test]
    fn no_answer_leaves_a_wrong_cache(
        graph in graph(),
        turns in proptest::collection::vec(faults(), 0..5),
        most_ids in 1usize..6,
    ) {
        let records = records(&graph);
        let faultless = turns.iter().all(Vec::is_empty);
        let turns = Arc::new(Mutex::new(turns));
        let server = {
            let (graph, records, turns) = (graph.clone(), records.clone(), turns.clone());
            FakeServer::start(move |_, asked| {
                let faults = turns.lock().unwrap().pop().unwrap_or_default();
                Reply::new(200, faulty_answer(&graph, &records, asked, &faults))
            })
        };
        let client = server.client();
        let cache = client.cache().unwrap();
        // Every node is a head, so there can be more than one request takes.
        let load = || {
            let mut arrivals = Arrivals::new(cache);
            records.iter().for_each(|(id, _)| arrivals.want(id));
            let result = client.fetch_arrivals(&[], most_ids, &mut arrivals);
            arrivals.install();
            result
        };
        let has = |at: usize| cache.get(NAMESPACE_OPERATION, &records[at].0).is_some();
        let all_commits = || records.iter().flat_map(|(_, record)| &record.commits);
        let _ = load();
        for (at, node) in graph.iter().enumerate() {
            prop_assert!(!has(at) || node.parents.iter().all(|parent| has(*parent)));
        }
        for (id, commit) in all_commits() {
            let found = cache.get(NAMESPACE_COMMIT, id);
            prop_assert!(found.is_none() || found == *commit);
        }
        if faultless {
            prop_assert!(all_commits().all(|(id, _)| cache.get(NAMESPACE_COMMIT, id).is_some()));
            prop_assert!((0..graph.len()).all(has));
        }
        turns.lock().unwrap().clear();
        load().unwrap();
        prop_assert!((0..graph.len()).all(has));
        prop_assert!(server.requests().iter().all(|asked| asked.wanted.len() <= most_ids));
    }

    #[test]
    fn what_can_be_installed_is_what_has_all_its_ancestors(
        graph in graph(),
        lost in proptest::collection::vec(any::<Index>(), 0..4),
        names in Just((0..14u8).collect::<Vec<_>>()).prop_shuffle(),
    ) {
        let key = |at: usize| [names[at] + 1; 64];
        let lost: BTreeSet<_> = lost.iter().map(|at| at.index(graph.len())).collect();
        let arrived = (0..graph.len()).filter(|at| !lost.contains(at)).map(|at| {
            let parents = graph[at].parents.iter().map(|at| key(*at)).collect();
            (key(at), Arrived { data: Vec::new(), parents })
        });
        let order = installable(&arrived.collect());
        let mut whole = BTreeSet::new();
        for (at, node) in graph.iter().enumerate() {
            if !lost.contains(&at) && node.parents.iter().all(|at| whole.contains(&key(*at))) {
                whole.insert(key(at));
            }
        }
        prop_assert_eq!(order.len(), whole.len());
        prop_assert_eq!(order.iter().copied().collect::<BTreeSet<_>>(), whole);
        for (at, node) in graph.iter().enumerate() {
            let place = |at: usize| order.iter().position(|id| *id == key(at));
            if let Some(child) = place(at) {
                prop_assert!(node.parents.iter().all(|at| place(*at).unwrap() < child));
            }
        }
    }
}
