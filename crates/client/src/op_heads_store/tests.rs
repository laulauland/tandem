use std::collections::BTreeMap;

use proptest::prelude::*;

use super::*;

type Graph = BTreeMap<u8, Operation>;

fn id(node: u8) -> Vec<u8> {
    vec![node; 64]
}

/// Operations by number, each with its parents and its view.
fn graph(nodes: &[(u8, &[u8], u8)]) -> Graph {
    let operation = |parents: &[u8], view| Operation {
        parents: parents.iter().map(|parent| id(*parent)).collect(),
        view_id: id(view),
        ..Default::default()
    };
    nodes
        .iter()
        .map(|(node, parents, view)| (*node, operation(parents, *view)))
        .collect()
}

fn heads(graph: &Graph, global: &[u8], workspace: Option<u8>) -> Vec<u8> {
    let global = global.iter().map(|node| id(*node)).collect();
    let read = |id: &[u8]| graph.get(&id[0]).cloned();
    heads_for_workspace(global, workspace.map(id).as_ref(), read)
        .iter()
        .map(|id| id.as_bytes()[0])
        .collect()
}

#[test]
fn a_head_behind_the_global_one_is_not_a_second_head() {
    // 1 is the save of the workspace, 2 is one of somebody else, 3 merges them.
    let graph = graph(&[(1, &[0], 1), (2, &[0], 2), (3, &[2, 1], 3), (4, &[3], 4)]);
    assert_eq!(heads(&graph, &[3], Some(1)), [3]);
    assert_eq!(heads(&graph, &[3], Some(3)), [3]);
    assert_eq!(heads(&graph, &[3], None), [3]);
    // Only lands came after the merge.
    assert_eq!(heads(&graph, &[4], Some(1)), [4]);
    // The server did not merge the two.
    assert_eq!(heads(&graph, &[2], Some(1)), [2, 1]);
    // A workspace that is ahead of the global head.
    assert_eq!(heads(&graph, &[1], Some(3)), [1, 3]);
}

#[test]
fn a_failed_read_ends_the_walk() {
    // The server stops after it gave a merge of many.
    let siblings: Vec<u8> = (2..=255).collect();
    let graph = graph(&[(1, &siblings, 0)]);
    let reads = std::cell::Cell::new(0);
    assert!(!has_ancestor(&id(1), &id(0), |id| {
        reads.set(reads.get() + 1);
        graph.get(&id[0]).cloned()
    }));
    assert_eq!(reads.get(), 2);
}

#[test]
fn many_global_heads_stay_and_take_the_one_of_the_workspace() {
    let graph = graph(&[(1, &[0], 1), (2, &[1], 2), (3, &[1], 3)]);
    assert_eq!(heads(&graph, &[2, 3], Some(1)), [2, 3, 1]);
    assert_eq!(heads(&graph, &[2, 3], Some(3)), [2, 3]);
}

#[test]
fn an_equal_view_does_not_hide_operations() {
    // 2 moves a bookmark and 3 moves it back, so 3 has the view of 1.
    let graph = graph(&[(1, &[0], 7), (2, &[1], 8), (3, &[2], 7), (4, &[0], 7)]);
    assert_eq!(heads(&graph, &[2], Some(1)), [2]);
    assert_eq!(heads(&graph, &[3], Some(1)), [3]);
    // Neither has seen the other.
    assert_eq!(heads(&graph, &[4], Some(1)), [4, 1]);
}

#[test]
fn an_unreadable_head_is_left_to_jj() {
    let graph = graph(&[(1, &[0], 1), (3, &[1], 3)]);
    assert_eq!(heads(&graph, &[8], Some(1)), [8, 1]);
    assert_eq!(heads(&graph, &[3], Some(9)), [3, 9]);
    assert_eq!(heads(&graph, &[8], Some(9)), [8, 9]);
}

#[test]
fn the_walk_stops_at_an_unknown_operation_and_at_its_limit() {
    let gap = graph(&[(1, &[0], 1), (3, &[2], 3), (4, &[3], 4)]);
    assert_eq!(heads(&gap, &[4], Some(1)), [4, 1]);

    // A chain without end: each operation names a parent that nobody saw.
    let reads = std::cell::Cell::new(0);
    let next = |id: &[u8]| {
        reads.set(reads.get() + 1);
        assert!(reads.get() <= 2 * MAX_ANCESTOR_READS, "the walk has no end");
        let number = u64::from_be_bytes(id[..8].try_into().unwrap());
        Some(Operation {
            parents: vec![[&(number + 1).to_be_bytes()[..], &[0; 56]].concat()],
            ..Default::default()
        })
    };
    assert!(!has_ancestor(&[0; 64], &vec![9; 64], next));
    assert_eq!(reads.get(), MAX_ANCESTOR_READS);
}

#[test]
fn the_walk_reads_only_up_to_what_it_looks_for() {
    // 1 merges many, and the first of them has seen 0.
    let merge: Vec<u8> = (2..=255).collect();
    let mut nodes: Vec<(u8, &[u8], u8)> = merge.iter().map(|node| (*node, &[9][..], 0)).collect();
    nodes[0].1 = &[0];
    nodes.push((1, &merge, 0));
    let graph = graph(&nodes);
    let reads = std::cell::Cell::new(0);
    assert!(has_ancestor(&id(1), &id(0), |id| {
        reads.set(reads.get() + 1);
        graph.get(&id[0]).cloned()
    }));
    assert_eq!(reads.get(), 2);
}

proptest! {
    /// Whatever is left out is behind something that stays.
    #[test]
    fn no_head_is_lost(
        nodes in proptest::collection::vec(
            (proptest::collection::vec(any::<proptest::sample::Index>(), 1..4), 0..6u8),
            1..12,
        ),
        global in proptest::collection::btree_set(1..12u8, 1..3),
        workspace in 1..12u8,
        unreadable in proptest::option::of(1..12u8),
    ) {
        let count = nodes.len() as u8;
        let nodes: Vec<(u8, Vec<u8>, u8)> = nodes.iter().enumerate().map(|(at, (parents, view))| {
            let parents = parents.iter().map(|parent| parent.index(at + 1) as u8).collect();
            (at as u8 + 1, parents, *view)
        }).collect();
        let nodes: Vec<_> = nodes.iter().map(|(at, parents, view)| (*at, &parents[..], *view)).collect();
        let whole = graph(&nodes);
        let global: Vec<u8> = global.into_iter().filter(|node| *node <= count).collect();
        prop_assume!(!global.is_empty() && workspace <= count);
        let mut readable = whole.clone();
        unreadable.map(|node| readable.remove(&node));

        let resolved = heads(&readable, &global, Some(workspace));
        let reaches = |from: u8, to: u8| {
            let mut pending = vec![from];
            while let Some(node) = pending.pop() {
                if node == to {
                    return true;
                }
                let parents = whole.get(&node).into_iter().flat_map(|node| &node.parents);
                pending.extend(parents.map(|parent| parent[0]));
            }
            false
        };
        for head in global.iter().chain([&workspace]) {
            let kept = resolved.iter().any(|kept| {
                reaches(*kept, *head)
            });
            prop_assert!(kept, "{head} is lost in {resolved:?}");
        }
    }
}
