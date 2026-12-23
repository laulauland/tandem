use std::collections::BTreeSet;

use jj_tandem_jj::protos::simple_store;
use jj_tandem_protocol::history_stream::{CommitKey, HistoryItem, HistoryReader};
use proptest::prelude::*;
use proptest::sample::Index;

use super::*;

const NO_LIMITS: HistoryLimits = HistoryLimits {
    bytes: usize::MAX,
    operation_reads: usize::MAX,
};

/// An operation in a graph where the walk does not check ids.
#[derive(Debug, Clone)]
struct Node {
    parents: Vec<usize>,
    ended: i64,
}

fn key(node: usize) -> OperationKey {
    let mut id = [1; 64];
    id[0] = node as u8;
    id
}

fn encode(node: &Node) -> Vec<u8> {
    let time = simple_op_store::Timestamp {
        millis_since_epoch: node.ended,
        tz_offset: 0,
    };
    simple_op_store::Operation {
        parents: node.parents.iter().map(|at| key(*at).to_vec()).collect(),
        metadata: Some(simple_op_store::OperationMetadata {
            end_time: Some(time),
            ..Default::default()
        }),
        ..Default::default()
    }
    .encode_to_vec()
}

/// Stream over a graph whose damaged nodes cannot be read, and return the
/// nodes in the order in which they came.
fn stream(
    graph: &[Node],
    damaged: &BTreeSet<usize>,
    [wanted, held]: [&BTreeSet<usize>; 2],
    limits: HistoryLimits,
) -> (HistorySummary, Vec<usize>) {
    let keys = |nodes: &BTreeSet<usize>| nodes.iter().map(|at| key(*at)).collect();
    let request = HistoryRequest {
        wanted: keys(wanted),
        held: keys(held),
    };
    let load = |id: &OperationKey| {
        let at = id[0] as usize;
        (!damaged.contains(&at)).then(|| encode(&graph[at]))
    };
    let mut body = Vec::new();
    let summary = write_history(
        Walk::new(request, limits, load),
        limits.bytes,
        |pending| HistoryRecord {
            operation: pending.data,
            ..Default::default()
        },
        |chunk| {
            body.extend(chunk);
            true
        },
    );
    let mut reader = HistoryReader::new(&body[..]).unwrap();
    let mut order = Vec::new();
    loop {
        match reader.next_item().unwrap() {
            HistoryItem::Record(record) => {
                let position = |node: &Node| encode(node) == record.operation;
                order.push(graph.iter().position(position).unwrap());
            }
            HistoryItem::End { more } => {
                assert_eq!(more, summary.more);
                assert_eq!(order.len(), summary.operations);
                return (summary, order);
            }
        }
    }
}

/// `from` and their ancestors, as far as one can get past damaged nodes.
fn reachable(graph: &[Node], damaged: &BTreeSet<usize>, from: &BTreeSet<usize>) -> BTreeSet<usize> {
    let mut found = BTreeSet::new();
    let mut pending: Vec<usize> = from.iter().copied().collect();
    while let Some(at) = pending.pop() {
        if !damaged.contains(&at) && found.insert(at) {
            pending.extend(&graph[at].parents);
        }
    }
    found
}

/// A graph where every node names older ones, with a time that also is unique.
fn graph(right_clocks: bool) -> impl Strategy<Value = Vec<Node>> {
    let node = (proptest::collection::vec(any::<Index>(), 0..3), 0..100i64);
    proptest::collection::vec(node, 1..30).prop_map(move |nodes| {
        nodes
            .iter()
            .enumerate()
            .map(|(at, (parents, noise))| {
                let parents: BTreeSet<_> = match at {
                    0 => BTreeSet::new(),
                    _ => parents.iter().map(|index| index.index(at)).collect(),
                };
                let time = if right_clocks { at as i64 } else { *noise };
                Node {
                    parents: parents.into_iter().collect(),
                    ended: time * 100 + at as i64,
                }
            })
            .collect()
    })
}

fn pick(choices: &[Index], len: usize) -> BTreeSet<usize> {
    choices.iter().map(|index| index.index(len)).collect()
}

fn choices(count: std::ops::Range<usize>) -> impl Strategy<Value = Vec<Index>> {
    proptest::collection::vec(any::<Index>(), count)
}

