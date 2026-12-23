//! What an operator and their tools see: `/healthz`, `/readyz`, `/metrics`.
//!
//! `/healthz` and `/readyz` answer anybody, because a container platform
//! probes without an identity, and neither answer names anything private.
//! `/metrics` names repositories. On the main listener it needs forge admin
//! authority. A scraper without an identity uses the optional monitoring
//! listener, which the operator must turn on.

use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::anyhow;
use axum::extract::{MatchedPath, Request, State};
use axum::http::{header, Method, StatusCode};
use axum::middleware::{from_fn, from_fn_with_state, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use jj_tandem_protocol::wire;
use jj_tandem_repository::{HostResources, Repository};
use jj_tandem_storage::guard::Guard;
use jj_tandem_storage::metrics::{HostSample, Metrics, CONTENT_TYPE};
use jj_tandem_storage::AccessFailure;
use tokio::sync::{oneshot, watch, Mutex, Semaphore};

use crate::auth::{self, AuthMode};
use crate::forge::{self, ForgeServer};
use crate::readiness::{readiness, HostStatus, Readiness, Role, PROBE_INTERVAL};
use crate::Server;

/// How long one probe may take. It is shorter than [`PROBE_INTERVAL`], so a slow
/// probe never delays the next one.
const PROBE_DEADLINE: Duration = Duration::from_secs(10);

/// Threads that may wait on the bucket at one time: the current probe, and one
/// that a call without an answer still holds.
const MAX_PROBE_THREADS: usize = 2;

/// How long one repair may start new repositories. It ends before the next probe.
const REPAIR_TIME: Duration = Duration::from_secs(10);

/// What this process serves: a forge, or one repository.
#[derive(Clone)]
pub(crate) enum Host {
    Forge(Arc<ForgeServer>),
    Single(Arc<Server>),
}

impl Host {
    pub(crate) fn metrics(&self) -> &Metrics {
        match self {
            Self::Forge(forge) => forge.metrics(),
            Self::Single(server) => server.repository.metrics(),
        }
    }

    fn prune_writer_claims(&self) {
        match self {
            Self::Forge(forge) => forge.prune_gates(),
            Self::Single(server) => {
                server.writer_roles.prune();
            }
        }
    }

    /// Woken when a repository wants a compaction before the timer starts one.
    pub(crate) fn compaction_due(&self) -> Arc<tokio::sync::Notify> {
        match self {
            Self::Forge(forge) => forge.compaction_due(),
            Self::Single(server) => server.repository.compaction_due(),
        }
    }

    fn sample(&self, ready: bool) -> HostSample {
        match self {
            Self::Forge(forge) => forge.sample(ready),
            Self::Single(server) => server.sample(ready),
        }
    }

    fn check_bucket(&self) -> Result<(), AccessFailure> {
        match self {
            Self::Forge(forge) => forge.check_bucket_access(),
            Self::Single(server) => server.repository.check_bucket_access(),
        }
    }

    fn open_repositories(&self) -> Vec<(String, Arc<Repository>)> {
        match self {
            Self::Forge(forge) => forge.open_repositories(),
            Self::Single(server) => {
                vec![(crate::SINGLE_REPOSITORY.into(), server.repository.clone())]
            }
        }
    }

    /// The names of the open repositories that take no writes.
    fn repositories_behind(&self) -> Vec<String> {
        let mut open = self.open_repositories();
        open.retain(|(_, repository)| repository.lag().is_some());
        open.into_iter().map(|(name, _)| name).collect()
    }

    fn catch_up(&self, name: &str) -> anyhow::Result<()> {
        match self {
            Self::Forge(forge) => forge.catch_up(name),
            Self::Single(server) => server.repository.catch_up(),
        }
    }
}

/// The monitoring side of one process, also before it has a host.
#[derive(Clone)]
pub(crate) struct Ops {
    /// Empty while another server is the active one.
    host: Arc<OnceLock<Host>>,
    guard: Guard,
    metrics: Metrics,
    auth_mode: AuthMode,
    status: watch::Sender<HostStatus>,
    probe_threads: Arc<Semaphore>,
    /// Held by the running repair, with the repository that it tried last.
    repair: Arc<Mutex<String>>,
}

impl Ops {
    pub(crate) fn new(resources: &HostResources, auth_mode: AuthMode) -> Self {
        Self {
            host: Arc::default(),
            guard: resources.guard.clone(),
            metrics: resources.metrics.clone(),
            auth_mode,
            status: watch::Sender::new(HostStatus::starting(Role::Standby)),
            probe_threads: Arc::new(Semaphore::new(MAX_PROBE_THREADS)),
            repair: Arc::default(),
        }
    }

    /// This server has the lease and opens its host.
    pub(crate) fn opening(&self) {
        self.set_role(Role::Opening);
    }

    /// This server is the active one, with this host.
    pub(crate) fn open(&self, host: Host) {
        assert!(self.host.set(host).is_ok(), "a process opens one host");
        self.set_role(Role::Active);
    }

    /// This server lost the lease. Another one can be the active one.
    pub(crate) fn fence(&self) {
        self.set_role(Role::Fenced);
    }

    fn host(&self) -> &Host {
        self.host.get().expect("this server is active")
    }

    /// The role of this server, for its operator.
    pub(crate) fn role(&self) -> Role {
        self.readiness().role
    }

    fn set_role(&self, role: Role) {
        self.status.send_modify(|status| status.role = role);
    }

    fn readiness(&self) -> Readiness {
        let mut status = *self.status.borrow();
        // The deadline can pass before anybody had the time to notice it.
        if matches!(status.role, Role::Opening | Role::Active) && !self.guard.is_open() {
            status.role = Role::Fenced;
        }
        readiness(&status, Instant::now())
    }

    /// The main listener: `api` plus the monitoring endpoints, with every
    /// request counted.
    pub(crate) fn router(&self, api: Router) -> Router {
        self.probes()
            .merge(
                Router::new()
                    .route("/metrics", get(metrics))
                    .route_layer(from_fn_with_state(self.clone(), require_metrics_reader))
                    .with_state(self.clone()),
            )
            .route_layer(from_fn(tag_route))
            .fallback_service(api)
            .layer(from_fn_with_state(self.metrics.clone(), record_request))
    }

    /// The monitoring listener: only the endpoints, for anybody who can
    /// connect. Its requests are not counted as traffic.
    pub(crate) fn open_router(&self) -> Router {
        self.probes().merge(
            Router::new()
                .route("/metrics", get(metrics))
                .with_state(self.clone()),
        )
    }

    /// Free only if no repair runs.
    pub(crate) fn repair(&self) -> Arc<Mutex<String>> {
        Arc::clone(&self.repair)
    }

    fn probes(&self) -> Router {
        Router::new()
            .route("/healthz", get(health))
            .route("/readyz", get(ready))
            .with_state(self.clone())
    }

    /// Probe the bucket of the host until the process ends.
    pub(crate) async fn watch_bucket(self) {
        let mut interval = tokio::time::interval(PROBE_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            for (_, repository) in self.host().open_repositories() {
                repository.report_slow_step();
            }
            self.host().prune_writer_claims();
            self.probe_bucket().await;
            if self.status.borrow().last_failure.is_none() {
                self.repair_repositories();
            }
        }
    }

    async fn probe_bucket(&self) {
        let host = self.host().clone();
        self.probe(PROBE_DEADLINE, move || host.check_bucket())
            .await;
    }

    /// Bring the repositories that are behind the bucket back in step. It says
    /// nothing about the host, so nobody waits for it: a repository that hangs
    /// keeps only this work from the others, and their next publish does it too.
    fn repair_repositories(&self) -> Option<JoinHandle<usize>> {
        let behind = self.host().repositories_behind();
        if behind.is_empty() {
            return None;
        }
        let Ok(mut last_tried) = Arc::clone(&self.repair).try_lock_owned() else {
            tracing::warn!(
                repositories = behind.len(),
                "an earlier repair still waits for the bucket"
            );
            return None;
        };
        std::thread::Builder::new()
            .name("repository-repair".into())
            .spawn({
                let host = self.host().clone();
                move || repair_until(&host, Instant::now() + REPAIR_TIME, &mut last_tried, behind)
            })
            .inspect_err(|error| tracing::error!(%error, "cannot start the repair thread"))
            .ok()
    }

    async fn probe(
        &self,
        deadline: Duration,
        check: impl FnOnce() -> Result<(), AccessFailure> + Send + 'static,
    ) {
        let started = Instant::now();
        let result = on_own_thread(&self.probe_threads, deadline, check).await;
        let was_ready = self.readiness().ready;
        match result {
            Ok(()) => {
                self.status
                    .send_modify(|status| *status = status.with_success(started));
                if !was_ready {
                    tracing::info!("bucket probe succeeded; host is ready");
                }
            }
            Err(AccessFailure { reason, error }) => {
                self.status
                    .send_modify(|status| *status = status.with_failure(reason));
                tracing::warn!(
                    reason,
                    error = format!("{error:#}"),
                    still_ready = was_ready,
                    "bucket probe failed"
                );
            }
        }
    }
}

/// Try each repository once, but start no more of them after `deadline`. The next
/// call continues after `last_tried`, so that slow ones do not shut out the
/// others. Returns how many had no turn.
fn repair_until(
    host: &Host,
    deadline: Instant,
    last_tried: &mut String,
    mut behind: Vec<String>,
) -> usize {
    behind.sort_by_key(|name| (*name <= *last_tried, name.clone()));
    let mut waiting = behind.iter();
    while Instant::now() < deadline {
        let Some(repository) = waiting.next() else {
            break;
        };
        last_tried.clone_from(repository);
        if let Err(error) = host.catch_up(repository) {
            tracing::error!(
                %repository,
                error = format!("{error:#}"),
                "this repository takes no writes; reads and other repositories continue"
            );
        }
    }
    waiting.len()
}

/// Run a blocking bucket check, and stop waiting for it at the deadline.
///
/// It is a thread and not `spawn_blocking`, because the runtime waits for its
/// blocking tasks when the process stops.
async fn on_own_thread(
    threads: &Arc<Semaphore>,
    deadline: Duration,
    check: impl FnOnce() -> Result<(), AccessFailure> + Send + 'static,
) -> Result<(), AccessFailure> {
    let no_answer = |error| AccessFailure {
        reason: "bucket_probe_timeout",
        error,
    };
    let broken = |error| AccessFailure {
        reason: "bucket_probe_broken",
        error,
    };
    let thread = Arc::clone(threads)
        .try_acquire_owned()
        .map_err(|_| no_answer(anyhow!("earlier probes still wait for the bucket")))?;
    let (answer, answered) = oneshot::channel();
    std::thread::Builder::new()
        .name("bucket-probe".into())
        .spawn(move || {
            let result = check();
            drop(thread);
            let _ = answer.send(result);
        })
        .map_err(|error| broken(anyhow!("start the probe thread: {error}")))?;
    match tokio::time::timeout(deadline, answered).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => Err(broken(anyhow!("the probe panicked"))),
        Err(_) => Err(no_answer(anyhow!("no answer in {deadline:?}"))),
    }
}

