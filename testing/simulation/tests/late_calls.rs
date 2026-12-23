//! A server that stops before a bucket call and wakes up after its lease ended.
//!
//! The store checks the lease before each call, but a process can stop between
//! the check and the send. Then one call of the old server arrives late, when
//! another server has the lease. Here every bucket call of a fixed list of
//! requests is that late call once. No such call may change what the new server
//! or a cold start gives, and its client may not get a success.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use axum::Router;
use jj_tandem_repository::HostResources;
use jj_tandem_server::forge::{self, ForgeServer};
use jj_tandem_server::gate::Gate;
use jj_tandem_server::AuthMode;
use jj_tandem_storage::guard::{now, Guard};
use jj_tandem_test_support as support;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::runtime::{Handle, Runtime};
use tower::ServiceExt as _;

/// The cases wait for the disk most of the time.
const LANES: usize = 24;
const LONG: Duration = Duration::from_secs(3600);

/// One forge with a cache of its own and a lease that the test controls.
struct Host {
    _cache: TempDir,
    guard: Guard,
    router: Router,
    runtime: Handle,
}

impl Host {
    fn open(runtime: &Handle, bucket: &TempDir) -> Self {
        let cache = tempfile::tempdir().unwrap();
        let guard = Guard::closed();
        guard.set(Some(now() + LONG));
        let resources = HostResources {
            guard: guard.clone(),
            ..HostResources::new(jj_tandem_repository::Directory::Cache)
        };
        let forge = ForgeServer::new_with_resources(
            cache.path().to_path_buf(),
            bucket.path().to_string_lossy(),
            AuthMode::None,
            resources,
        )
        .unwrap();
        forge.recover_interrupted_catalog_states().unwrap();
        let gate = Gate::new(guard.clone());
        gate.open(forge::router(Arc::new(forge)));
        Self {
            _cache: cache,
            guard,
            router: gate.router(),
            runtime: runtime.clone(),
        }
    }

    fn call(&self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Vec<u8>) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
            .unwrap();
        self.runtime.block_on(async {
            let response = self.router.clone().oneshot(request).await.unwrap();
            let status = response.status();
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            (status, body.to_vec())
        })
    }

    fn json(&self, uri: &str) -> Value {
        let (status, body) = self.call("GET", uri, None);
        assert_eq!(status, 200, "{uri}: {}", String::from_utf8_lossy(&body));
        serde_json::from_slice(&body).unwrap()
    }

    fn repositories(&self) -> BTreeSet<String> {
        let list = self.json("/api/repos");
        let names = list["repos"].as_array().unwrap().iter();
        names.map(|repo| text(&repo["name"])).collect()
    }

    /// The one file of each workspace and of each bookmark.
    fn files(&self, repo: &str) -> BTreeMap<String, String> {
        let list = self.json(&format!("/repos/{repo}/api/workspaces"));
        let workspaces = list["workspaces"].as_array().unwrap().iter();
        let files = workspaces.filter_map(|workspace| {
            let name = text(&workspace["name"]);
            let commit = text(&workspace["commitId"]);
            let uri = format!("/repos/{repo}/api/files/{name}.txt?rev={commit}");
            let (status, bytes) = self.call("GET", &uri, None);
            // The workspace that comes with a new repository has no file.
            (name != "default").then(|| {
                assert_eq!(status, 200, "{uri}");
                (name, String::from_utf8(bytes).unwrap())
            })
        });
        let mut files: BTreeMap<_, _> = files.collect();
        let list = self.json(&format!("/repos/{repo}/api/bookmarks"));
        for bookmark in list["bookmarks"].as_array().unwrap() {
            let name = text(&bookmark["name"]);
            let workspace = name.strip_prefix(MARK).unwrap();
            let commit = text(&bookmark["commitIds"][0]);
            let uri = format!("/repos/{repo}/api/files/{workspace}.txt?rev={commit}");
            let (status, bytes) = self.call("GET", &uri, None);
            assert_eq!(status, 200, "{uri}");
            files.insert(name, String::from_utf8(bytes).unwrap());
        }
        files
    }

    /// Whether the server gave a success.
    fn run(&self, step: &Step) -> bool {
        let (status, answer) = match step {
            Step::Create(repo) => self.call("POST", "/api/repos", Some(json!({"name": repo}))),
            Step::Delete(repo) => {
                let uri = format!("/api/repos/{repo}?purge=true");
                self.call("DELETE", &uri, None)
            }
            Step::Save(repo, workspace, round) => {
                let change = json!({
                    "path": format!("{workspace}.txt"),
                    "action": "upsert",
                    "contentBase64": base64(content(workspace, round).as_bytes()),
                });
                let uri = format!("/repos/{repo}/api/workspaces/{workspace}/snapshot");
                self.call("POST", &uri, Some(json!({"changes": [change]})))
            }
            Step::Mark(repo, workspace) => {
                let uri = format!("/repos/{repo}/api/bookmarks/{MARK}{workspace}");
                let target = json!({"rev": format!("workspace:{workspace}")});
                self.call("POST", &uri, Some(target))
            }
            Step::Compact(repo) => {
                let uri = format!("/repos/{repo}/api/compact");
                self.call("POST", &uri, Some(json!({"gc": true})))
            }
        };
        let answer = String::from_utf8_lossy(&answer);
        assert!(
            status.is_success() || status == 503,
            "{step:?}: {status} {answer}"
        );
        status.is_success()
    }

    fn must(&self, step: &Step, model: &mut Model) {
        assert!(self.run(step), "{step:?}");
        model.apply(step);
    }
}