proptest! {
    #[test]
    fn a_walk_gives_what_is_wanted_and_not_held(
        graph in graph(true),
        wanted in choices(1..4),
        held in choices(0..4),
    ) {
        let whole = BTreeSet::new();
        let [wanted, held] = [wanted, held].map(|some| pick(&some, graph.len()));
        let (summary, order) = stream(&graph, &whole, [&wanted, &held], NO_LIMITS);
        prop_assert!(!summary.more);
        let given: BTreeSet<_> = order.iter().copied().collect();
        prop_assert_eq!(given.len(), order.len(), "each operation once");
        let known = reachable(&graph, &whole, &held);
        let expected: BTreeSet<_> = reachable(&graph, &whole, &wanted)
            .difference(&known)
            .copied()
            .collect();
        prop_assert_eq!(given, expected);
    }

    /// Wrong clocks and unreadable operations cost extra bytes, and never an
    /// operation that the caller could have reached.
    #[test]
    fn a_walk_never_leaves_out_what_the_caller_lacks(
        graph in graph(false),
        wanted in choices(1..4),
        held in choices(0..4),
        damaged in choices(0..3),
    ) {
        let [wanted, held, damaged] = [wanted, held, damaged].map(|some| pick(&some, graph.len()));
        let (_, order) = stream(&graph, &damaged, [&wanted, &held], NO_LIMITS);
        let given: BTreeSet<_> = order.iter().copied().collect();
        prop_assert_eq!(given.len(), order.len(), "each operation once");
        prop_assert!(given.is_subset(&reachable(&graph, &damaged, &wanted)));
        // A held operation is held with all its ancestors, damaged here or not.
        let known = reachable(&graph, &BTreeSet::new(), &held);
        let lacking: BTreeSet<_> = reachable(&graph, &damaged, &wanted)
            .difference(&known)
            .copied()
            .collect();
        prop_assert!(given.is_superset(&lacking));
        for (at, node) in order.iter().enumerate() {
            let is_named = order[..at].iter().any(|child| graph[*child].parents.contains(node));
            prop_assert!(wanted.contains(node) || is_named, "{node} came from nowhere");
        }
    }

    /// The caller asks again for what the operations so far name.
    #[test]
    fn a_walk_that_is_cut_goes_on_with_the_next_request(
        graph in graph(true),
        wanted in choices(1..4),
        bytes in 1usize..1000,
        operation_reads in 4usize..12,
    ) {
        let whole = BTreeSet::new();
        let wanted = pick(&wanted, graph.len());
        let limits = HistoryLimits { bytes, operation_reads };
        let mut open = wanted.clone();
        let mut received = BTreeSet::new();
        loop {
            let (summary, order) = stream(&graph, &whole, [&open, &whole], limits);
            for node in order {
                if open.remove(&node) {
                    received.insert(node);
                    open.extend(graph[node].parents.iter().filter(|at| !received.contains(*at)));
                }
            }
            if !summary.more {
                break;
            }
            // Too few bytes to even read the wanted ones gives nothing.
            if summary.operations == 0 {
                return Ok(());
            }
        }
        prop_assert!(open.is_empty());
        prop_assert_eq!(received, reachable(&graph, &whole, &wanted));
    }
}

/// `count` operations in a row, the last one newest.
fn chain(count: usize) -> Vec<Node> {
    (0..count)
        .map(|at| Node {
            parents: at.checked_sub(1).into_iter().collect(),
            ended: at as i64,
        })
        .collect()
}

#[test]
fn a_walk_stops_at_the_operation_that_reaches_a_limit() {
    let graph = chain(6);
    let newest = BTreeSet::from([5]);
    let none = BTreeSet::new();
    let walk = |limits| stream(&graph, &none, [&newest, &none], limits);
    for (operation_reads, given) in [(1, 1), (2, 2), (5, 5)] {
        let limits = HistoryLimits {
            operation_reads,
            ..NO_LIMITS
        };
        let (summary, order) = walk(limits);
        assert_eq!((order.len(), summary.more), (given, true), "{limits:?}");
    }
    let limits = HistoryLimits {
        operation_reads: 6,
        ..NO_LIMITS
    };
    let (summary, order) = walk(limits);
    assert_eq!((order.len(), summary.more), (6, false));

    let (whole, _) = walk(NO_LIMITS);
    for (bytes, given) in [(1, 1), (whole.bytes / 2, 3)] {
        let limits = HistoryLimits { bytes, ..NO_LIMITS };
        let (summary, order) = walk(limits);
        assert_eq!((order.len(), summary.more), (given, true), "{limits:?}");
    }
}

