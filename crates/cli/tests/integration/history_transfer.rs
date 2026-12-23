//! What a save costs after other writers published many operations.
//!
//! jj reads each operation that it has not seen, its view and its new commits
//! one by one. The counts come from the server's own metrics, so they include
//! every request of the daemon, whatever route it takes.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use jj_tandem_client::TandemClient;
use jj_tandem_jj::ids;
use jj_tandem_jj::protos::simple_op_store::{CommitPredecessors, Operation, View};
use jj_tandem_jj::protos::simple_store::Commit;
use jj_tandem_protocol::wire::KIND_COMMIT;
use prost::Message as _;
use serde_json::json;

use crate::clone::{clone_workspace, tree_of};
use crate::common::{self, ServerFixture};
use crate::workspace_daemon::DaemonProcess;

const FOREIGN: &str = "somebody";

/// Finished requests by route template.
type Requests = BTreeMap<String, u64>;

fn requests(fx: &ServerFixture) -> Requests {
    let page = common::api_get(&fx.addr, "/metrics").text().unwrap();
    let mut requests = Requests::new();
    for line in page.lines() {
        let Some(labels) = line.strip_prefix("tandem_http_request_duration_seconds_count{") else {
            continue;
        };
        let (labels, count) = labels.split_once("} ").unwrap();
        let route = labels
            .split(',')
            .find_map(|label| label.strip_prefix("route=\""))
            .unwrap()
            .trim_end_matches('"');
        *requests.entry(route.to_string()).or_default() += count.parse::<u64>().unwrap();
    }
    requests.remove("/metrics");
    requests
}

fn since(before: &Requests, after: Requests) -> Requests {
    after
        .into_iter()
        .map(|(route, count)| {
            let earlier = before.get(&route).copied().unwrap_or(0);
            (route, count - earlier)
        })
        .filter(|(_, count)| *count > 0)
        .collect()
}

/// Publish `count` operations as somebody else, one after the other. Each
/// rewrites a commit, as a save does.
fn publish_foreign(fx: &ServerFixture, count: usize) {
    let client = TandemClient::connect_with_cache(&fx.addr, &[], None, None).unwrap();
    for published in 0..count {
        let state = client.get_heads_state().unwrap();
        let mut operation =
            Operation::decode(&*client.get_operation(&state.heads[0]).unwrap()).unwrap();
        let mut view = View::decode(&*client.get_view(&operation.view_id).unwrap()).unwrap();
        let previous = view.wc_commit_ids.get(FOREIGN).cloned();
        let base = previous.as_ref().unwrap_or(&view.head_ids[0]);
        let mut commit = Commit::decode(&*client.get_object(KIND_COMMIT, base).unwrap()).unwrap();
        commit.change_id = vec![0x5a; 16];
        commit.description = format!("save {published}");
        let commit = commit.encode_to_vec();
        let (commit_id, _) = client.put_object(KIND_COMMIT, &commit).unwrap();
        view.head_ids.retain(|id| Some(id) != previous.as_ref());
        view.head_ids.push(commit_id.clone());
        view.wc_commit_ids.insert(FOREIGN.into(), commit_id.clone());
        let view = view.encode_to_vec();
        let (view_id, _) = ids::view_with_id(&view).unwrap();
        operation.view_id = view_id.clone();
        operation.parents = vec![state.heads[0].clone()];
        operation.stores_commit_predecessors = true;
        operation.commit_predecessors = vec![CommitPredecessors {
            commit_id,
            predecessor_ids: previous.into_iter().collect(),
        }];
        let operation = operation.encode_to_vec();
        let (id, _) = ids::operation_with_id(&operation).unwrap();
        client
            .put_operation_with_view(&view, &operation, &id, &view_id)
            .unwrap();
        let updated = client
            .update_op_heads(&state.heads[..1], &id, state.version, FOREIGN)
            .unwrap();
        assert!(updated.ok);
    }
}

/// Land `count` private saves of somebody else. No operation wrote the commit
/// that lands; only the one of the land names it, as what the new one replaced.
fn land_foreign(fx: &ServerFixture, count: usize) {
    let post = |path: &str, body: serde_json::Value| -> serde_json::Value {
        let response = common::http_client()
            .post(common::api_url(&fx.addr, path))
            .json(&body)
            .send()
            .unwrap();
        let status = response.status();
        let text = response.text().unwrap();
        assert!(status.is_success(), "POST {path}: {status} {text}");
        serde_json::from_str(&text).unwrap()
    };
    for landed in 0..count {
        let workspace = format!("/api/workspaces/{FOREIGN}-{landed}/snapshot");
        let change = json!({
            "path": format!("landed-{landed}.txt"),
            "action": "upsert",
            "contentBase64": "bGFuZGVkCg==",
        });
        let save = json!({ "description": format!("land {landed}"), "changes": [change] });
        let saved = post(&workspace, save);
        post(
            "/api/land",
            json!({ "source": saved["commitId"], "targetBookmark": "main" }),
        );
    }
}

/// One save of a daemon that slept while `foreign` operations arrived. Asleep
/// for real: an idle one can look at the heads at any moment, and then the
/// save would find a part of the work done.
fn save_after(
    publish: fn(&ServerFixture, usize),
    foreign: usize,
    rtt_ms: u64,
) -> (Requests, Duration) {
    let fx = ServerFixture::start();
    let (root, _) = clone_workspace(&fx, "mine", "agent-a");
    let mut daemon = DaemonProcess::start_with_env(
        &root,
        &fx.home,
        &[("TANDEM_BENCH_INJECT_RTT_MS", &rtt_ms.to_string())],
    );
    std::fs::write(root.join("mine.txt"), b"first\n").unwrap();
    daemon.wait_for_publish();

    daemon.pause();
    publish(&fx, foreign);
    let before = requests(&fx);
    let started = Instant::now();
    std::fs::write(root.join("mine.txt"), b"second\n").unwrap();
    daemon.resume();
    daemon.wait_for_publish();
    let elapsed = started.elapsed();
    let cost = since(&before, requests(&fx));
    daemon.stop();

    assert_saved(&fx, &root);
    (cost, elapsed)
}

fn assert_saved(fx: &ServerFixture, root: &Path) {
    let args = ["file", "show", "-r", "@", "mine.txt"];
    let shown = fx.run(root, &args);
    common::assert_ok(&shown, "read the saved file");
    assert_eq!(shown.stdout, b"second\n");
    assert!(tree_of(root).contains(&("mine.txt".into(), b"second\n".to_vec())));
}

#[test]
fn a_save_costs_the_same_requests_after_50_and_200_foreign_operations() {
    assert_flat_cost(publish_foreign);
}

#[test]
fn a_save_costs_the_same_requests_after_50_and_200_foreign_lands() {
    assert_flat_cost(land_foreign);
}

fn assert_flat_cost(publish: fn(&ServerFixture, usize)) {
    let [few, many] = [50, 200].map(|foreign| {
        let (cost, elapsed) = save_after(publish, foreign, 20);
        let total: u64 = cost.values().sum();
        println!("{foreign} foreign operations: {total} requests, {elapsed:?}, {cost:?}");
        // One load, one look after the event of the save, and room for one
        // more event. A load that publishes what it resolved takes four.
        assert!(cost["/api/heads"] <= 3, "{cost:?}");
        total
    });
    assert!(few <= 20, "{few} requests after 50 operations");
    assert!(many <= 20, "{many} requests after 200 operations");
}