pub(crate) async fn health() -> &'static str {
    "ok\n"
}

async fn ready(State(ops): State<Ops>) -> Response {
    let answer = ops.readiness();
    let status = if answer.ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, [(header::CACHE_CONTROL, "no-store")], Json(answer)).into_response()
}

async fn metrics(State(ops): State<Ops>) -> Response {
    let ready = ops.readiness().ready;
    let host = ops.host.get();
    let page = ops.metrics.render(HostSample {
        lease_left: ops.guard.time_left(),
        ..host.map(|host| host.sample(ready)).unwrap_or_default()
    });
    ([(header::CONTENT_TYPE, CONTENT_TYPE)], page).into_response()
}

async fn require_metrics_reader(State(ops): State<Ops>, request: Request, next: Next) -> Response {
    let peer = auth::peer_addr(request.extensions());
    let refusal =
        match auth::authenticate_request(&ops.auth_mode, peer, request.headers(), None).await {
            Ok(context) if forge::is_admin(&context, None) => return next.run(request).await,
            Ok(_) => (
                StatusCode::FORBIDDEN,
                "metrics name repositories; admin authority on every repository is required"
                    .to_string(),
            ),
            Err(refusal) => refusal,
        };
    let (status, error) = refusal;
    (status, Json(wire::ErrorBody { error })).into_response()
}