/// The operations that are read and not sent also cost memory.
#[test]
fn large_held_operations_use_up_the_byte_limit() {
    let graph = chain(4);
    let limits = HistoryLimits {
        bytes: 1,
        ..NO_LIMITS
    };
    let wanted = BTreeSet::from([2, 3]);
    let (summary, order) = stream(
        &graph,
        &BTreeSet::new(),
        [&wanted, &BTreeSet::new()],
        limits,
    );
    assert!(order.is_empty());
    assert!(summary.more);
}

#[test]
fn a_departed_reader_stops_the_reads() {
    let mut records = 0;
    let graph = chain(5);
    let request = HistoryRequest {
        wanted: vec![key(4)],
        held: Vec::new(),
    };
    let walk = Walk::new(request, NO_LIMITS, |id| {
        Some(encode(&graph[id[0] as usize]))
    });
    let mut chunks = 0;
    write_history(
        walk,
        usize::MAX,
        |pending| {
            records += 1;
            HistoryRecord {
                operation: pending.data,
                view: Some(vec![0; CHUNK_BYTES]),
                commits: Vec::new(),
            }
        },
        |_| {
            chunks += 1;
            false
        },
    );
    assert_eq!((records, chunks), (1, 1));
}

#[test]
fn small_records_share_a_chunk() {
    let graph = chain(5);
    let request = HistoryRequest {
        wanted: vec![key(4)],
        held: Vec::new(),
    };
    let walk = Walk::new(request, NO_LIMITS, |id| {
        Some(encode(&graph[id[0] as usize]))
    });
    let mut chunks = 0;
    let record = |pending: Pending| HistoryRecord {
        operation: pending.data,
        ..Default::default()
    };
    write_history(walk, usize::MAX, record, |_| {
        chunks += 1;
        true
    });
    assert_eq!(chunks, 1);
}

#[test]
fn what_cannot_be_sent_is_left_out() {
    let read = |result: Result<Vec<u8>>| readable("view", &[1], || result);
    assert_eq!(read(Ok(b"view".to_vec())), Some(b"view".to_vec()));
    assert_eq!(read(Err(anyhow::anyhow!("disk"))), None);
    assert_eq!(read(Err(NotFound("view".into()).into())), None);
}