fn text(value: &Value) -> String {
    value
        .as_str()
        .unwrap_or_else(|| panic!("no text: {value}"))
        .to_string()
}

fn content(workspace: &str, round: &str) -> String {
    format!("{workspace} in round {round}\n").repeat(40)
}

fn base64(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[derive(Debug, Clone, PartialEq)]
enum Step {
    Create(&'static str),
    Delete(&'static str),
    /// The repository, the workspace, and the round that made the content.
    Save(&'static str, String, &'static str),
    /// Point the bookmark of a workspace at its commit. Unlike a save, this is
    /// an operation of the repository.
    Mark(&'static str, String),
    Compact(&'static str),
}

/// The name of a bookmark is this and the name of its workspace.
const MARK: &str = "of-";

/// What the bucket must hold: the content of each workspace of each repository.
#[derive(Clone, Default, PartialEq)]
struct Model(BTreeMap<String, BTreeMap<String, String>>);

impl std::fmt::Debug for Model {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let first_line = |file: &String| file.lines().next().map(str::to_string);
        let repos = self.0.iter().map(|(repo, files)| {
            let files: Vec<_> = files.values().map(first_line).collect();
            (repo, files)
        });
        formatter.debug_map().entries(repos).finish()
    }
}

impl Model {
    fn apply(&mut self, step: &Step) {
        match step {
            Step::Create(repo) => {
                self.0.insert(repo.to_string(), BTreeMap::new());
            }
            Step::Delete(repo) => {
                self.0.remove(*repo);
            }
            Step::Save(repo, workspace, round) => {
                let files = self.0.get_mut(*repo).unwrap();
                files.insert(workspace.clone(), content(workspace, round));
            }
            Step::Mark(repo, workspace) => {
                let files = self.0.get_mut(*repo).unwrap();
                files.insert(format!("{MARK}{workspace}"), files[workspace].clone());
            }
            Step::Compact(_) => {}
        }
    }

    /// Read everything back.
    fn seen_by(host: &Host) -> Self {
        let repositories = host.repositories().into_iter();
        Self(
            repositories
                .map(|repo| (repo.clone(), host.files(&repo)))
                .collect(),
        )
    }
}

/// The requests of the old server. They make each kind of bucket call.
fn old_steps() -> [Step; 18] {
    let save = |repo, workspace: &str| Step::Save(repo, workspace.to_string(), "old");
    let mark = |workspace: &str| Step::Mark("kept", workspace.to_string());
    [
        save("kept", "a1"),
        mark("a1"),
        Step::Compact("kept"),
        save("kept", "a2"),
        mark("a2"),
        save("kept", "a1"),
        mark("a1"),
        Step::Compact("kept"),
        // It deletes the files that the one before it replaced.
        Step::Compact("kept"),
        Step::Create("fresh"),
        save("fresh", "a3"),
        Step::Delete("again"),
        Step::Create("again"),
        save("again", "a4"),
        save("kept", "first"),
        Step::Delete("fresh"),
        Step::Create("fresh"),
        save("fresh", "a5"),
    ]
}

/// How much the new server does before the late call arrives.
#[derive(Debug, Clone, Copy)]
enum NewServer {
    /// It has read everything, so all its state is in memory.
    OnlyRead,
    /// It has changed everything that the old server knew.
    Writes,
}

fn setup(host: &Host) -> Model {
    let mut model = Model::default();
    for repo in ["kept", "again"] {
        host.must(&Step::Create(repo), &mut model);
        host.must(&Step::Save(repo, "first".into(), "setup"), &mut model);
    }
    // So the first run of the old server is small, and its second one replaces it.
    host.must(&Step::Compact("kept"), &mut model);
    model
}

fn count_calls(runtime: &Handle) -> Vec<String> {
    let bucket = tempfile::tempdir().unwrap();
    let old = Host::open(runtime, &bucket);
    let mut model = setup(&old);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&calls);
    old.guard.pause_before_calls(move |operation, key| {
        seen.lock().unwrap().push(format!("{operation} {key}"));
    });
    for step in &old_steps() {
        old.must(step, &mut model);
    }
    let calls = calls.lock().unwrap().clone();
    assert_eq!(Model::seen_by(&old), model);
    calls
}

/// Stop the old server before call `number`, and let that call arrive late.
fn one_late_call(runtime: &Handle, number: usize, new_server: NewServer) {
    let bucket = tempfile::tempdir().unwrap();
    let old = Host::open(runtime, &bucket);
    let mut model = setup(&old);

    let steps = old_steps();
    let (stopped, has_stopped) = mpsc::channel();
    let (wake, wakes) = mpsc::channel::<()>();
    let wakes = Mutex::new(wakes);
    let count = AtomicUsize::new(0);
    old.guard.pause_before_calls(move |operation, key| {
        if count.fetch_add(1, SeqCst) == number {
            stopped.send(format!("{operation} {key}")).unwrap();
            // The other side only ends, so a failed test does not hang.
            let _ = wakes.lock().unwrap().recv();
        }
    });
    let done = Arc::new(Mutex::new(Vec::new()));
    std::thread::scope(|scope| {
        let client = scope.spawn(|| {
            for step in &steps {
                if !old.run(step) {
                    return;
                }
                done.lock().unwrap().push(step.clone());
            }
        });
        let call = loop {
            match has_stopped.recv_timeout(Duration::from_millis(100)) {
                Ok(call) => break call,
                Err(_) => assert!(!client.is_finished(), "call {number} did not come"),
            }
        };
        let context = format!("late call {number} ({call}), {new_server:?}");
        // The lease ends, and the clients come to the new server.
        old.guard.set(None);
        let acknowledged = done.lock().unwrap().clone();
        for step in &acknowledged {
            model.apply(step);
        }
        let mut with_open_step = model.clone();
        let open_step = steps.get(acknowledged.len());
        if let Some(step) = open_step {
            with_open_step.apply(step);
        }
        let new = Host::open(runtime, &bucket);
        let seen = Model::seen_by(&new);
        assert!(
            seen == model || seen == with_open_step,
            "{context}: a client got {acknowledged:?}, the new server has {seen:?}"
        );
        model = seen;
        if let NewServer::Writes = new_server {
            write_all(&new, "new", open_step, &mut model);
        }

        drop(wake);
        client.join().unwrap();
        assert_eq!(
            *done.lock().unwrap(),
            acknowledged,
            "{context}: late success"
        );
        assert_eq!(old.call("GET", "/api/repos", None).0, 503, "{context}");

        // The late call may still finish the request that was open. Nobody got
        // an answer for it. The new server can see it now or at a later write.
        // All other changes would be damage.
        let late = open_step.filter(|_| matches!(new_server, NewServer::OnlyRead));
        check_new_server(&new, &mut model, late, &context);
        write_all(&new, "last", open_step, &mut model);
        assert_eq!(Model::seen_by(&new), model, "{context}: new server");
        new.guard.set(None);
        let cold = Host::open(runtime, &bucket);
        assert_eq!(Model::seen_by(&cold), model, "{context}: cold start");
    });
}

/// Compare a cold start and the new server with the model. `late` may be done.
fn check_new_server(new: &Host, model: &mut Model, late: Option<&Step>, context: &str) {
    let seen = Model::seen_by(new);
    if seen != *model {
        let mut finished = model.clone();
        let step = late.unwrap_or_else(|| panic!("{context}: {seen:?} is not {model:?}"));
        finished.apply(step);
        assert_eq!(seen, finished, "{context}");
        *model = finished;
    }
}

/// Save to every workspace, replace one repository, and compact another. A
/// client also sends the request again that got no answer.
fn write_all(host: &Host, round: &'static str, open_step: Option<&Step>, model: &mut Model) {
    if model.0.contains_key("again") {
        host.must(&Step::Delete("again"), model);
    }
    for repo in ["again", "fresh", "kept"] {
        if !model.0.contains_key(repo) {
            host.must(&Step::Create(repo), model);
        }
        let mut workspaces: BTreeSet<_> = model.0[repo].keys().cloned().collect();
        workspaces.retain(|name| !name.starts_with(MARK));
        workspaces.insert("mine".to_string());
        match open_step {
            Some(Step::Save(of, workspace, _)) if *of == repo => {
                workspaces.insert(workspace.clone());
            }
            _ => {}
        }
        for workspace in workspaces {
            host.must(&Step::Save(repo, workspace, round), model);
        }
    }
    host.must(&Step::Mark("kept", "first".into()), model);
    if let Some(step @ Step::Mark(..)) = open_step {
        host.must(step, model);
    }
    host.must(&Step::Compact("kept"), model);
}

#[test]
fn no_late_call_of_an_old_server_changes_what_a_client_was_promised() {
    support::isolate_process_environment();
    let runtime = Runtime::new().unwrap();
    let calls = count_calls(runtime.handle());
    // A late read cannot change the bucket, so one new server is enough for it.
    let is_read = |call: &String| call.starts_with("get") || call.starts_with("list");
    let mut cases = Vec::new();
    for (number, call) in calls.iter().enumerate() {
        cases.push((number, NewServer::Writes));
        if !is_read(call) {
            cases.push((number, NewServer::OnlyRead));
        }
    }
    let deletes = [
        "delete_all wal/",
        "delete runs/",
        "delete jj-index/",
        "delete_all repos/",
    ];
    for delete in deletes {
        assert!(
            calls.iter().any(|call| call.starts_with(delete)),
            "{delete}"
        );
    }
    println!("{} calls, {} cases", calls.len(), cases.len());
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..LANES {
            scope.spawn(|| {
                while let Some(&(number, new_server)) = cases.get(next.fetch_add(1, SeqCst)) {
                    one_late_call(runtime.handle(), number, new_server);
                }
            });
        }
    });
}