/// The template that answered a request, such as `/api/ops/{id}`.
#[derive(Clone)]
struct Route(MatchedPath);

/// Leave the route template on the response for [`record_request`].
///
/// Only the router that matched knows the template. A forge sends a repository
/// request to a second router, so the template must travel with the response.
pub(crate) async fn tag_route(route: MatchedPath, request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response.extensions_mut().insert(Route(route));
    response
}

async fn record_request(State(metrics): State<Metrics>, request: Request, next: Next) -> Response {
    let method = method_label(request.method());
    let started = Instant::now();
    let response = next.run(request).await;
    let route = response
        .extensions()
        .get::<Route>()
        .map_or("unmatched", |route| route.0.as_str());
    metrics.http_request(route, method, response.status().as_u16(), started.elapsed());
    response
}

/// A client can send any word as a method, and a label must be bounded.
fn method_label(method: &Method) -> &'static str {
    match *method {
        Method::GET => "GET",
        Method::HEAD => "HEAD",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::DELETE => "DELETE",
        Method::PATCH => "PATCH",
        Method::OPTIONS => "OPTIONS",
        _ => "other",
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::net::SocketAddr;
    use std::path::Path;
    use std::pin::Pin;

    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use jj_tandem_protocol::forge::{ForgeGrant, ForgeRole};
    use tower::ServiceExt as _;

    use super::*;
    use crate::readiness::READY_FOR;
    use crate::tailscale::{PeerResolver, TailscalePeer, DEFAULT_CAP_KEY};
    use jj_tandem_repository::Lag;
    use jj_tandem_storage::metrics::RepositoriesBehind;

    struct Harness {
        dir: tempfile::TempDir,
        ops: Ops,
        router: Router,
    }

    fn ops_of(host: Host, auth_mode: AuthMode) -> Ops {
        let resources = HostResources {
            metrics: host.metrics().clone(),
            ..HostResources::new(jj_tandem_repository::Directory::Cache)
        };
        let ops = Ops::new(&resources, auth_mode);
        ops.open(host);
        ops
    }

    fn forge_harness(auth_mode: AuthMode) -> Harness {
        let dir = tempfile::tempdir().unwrap();
        let bucket = dir.path().join("bucket").to_string_lossy().into_owned();
        let forge = Arc::new(
            ForgeServer::new(dir.path().join("cache"), bucket, auth_mode.clone()).unwrap(),
        );
        let ops = ops_of(Host::Forge(Arc::clone(&forge)), auth_mode);
        let router = ops.router(forge::router(forge));
        Harness { dir, ops, router }
    }

    #[tokio::test]
    async fn a_server_that_opens_its_host_says_so() {
        let resources = HostResources {
            guard: Guard::closed(),
            ..HostResources::new(jj_tandem_repository::Directory::Cache)
        };
        let ops = Ops::new(&resources, AuthMode::None);
        assert_eq!(ops.role(), Role::Standby);
        let later = jj_tandem_storage::guard::now() + Duration::from_secs(60);
        resources.guard.set(Some(later));
        ops.opening();
        assert_eq!(ops.role(), Role::Opening);
        resources.guard.set(None);
        assert_eq!(ops.role(), Role::Fenced);
        let page = get(&ops.open_router(), "/metrics").await.1;
        assert_line(&page, "tandem_lease_seconds_left 0.0");
    }

    fn single_harness() -> Harness {
        let dir = tempfile::tempdir().unwrap();
        let server = Arc::new(Server::new(dir.path().join("repo"), None, AuthMode::None).unwrap());
        let ops = ops_of(Host::Single(Arc::clone(&server)), AuthMode::None);
        let router = ops.router(crate::router(server));
        Harness { dir, ops, router }
    }

    async fn send(router: &Router, request: Request) -> (StatusCode, String) {
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    fn request(method: &str, uri: &str, headers: &[(&str, &str)], body: &str) -> Request {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json");
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        builder.body(Body::from(body.to_string())).unwrap()
    }

    async fn get(router: &Router, uri: &str) -> (StatusCode, String) {
        send(router, request("GET", uri, &[], "")).await
    }

    #[track_caller]
    fn assert_line(page: &str, line: &str) {
        assert!(
            page.lines().any(|actual| actual == line),
            "missing `{line}` in:\n{page}"
        );
    }

    #[tokio::test]
    async fn readiness_follows_the_bucket_and_liveness_does_not() {
        for harness in [forge_harness(AuthMode::None), single_harness()] {
            let (status, body) = get(&harness.router, "/readyz").await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert!(body.contains("bucket_probe_pending"), "{body}");

            harness.ops.probe_bucket().await;
            let (status, body) = get(&harness.router, "/readyz").await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body, r#"{"ready":true,"role":"active","reasons":[]}"#);
            assert_line(&get(&harness.router, "/metrics").await.1, "tandem_ready 1");

            break_bucket(harness.dir.path());
            harness.ops.probe_bucket().await;
            // One failed probe is not enough. The success must also expire.
            assert_eq!(get(&harness.router, "/readyz").await.0, StatusCode::OK);
            harness.ops.expire_last_success();
            for router in [&harness.router, &harness.ops.open_router()] {
                let (status, body) = get(router, "/readyz").await;
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
                assert!(
                    body.contains(r#""reasons":["bucket_write_failed"]"#),
                    "{body}"
                );
                assert_eq!(
                    get(router, "/healthz").await,
                    (StatusCode::OK, "ok\n".into())
                );
                assert_line(&get(router, "/metrics").await.1, "tandem_ready 0");
            }
        }
    }

    /// The index goes away between two publishes, so the host cannot know what
    /// the bucket holds.
    #[tokio::test]
    async fn a_blocked_repository_refuses_its_own_writes_only() {
        for (harness, api, index) in [
            (
                forge_harness(AuthMode::None),
                "/repos/app/api",
                "index/heads.json",
            ),
            (
                single_harness(),
                "/api",
                "repo/.jj/repo/tandem/bucket/index/heads.json",
            ),
        ] {
            let router = &harness.router;
            match harness.ops.host() {
                Host::Forge(_) => {
                    for name in ["app", "other"] {
                        let body = format!(r#"{{"name":"{name}"}}"#);
                        let create = request("POST", "/api/repos", &[], &body);
                        assert_eq!(send(router, create).await.0, StatusCode::CREATED);
                    }
                }
                Host::Single(server) => server.durably_initialize().unwrap(),
            }
            let save = |api: &str| {
                let body = r#"{"changes":[{"path":"a","action":"upsert","contentBase64":"YQ=="}]}"#;
                let uri = format!("{api}/workspaces/w/snapshot");
                send(router, request("POST", &uri, &[], body))
            };
            assert_eq!(save(api).await.0, StatusCode::OK);
            let land = || {
                let body = r#"{"source":"workspace:w","targetBookmark":"main"}"#;
                send(router, request("POST", &format!("{api}/land"), &[], body))
            };
            harness.ops.probe_bucket().await;
            harness.ops.expire_last_success();
            harness.ops.probe_bucket().await;
            assert_eq!(get(router, "/readyz").await.0, StatusCode::OK);

            let index = match harness.ops.host() {
                Host::Forge(_) => harness.repository_dir("app").join(index),
                Host::Single(_) => harness.dir.path().join(index),
            };
            let hidden = index.with_extension("hidden");
            std::fs::rename(&index, &hidden).unwrap();
            assert_ne!(land().await.0, StatusCode::OK);
            let (status, body) = land().await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
            assert!(body.contains("the bucket has lost its index"), "{body}");
            assert_eq!(get(router, &format!("{api}/heads")).await.0, StatusCode::OK);
            if matches!(harness.ops.host(), Host::Forge(_)) {
                assert_eq!(save("/repos/other/api").await.0, StatusCode::OK);
            }

            // The repair cannot help yet. The host stays in service.
            assert_eq!(harness.repair(), Some(0));
            harness.ops.expire_last_success();
            harness.ops.probe_bucket().await;
            assert_eq!(get(router, "/readyz").await.0, StatusCode::OK);
            let blocked = |count| {
                let line = format!("tandem_repositories_behind{{state=\"blocked\"}} {count}");
                async move { assert_line(&get(router, "/metrics").await.1, &line) }
            };
            blocked(1).await;

            std::fs::rename(&hidden, &index).unwrap();
            assert_eq!(harness.repair(), Some(0));
            blocked(0).await;
            assert_eq!(harness.repair(), None);
            let (status, body) = land().await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
    }

    impl Harness {
        /// The directory in the bucket of the only repository with this name.
        fn repository_dir(&self, name: &str) -> std::path::PathBuf {
            let start = format!("{name}@");
            let mut dirs = std::fs::read_dir(self.dir.path().join("bucket/repos")).unwrap();
            let found = dirs.find_map(|dir| {
                let dir = dir.unwrap();
                let name = dir.file_name().into_string().unwrap();
                name.starts_with(&start).then(|| dir.path())
            });
            found.unwrap()
        }

        /// Run one repair, and return how many repositories had no turn.
        fn repair(&self) -> Option<usize> {
            let repair = self.ops.repair_repositories()?;
            Some(repair.join().unwrap())
        }
    }

    #[tokio::test]
    async fn a_repair_gives_each_repository_its_turn_and_has_an_end() {
        let harness = forge_harness(AuthMode::None);
        for name in ["a", "b", "c"] {
            let body = format!(r#"{{"name":"{name}"}}"#);
            let create = request("POST", "/api/repos", &[], &body);
            assert_eq!(send(&harness.router, create).await.0, StatusCode::CREATED);
        }
        // Not in the first loop: a create closes the idle repositories.
        for name in ["a", "b", "c"] {
            let post = |path: &str, body: &str| {
                let uri = format!("/repos/{name}/api/{path}");
                send(&harness.router, request("POST", &uri, &[], body))
            };
            let save = r#"{"changes":[{"path":"a","action":"upsert","contentBase64":"YQ=="}]}"#;
            let saved = post("workspaces/w/snapshot", save).await;
            assert_eq!(saved.0, StatusCode::OK);
            let index = harness.repository_dir(name).join("index/heads.json");
            std::fs::remove_file(index).unwrap();
            let land = r#"{"source":"workspace:w","targetBookmark":"main"}"#;
            assert_ne!(post("land", land).await.0, StatusCode::OK);
        }
        let host = harness.ops.host();
        let [a, b, c] = ["a", "b", "c"].map(String::from);
        let mut behind = host.repositories_behind();
        behind.sort();
        assert_eq!(behind, [a.clone(), b.clone(), c.clone()]);
        behind.reverse();

        // No time: nobody has a turn, and the place is kept.
        let mut last_tried = a.clone();
        let no_turn = repair_until(host, Instant::now(), &mut last_tried, behind.clone());
        assert_eq!((no_turn, &last_tried), (3, &a));
        // The turn goes round, and one that fails does not end it.
        for (after, last) in [(&a, &a), (&b, &b), (&c, &c), (&String::new(), &c)] {
            let mut last_tried = after.clone();
            let deadline = Instant::now() + REPAIR_TIME;
            let no_turn = repair_until(host, deadline, &mut last_tried, behind.clone());
            assert_eq!((no_turn, &last_tried), (0, last));
        }

        let running = Arc::clone(&harness.ops.repair).try_lock_owned().unwrap();
        assert_eq!(harness.repair(), None, "one repair at a time");
        drop(running);
        assert_eq!(harness.repair(), Some(0));
        assert_eq!(*harness.ops.repair.try_lock().unwrap(), c);
    }

    impl Ops {
        fn expire_last_success(&self) {
            self.status.send_modify(|status| {
                status.last_success = status.last_success.map(|at| at - READY_FOR);
            });
        }
    }

    #[tokio::test]
    async fn the_watch_probes_the_bucket() {
        let harness = single_harness();
        let mut status = harness.ops.status.subscribe();
        let watch = tokio::spawn(harness.ops.clone().watch_bucket());
        let probed = status.wait_for(|status| status.last_success.is_some());
        tokio::time::timeout(PROBE_DEADLINE, probed)
            .await
            .expect("no probe")
            .unwrap();
        watch.abort();
    }

    #[test]
    fn each_lag_is_counted_in_its_own_state() {
        let mut counts = RepositoriesBehind::default();
        let lags = [Lag::Behind, Lag::Blocked, Lag::Poisoned];
        for (index, lag) in lags.into_iter().enumerate() {
            for _ in 0..=index {
                crate::count_lag(&mut counts, Some(lag));
            }
        }
        crate::count_lag(&mut counts, None);
        let expected = RepositoriesBehind {
            behind: 1,
            blocked: 2,
            poisoned: 3,
        };
        assert_eq!(counts, expected);
    }

    #[tokio::test]
    async fn a_probe_without_an_answer_neither_blocks_the_next_ones_nor_piles_up() {
        let ops = single_harness().ops;
        let reason = || ops.status.borrow().last_failure;
        // Each hung check waits for this sender to drop.
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let gate = Arc::new(std::sync::Mutex::new(gate));
        let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hang = || {
            let (gate, started) = (Arc::clone(&gate), Arc::clone(&started));
            move || {
                started.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = gate.lock().unwrap().recv();
                Ok(())
            }
        };
        ops.probe(Duration::ZERO, hang()).await;
        assert_eq!(reason(), Some("bucket_probe_timeout"));

        ops.probe(PROBE_DEADLINE, || Ok(())).await;
        assert_eq!(reason(), None);
        assert!(readiness(&ops.status.borrow(), Instant::now()).ready);

        ops.probe(Duration::ZERO, hang()).await;
        assert_eq!(ops.probe_threads.available_permits(), 0);
        ops.probe(PROBE_DEADLINE, || panic!("a third thread started"))
            .await;
        assert_eq!(reason(), Some("bucket_probe_timeout"));

        // The bucket answers again: both threads end, and probes run again.
        drop(release);
        let all = tokio::time::timeout(
            PROBE_DEADLINE,
            ops.probe_threads.acquire_many(MAX_PROBE_THREADS as u32),
        );
        drop(all.await.expect("the hung probes end").unwrap());
        assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 2);
        ops.probe(PROBE_DEADLINE, || Ok(())).await;
        assert_eq!(reason(), None);
    }

    #[tokio::test]
    async fn a_success_counts_from_the_start_of_its_probe() {
        let ops = single_harness().ops;
        let (sender, during) = std::sync::mpsc::channel();
        ops.probe(PROBE_DEADLINE, move || {
            sender.send(Instant::now()).unwrap();
            Ok(())
        })
        .await;
        assert!(ops.status.borrow().last_success.unwrap() <= during.recv().unwrap());
    }

    #[tokio::test]
    async fn a_probe_that_panics_is_a_failure() {
        let ops = single_harness().ops;
        ops.probe(PROBE_DEADLINE, || panic!("expected by the test"))
            .await;
        assert_eq!(
            ops.status.borrow().last_failure,
            Some("bucket_probe_broken")
        );
    }

    /// Put a directory where the probe object is, so that no user, not even
    /// root, can read or replace it.
    fn break_bucket(root: &Path) {
        let single = root.join("repo/.jj/repo/tandem/bucket");
        let bucket = if single.exists() {
            single
        } else {
            root.join("bucket")
        };
        let probe = bucket.join("_tandem/ready");
        std::fs::remove_file(&probe).unwrap();
        std::fs::create_dir(&probe).unwrap();
    }

    #[test]
    fn standard_methods_keep_their_name() {
        for name in ["GET", "HEAD", "POST", "PUT", "DELETE", "PATCH", "OPTIONS"] {
            assert_eq!(method_label(&name.parse().unwrap()), name);
        }
        assert_eq!(method_label(&"BREW".parse().unwrap()), "other");
    }

    #[tokio::test]
    async fn requests_are_counted_by_template_and_never_by_path() {
        let harness = forge_harness(AuthMode::None);
        let router = &harness.router;
        let create = request("POST", "/api/repos", &[], r#"{"name":"private-app"}"#);
        assert_eq!(send(router, create).await.0, StatusCode::CREATED);
        let heads = "/repos/private-app/api/heads";
        assert_eq!(get(router, heads).await.0, StatusCode::OK);
        let secret = "/repos/private-app/api/files/secret-path.txt";
        assert_ne!(get(router, secret).await.0, StatusCode::OK);
        let readonly = request("POST", heads, &[("x-tandem-as", "readonly")], "{}");
        assert_eq!(send(router, readonly).await.0, StatusCode::FORBIDDEN);
        assert_eq!(get(router, "/nowhere").await.0, StatusCode::NOT_FOUND);
        let odd = request("BREW", "/nowhere", &[], "");
        assert_eq!(send(router, odd).await.0, StatusCode::NOT_FOUND);

        let (status, page) = get(router, "/metrics").await;
        assert_eq!(status, StatusCode::OK);
        for (route, method, status) in [
            ("/api/repos", "POST", 201),
            ("/api/heads", "GET", 200),
            // A refusal by the authority check has a route as well.
            ("/api/heads", "POST", 403),
            ("unmatched", "GET", 404),
            ("unmatched", "other", 404),
        ] {
            assert_line(
                &page,
                &format!(
                    "tandem_http_requests_total\
                     {{route=\"{route}\",method=\"{method}\",status=\"{status}\"}} 1"
                ),
            );
        }
        assert!(page.contains("route=\"/api/files/{*path}\""), "{page}");
        assert!(!page.contains("secret-path"), "{page}");
        assert_line(&page, "tandem_resident_engines 1");
        assert_line(&page, "tandem_resident_engines_limit 64");
        assert_line(&page, "tandem_staged_bytes_limit 536870912");
        assert_line(
            &page,
            "tandem_publish_lane_closed{repository=\"private-app\"} 0",
        );
        assert!(!page.contains("repository=\"single\""), "{page}");
        // The forge and the engine report to the same host.
        assert!(page.contains("key_class=\"_forge\""), "{page}");
        assert!(page.contains("key_class=\"wal\""), "{page}");

        // The scrape itself is in the next page, and the open listener is not.
        get(&harness.ops.open_router(), "/metrics").await;
        assert_line(
            &get(router, "/metrics").await.1,
            "tandem_http_requests_total{route=\"/metrics\",method=\"GET\",status=\"200\"} 1",
        );
    }

    #[tokio::test]
    async fn repository_work_is_reported() {
        let harness = single_harness();
        let router = &harness.router;
        let Host::Single(server) = harness.ops.host() else {
            unreachable!()
        };
        server.durably_initialize().unwrap();
        let snapshot = |content: &str| {
            let body = serde_json::json!({
                "description": "test: change",
                "changes": [{"path": "a.txt", "action": "upsert", "contentBase64": content}],
            });
            request("POST", "/api/workspaces/w/snapshot", &[], &body.to_string())
        };
        let (status, body) = send(router, snapshot("b25lCg==")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let land = |workspace: &str| {
            let body = serde_json::json!({"source": workspace, "targetBookmark": "main"});
            request("POST", "/api/land", &[], &body.to_string())
        };
        let (status, body) = send(router, land("workspace:w")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_ne!(
            send(router, land("workspace:missing")).await.0,
            StatusCode::OK
        );
        let actor = crate::compaction_actor(server.repository.metrics());
        assert!(server.compact_if_due(&actor).await.unwrap().is_some());

        let events = router
            .clone()
            .oneshot(request("GET", "/api/events", &[], ""))
            .await
            .unwrap();
        let page = get(router, "/metrics").await.1;
        for line in [
            "tandem_land_duration_seconds_count{outcome=\"ok\"} 1",
            "tandem_land_duration_seconds_count{outcome=\"invalid\"} 1",
            "tandem_compaction_duration_seconds_count{outcome=\"ok\"} 1",
            // The cut and the swap.
            "tandem_repository_lock_hold_seconds_count{operation=\"compact\"} 2",
            "tandem_repository_lock_wait_seconds_count{operation=\"compact\"} 2",
            "tandem_publish_wait_seconds_count{repository=\"single\"} 3",
            "tandem_uncompacted_entries 0",
            "tandem_actor_errors_total{actor=\"compaction\"} 0",
            "tandem_event_subscribers 1",
            "tandem_resident_engines 1",
        ] {
            assert_line(&page, line);
        }
        let value = |name: &str| -> f64 {
            page.lines()
                .find_map(|line| line.strip_prefix(name)?.trim().parse().ok())
                .unwrap_or_else(|| panic!("no {name} in {page}"))
        };
        for name in [
            "tandem_compaction_packed_objects_total",
            "tandem_wal_entry_bytes_sum",
            "tandem_cache_used_bytes",
            "tandem_cache_hits_total",
            "tandem_bucket_bytes_total{key_class=\"wal\",direction=\"write\"}",
        ] {
            assert!(value(name) > 1.0, "{name} in {page}");
        }

        let upload = request("POST", "/api/objects/file", &[], "not published");
        assert_eq!(send(router, upload).await.0, StatusCode::OK);
        let page = get(router, "/metrics").await.1;
        // An upload goes to the disk. Only a running publish holds memory.
        assert_line(&page, "tandem_staged_bytes 0");

        drop(events);
        assert_line(
            &get(router, "/metrics").await.1,
            "tandem_event_subscribers 0",
        );
    }

    #[tokio::test]
    async fn a_failed_compaction_is_an_actor_error() {
        let harness = single_harness();
        let Host::Single(server) = harness.ops.host() else {
            unreachable!()
        };
        server.durably_initialize().unwrap();
        let bucket = harness.dir.path().join("repo/.jj/repo/tandem/bucket");
        std::fs::create_dir_all(bucket.join("manifest")).unwrap();
        std::fs::write(bucket.join("manifest/v2.json"), b"not a manifest").unwrap();
        let actor = crate::compaction_actor(server.repository.metrics());
        server.compact_if_due(&actor).await.unwrap_err();
        server.compact_sync(false).unwrap_err();
        let page = get(&harness.router, "/metrics").await.1;
        assert_line(&page, "tandem_actor_errors_total{actor=\"compaction\"} 1");
        assert_line(
            &page,
            "tandem_compaction_duration_seconds_count{outcome=\"error\"} 1",
        );
    }

    #[derive(Debug)]
    struct Peers;

    /// 100.64.0.1 is an admin of everything, .2 an admin of one repository,
    /// and .3 can read everything.
    impl PeerResolver for Peers {
        fn whois<'a>(
            &'a self,
            addr: SocketAddr,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<TailscalePeer>> + Send + 'a>> {
            let (role, repos) = match addr.ip().to_string().as_str() {
                "100.64.0.1" => (ForgeRole::Admin, "*"),
                "100.64.0.2" => (ForgeRole::Admin, "app"),
                _ => (ForgeRole::ReadOnly, "*"),
            };
            let grants = vec![ForgeGrant {
                role,
                repos: vec![repos.to_string()],
                workspace: None,
                status_write: false,
            }];
            Box::pin(async move {
                Ok(TailscalePeer {
                    login_name: None,
                    node_name: "node".to_string(),
                    tags: Vec::new(),
                    grants,
                })
            })
        }
    }

    #[tokio::test]
    async fn tailscale_metrics_need_admin_on_every_repository_and_probes_need_nothing() {
        let harness = forge_harness(AuthMode::Tailscale {
            resolver: Arc::new(Peers),
            cap_key: DEFAULT_CAP_KEY.to_string(),
        });
        harness.ops.probe_bucket().await;
        for (address, expected) in [
            (Some("100.64.0.1:1"), StatusCode::OK),
            (Some("100.64.0.2:1"), StatusCode::FORBIDDEN),
            (Some("100.64.0.3:1"), StatusCode::FORBIDDEN),
            (None, StatusCode::UNAUTHORIZED),
        ] {
            for (uri, expected) in [
                ("/metrics", expected),
                ("/readyz", StatusCode::OK),
                ("/healthz", StatusCode::OK),
            ] {
                let mut request = request("GET", uri, &[], "");
                if let Some(address) = address {
                    let address: SocketAddr = address.parse().unwrap();
                    request.extensions_mut().insert(ConnectInfo(address));
                }
                let (status, body) = send(&harness.router, request).await;
                assert_eq!(status, expected, "{uri} from {address:?}: {body}");
                assert_eq!(
                    body.contains("tandem_build_info"),
                    uri == "/metrics" && expected == StatusCode::OK
                );
            }
        }
        // The monitoring listener has the endpoints and nothing else.
        let open = harness.ops.open_router();
        assert_eq!(get(&open, "/metrics").await.0, StatusCode::OK);
        assert_eq!(get(&open, "/api/repos").await.0, StatusCode::NOT_FOUND);
    }
}