#[test]
fn a_record_has_the_view_and_the_new_commits_of_the_operation() {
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
    let commit = repository.get_object_sync("commit", &[0; 20]).unwrap();
    let write_view = |heads: &[&[u8]]| {
        let view = simple_op_store::View {
            head_ids: heads.iter().map(|id| id.to_vec()).collect(),
            ..Default::default()
        }
        .encode_to_vec();
        (repository.put_view_sync(&view).unwrap(), view)
    };
    let (view_id, view) = write_view(&[&[0; 20]]);
    let write_on = |parents: &[&[u8]], view_id: &[u8], commits: &[u8]| {
        let written = commits
            .iter()
            .map(|byte| simple_op_store::CommitPredecessors {
                commit_id: vec![*byte; 20],
                predecessor_ids: Vec::new(),
            })
            .collect();
        let operation = simple_op_store::Operation {
            view_id: view_id.to_vec(),
            parents: parents.iter().map(|id| id.to_vec()).collect(),
            metadata: Some(simple_op_store::OperationMetadata {
                start_time: Some(Default::default()),
                end_time: Some(Default::default()),
                ..Default::default()
            }),
            commit_predecessors: written,
            stores_commit_predecessors: true,
        }
        .encode_to_vec();
        (
            repository.put_operation_sync(&operation).unwrap(),
            operation,
        )
    };
    let write = |view_id: &[u8], commits: &[u8]| write_on(&[&[0; 64]], view_id, commits);
    let stream_above = |id: &[u8], held: &[&[u8]]| {
        let request = HistoryRequest {
            wanted: vec![id.try_into().unwrap()],
            held: held.iter().map(|id| (*id).try_into().unwrap()).collect(),
        };
        let mut body = Vec::new();
        let summary = repository.stream_history(request, NO_LIMITS, |chunk| {
            body.extend(chunk);
            true
        });
        let mut reader = HistoryReader::new(&body[..]).unwrap();
        let mut records = Vec::new();
        while let HistoryItem::Record(record) = reader.next_item().unwrap() {
            records.push(record);
        }
        assert_eq!(records.len(), summary.operations);
        records
    };
    let stream = |id: &[u8]| stream_above(id, &[]);

    // Commit 7 does not exist. The root operation is not stored.
    let (id, operation) = write(&view_id, &[0, 7]);
    let whole = HistoryRecord {
        operation: operation.clone(),
        view: Some(view.clone()),
        commits: vec![([0; 20], Some(commit.clone())), ([7; 20], None)],
    };
    assert_eq!(stream(&id), std::slice::from_ref(&whole));

    // What does not fit in a record is left out, and all that comes after it.
    let record = |data: &[u8], most_bytes| {
        let operation = simple_op_store::Operation::decode(data).unwrap();
        let data = data.to_vec();
        let mut new_commits = NewCommits::new(&repository, NO_LIMITS);
        repository.record(Pending { data, operation }, &mut new_commits, most_bytes)
    };
    let mut size = RECORD_BASE_BYTES + operation.len() + view.len();
    let without_view = HistoryRecord {
        view: None,
        commits: Vec::new(),
        ..whole.clone()
    };
    assert_eq!(record(&operation, 0), without_view);
    assert_eq!(record(&operation, size - 1), without_view);
    let without_commits = HistoryRecord {
        commits: Vec::new(),
        ..whole.clone()
    };
    assert_eq!(record(&operation, size), without_commits);
    size += 2 * COMMIT_BASE_BYTES;
    assert_eq!(record(&operation, size - 1), without_commits);
    let left_out = record(&operation, size + commit.len() - 1).commits;
    assert_eq!(left_out, [([0; 20], None), ([7; 20], None)]);
    assert_eq!(record(&operation, size + commit.len()), whole);

    // A land on the server: the operation does not say that it wrote the commit.
    let mut landed = simple_store::Commit::decode(&*commit).unwrap();
    landed.parents = vec![vec![0; 20]];
    landed.description = "landed".into();
    let landed = landed.encode_to_vec();
    let (landed_id, landed) = repository.put_object_sync("commit", &landed).unwrap();
    let (landed_view_id, landed_view) = write_view(&[&[0; 20], &landed_id]);
    let (land_id, land) = write_on(&[&id], &landed_view_id, &[]);
    let landed_id: CommitKey = landed_id.try_into().unwrap();
    let land = HistoryRecord {
        operation: land,
        view: Some(landed_view.clone()),
        commits: vec![(landed_id, Some(landed))],
    };
    assert_eq!(stream(&land_id), [land.clone(), whole.clone()]);
    // The next one keeps the view, so it brings nothing.
    let (merge_id, merge) = write_on(&[&land_id, &id], &landed_view_id, &[]);
    let merge = HistoryRecord {
        operation: merge,
        view: Some(landed_view),
        commits: Vec::new(),
    };
    assert_eq!(stream_above(&merge_id, &[&id]), [merge, land]);

    let (id, operation) = write(&[9; 64], &[]);
    let without_view = HistoryRecord {
        operation,
        view: None,
        commits: Vec::new(),
    };
    assert_eq!(stream(&id), [without_view]);
    assert!(stream(&[9; 64]).is_empty());

    // A rewrite of very many commits still gives its operation. The limit for
    // the metadata of an operation is near 87,000 commits.
    let (id, operation) = write(&view_id, &vec![0; 80_000]);
    let without_commits = HistoryRecord {
        operation,
        view: Some(view),
        commits: Vec::new(),
    };
    assert_eq!(stream(&id), [without_commits]);
}

#[test]
fn nothing_is_read_after_the_first_entry_that_does_not_fit() {
    let mut room = Room(10);
    assert_eq!(room.fit(|| Some(vec![1; 4])), Some(vec![1; 4]));
    // Not there at all: that takes no room.
    assert_eq!(room.fit(|| None), None);
    assert_eq!(room.fit(|| Some(vec![2; 5])), Some(vec![2; 5]));
    assert_eq!(room.fit(|| Some(vec![3; 2])), None);
    assert_eq!(room.fit(|| panic!("there is no room")), None);
}
