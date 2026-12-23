//! The monitoring endpoints of a real server process.

use crate::common;

use std::collections::HashMap;
use std::process::Child;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::Request;
use axum::http::{header, Method, StatusCode};
use axum::response::IntoResponse;
use tempfile::TempDir;

struct Forge {
    child: Child,
    addr: String,
    _dir: TempDir,
}

impl Forge {
    fn start(extra: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let bucket = dir.path().join("bucket").to_string_lossy().into_owned();
        Self::start_on(dir, &bucket, extra)
    }

    fn start_on(dir: TempDir, bucket: &str, extra: &[&str]) -> Self {
        let mut forge = Self::spawn_on(dir, bucket, extra);
        common::wait_for_forge_server(&forge.addr, &mut forge.child);
        forge
    }

    /// Without a wait until it is ready.
    fn spawn_on(dir: TempDir, bucket: &str, extra: &[&str]) -> Self {
        let addr = common::free_addr();
        let mut args = vec!["--auth", "none", "--bucket", bucket];
        args.extend(extra);
        let child =
            common::spawn_forge_server(&dir.path().join("cache"), &addr, &args, &[], dir.path());
        Self {
            child,
            addr,
            _dir: dir,
        }
    }
}

impl Drop for Forge {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn get(addr: &str, path: &str, actor: Option<&str>) -> (u16, String) {
    let mut request = common::http_client().get(common::api_url(addr, path));
    if let Some(actor) = actor {
        request = request.header("x-tandem-as", actor);
    }
    let response = request.send().unwrap();
    (response.status().as_u16(), response.text().unwrap())
}

/// The first bucket probe runs just after the listener opens.
fn wait_until_ready(addr: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (status, body) = get(addr, "/readyz", None);
        if status == 200 {
            return;
        }
        assert!(Instant::now() < deadline, "never ready: {status} {body}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn the_monitoring_listener_serves_only_the_monitoring_endpoints() {
    let ops = common::free_addr();
    let forge = Forge::start(&["--ops-listen", &ops]);
    wait_until_ready(&ops);
    wait_until_ready(&forge.addr);

    assert_eq!(get(&ops, "/healthz", None), (200, "ok\n".to_string()));
    // The open listener has no identities, so it must not serve the API.
    for path in ["/api/repos", "/repos/app/api/heads", "/openapi.json"] {
        assert_eq!(get(&ops, path, None).0, 404, "{path}");
    }
    let (status, page) = get(&ops, "/metrics", Some("readonly"));
    assert_eq!(status, 200);
    assert!(page.lines().any(|line| line == "tandem_ready 1"), "{page}");
}

#[test]
fn metrics_on_the_main_listener_need_an_administrator() {
    let forge = Forge::start(&[]);
    assert_eq!(get(&forge.addr, "/metrics", Some("readonly")).0, 403);
    assert_eq!(get(&forge.addr, "/metrics", None).0, 200);
    wait_until_ready(&forge.addr);
}

/// An empty S3 bucket that never answers the readiness probe. It returns the
/// bucket to use, and a signal for each probe that hangs.
fn bucket_with_hanging_probe(runtime: &tokio::runtime::Runtime) -> (String, mpsc::Receiver<()>) {
    let (probed, probes) = mpsc::channel();
    let objects: Arc<Mutex<HashMap<String, (String, Bytes)>>> = Arc::default();
    let writes = Arc::new(AtomicU64::new(0));
    let answer = move |request: Request| {
        let (probed, objects, writes) = (probed.clone(), objects.clone(), writes.clone());
        async move {
            let key = request.uri().path().to_string();
            if key.ends_with("/_tandem/ready") {
                probed.send(()).unwrap();
                std::future::pending::<()>().await;
            }
            let (parts, body) = request.into_parts();
            let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
            let mut objects = objects.lock().unwrap();
            let present = objects.get(&key).cloned();
            if parts.method == Method::GET {
                return match present {
                    Some((etag, bytes)) => {
                        let time = "Wed, 21 Oct 2015 07:28:00 GMT";
                        let headers = [(header::ETAG, &*etag), (header::LAST_MODIFIED, time)];
                        (headers, bytes).into_response()
                    }
                    None if parts
                        .uri
                        .query()
                        .is_some_and(|query| query.contains("prefix=")) =>
                    {
                        "<ListBucketResult></ListBucketResult>".into_response()
                    }
                    None => StatusCode::NOT_FOUND.into_response(),
                };
            }
            // The only POST is a delete, and these objects need no delete.
            if parts.method == Method::POST {
                return "<DeleteResult><Deleted><Key>probe</Key></Deleted></DeleteResult>"
                    .into_response();
            }
            let expected = parts.headers.get(header::IF_MATCH);
            let refused = match &present {
                Some((etag, _)) => {
                    parts.headers.contains_key(header::IF_NONE_MATCH)
                        || expected.is_some_and(|expected| expected != etag)
                }
                None => expected.is_some(),
            };
            if refused {
                return StatusCode::PRECONDITION_FAILED.into_response();
            }
            let etag = format!("\"{}\"", writes.fetch_add(1, Ordering::Relaxed));
            objects.insert(key, (etag.clone(), body));
            [(header::ETAG, etag)].into_response()
        }
    };
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let endpoint = listener.local_addr().unwrap();
    let router = axum::Router::new().fallback(answer);
    runtime.spawn(async move { axum::serve(listener, router).await });
    let bucket = format!("s3://bucket?endpoint=http://{endpoint}&anonymous=true");
    (bucket, probes)
}

#[test]
fn shutdown_does_not_wait_for_a_probe_that_hangs() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (bucket, probes) = bucket_with_hanging_probe(&runtime);
    let mut forge = Forge::spawn_on(tempfile::tempdir().unwrap(), &bucket, &[]);
    probes.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(get(&forge.addr, "/healthz", None).0, 200);
    let (status, body) = get(&forge.addr, "/readyz", None);
    assert_eq!(status, 503);
    assert!(body.contains("bucket_probe_pending"), "{body}");

    let asked = Instant::now();
    // SAFETY: the child has not been waited for, so the pid is still its own.
    assert_eq!(
        unsafe { libc::kill(forge.child.id() as i32, libc::SIGTERM) },
        0
    );
    while forge.child.try_wait().unwrap().is_none() {
        // Less than the deadline of the probe and of its S3 request.
        assert!(asked.elapsed() < Duration::from_secs(5), "still running");
        std::thread::sleep(Duration::from_millis(20));
    }
}
