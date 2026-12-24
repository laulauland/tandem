//! Two network stand-ins that let one benchmark price distance and count work
//! without any hook in the measured process.
//!
//! * [`S3Double`] is an in-memory S3 endpoint. The server reaches it through
//!   its real S3 client, so the latency it adds is paid exactly where a remote
//!   bucket would charge it, and the bytes it counts are the bytes on the wire.
//! * [`ClientProxy`] sits between a client and the server. It delays each
//!   request by one round trip and counts them.
//!
//! Both work against any `tandem` binary, which is what makes a before/after
//! comparison possible.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use axum::body::{Body, Bytes};
use axum::extract::{RawPathParams, Request, State};
use axum::http::{header, HeaderMap, HeaderName, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::Router;
use futures::TryStreamExt as _;
use serde::Serialize;

pub const RETRY_PAUSE: Duration = Duration::from_millis(20);

#[derive(Default)]
struct Counters {
    requests: AtomicU64,
    bytes_in: AtomicU64,
    bytes_out: AtomicU64,
    delay_us: AtomicU64,
}

/// Work seen at a network seam. `since` gives the cost of one phase.
#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct Traffic {
    pub requests: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
}

impl Traffic {
    pub fn since(self, before: Self) -> Self {
        Self {
            requests: self.requests - before.requests,
            bytes_in: self.bytes_in - before.bytes_in,
            bytes_out: self.bytes_out - before.bytes_out,
        }
    }
}

impl Counters {
    fn traffic(&self) -> Traffic {
        Traffic {
            requests: self.requests.load(Ordering::Relaxed),
            bytes_in: self.bytes_in.load(Ordering::Relaxed),
            bytes_out: self.bytes_out.load(Ordering::Relaxed),
        }
    }
    fn set_delay(&self, delay: Duration) {
        self.delay_us
            .store(delay.as_micros() as u64, Ordering::Relaxed);
    }
    async fn admit(&self, body: &Bytes) {
        self.requests.fetch_add(1, Ordering::Relaxed);
        self.bytes_in
            .fetch_add(body.len() as u64, Ordering::Relaxed);
        let delay = self.delay_us.load(Ordering::Relaxed);
        if delay > 0 {
            tokio::time::sleep(Duration::from_micros(delay)).await;
        }
    }
}

fn spawn(runtime: &tokio::runtime::Runtime, router: Router) -> Result<String> {
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .context("bind network double")?;
    let addr = listener.local_addr()?;
    runtime.spawn(async move { axum::serve(listener, router).await });
    Ok(format!("http://{addr}"))
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?)
}

// ─── S3 ──────────────────────────────────────────────────────────────────────

struct Object {
    data: Bytes,
    etag: String,
}

#[derive(Default)]
struct S3State {
    counters: Counters,
    probes: Counters,
    objects: Mutex<BTreeMap<String, Object>>,
    next_etag: AtomicU64,
}

pub struct S3Double {
    state: Arc<S3State>,
    endpoint: String,
    _runtime: tokio::runtime::Runtime,
}

impl S3Double {
    pub fn start() -> Result<Self> {
        let runtime = runtime()?;
        let state = Arc::new(S3State::default());
        let router = Router::new()
            .route("/{bucket}", any(s3))
            .route("/{bucket}/{*key}", any(s3))
            .with_state(Arc::clone(&state));
        let endpoint = spawn(&runtime, router)?;
        Ok(Self {
            state,
            endpoint,
            _runtime: runtime,
        })
    }
    pub fn bucket_spec(&self) -> String {
        format!("s3://bench?endpoint={}&anonymous=true", self.endpoint)
    }
    pub fn set_delay(&self, delay: Duration) {
        self.state.counters.set_delay(delay);
        self.state.probes.set_delay(delay);
    }
    pub fn traffic(&self) -> Traffic {
        self.state.counters.traffic()
    }
}

/// The part of the S3 API that the bucket client uses: conditional PUT, GET,
/// HEAD, DELETE, bulk delete, and an unpaginated ListObjectsV2.
async fn s3(
    State(state): State<Arc<S3State>>,
    // The client encodes some characters of a key, for example `@`.
    decoded: RawPathParams,
    request: Request,
) -> Response {
    const MODIFIED: &str = "Tue, 01 Sep 2026 00:00:00 GMT";
    let (parts, body) = request.into_parts();
    let Ok(body) = axum::body::to_bytes(body, usize::MAX).await else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let query: BTreeMap<String, String> = reqwest::Url::parse(&format!(
        "http://double/?{}",
        parts.uri.query().unwrap_or("")
    ))
    .map(|url| url.query_pairs().into_owned().collect())
    .unwrap_or_default();
    let key = decoded
        .iter()
        .find(|(name, _)| *name == "key")
        .map(|(_, key)| key.to_string())
        .unwrap_or_default();
    // A host probes its bucket on a timer. That is not work of the scenario.
    let counters = if key.split('/').any(|part| part == "_tandem") {
        &state.probes
    } else {
        &state.counters
    };
    counters.admit(&body).await;
    let mut objects = state.objects.lock().expect("S3 double state");
    if parts.method == Method::POST && query.contains_key("delete") {
        let text = String::from_utf8_lossy(&body);
        let mut xml = String::from("<DeleteResult>");
        for key in text.split("<Key>").skip(1) {
            let key = key.split("</Key>").next().unwrap_or("");
            objects.remove(key);
            // The client rejects an answer that names no key.
            xml.push_str(&format!("<Deleted><Key>{key}</Key></Deleted>"));
        }
        xml.push_str("</DeleteResult>");
        return xml.into_response();
    }
    if parts.method == Method::GET && key.is_empty() {
        let prefix = query.get("prefix").map(String::as_str).unwrap_or("");
        let mut xml = String::from("<ListBucketResult><IsTruncated>false</IsTruncated>");
        for (key, object) in objects
            .range(prefix.to_string()..)
            .take_while(|(key, _)| key.starts_with(prefix))
        {
            xml.push_str(&format!(
                "<Contents><Key>{key}</Key><Size>{}</Size><LastModified>2026-09-01T00:00:00.000Z</LastModified><ETag>{}</ETag></Contents>",
                object.data.len(), object.etag
            ));
        }
        xml.push_str("</ListBucketResult>");
        counters
            .bytes_out
            .fetch_add(xml.len() as u64, Ordering::Relaxed);
        return xml.into_response();
    }
    match parts.method {
        Method::PUT => {
            let current = objects.get(&key).map(|object| object.etag.as_str());
            if !precondition_holds(&parts.headers, current) {
                return StatusCode::PRECONDITION_FAILED.into_response();
            }
            let etag = format!("\"{}\"", state.next_etag.fetch_add(1, Ordering::Relaxed));
            objects.insert(
                key,
                Object {
                    data: body,
                    etag: etag.clone(),
                },
            );
            [(header::ETAG, etag)].into_response()
        }
        Method::GET | Method::HEAD => match objects.get(&key) {
            Some(object) => {
                if parts.method == Method::GET {
                    counters
                        .bytes_out
                        .fetch_add(object.data.len() as u64, Ordering::Relaxed);
                }
                (
                    [
                        (header::ETAG, object.etag.clone()),
                        (header::LAST_MODIFIED, MODIFIED.to_string()),
                        (header::CONTENT_LENGTH, object.data.len().to_string()),
                    ],
                    object.data.clone(),
                )
                    .into_response()
            }
            None => StatusCode::NOT_FOUND.into_response(),
        },
        Method::DELETE => {
            objects.remove(&key);
            StatusCode::NO_CONTENT.into_response()
        }
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

fn precondition_holds(headers: &HeaderMap, current: Option<&str>) -> bool {
    if headers.contains_key(header::IF_NONE_MATCH) {
        return current.is_none();
    }
    match headers.get(header::IF_MATCH) {
        Some(expected) => current.is_some_and(|etag| etag.as_bytes() == expected.as_bytes()),
        None => true,
    }
}

// ─── Client to server ────────────────────────────────────────────────────────

struct ProxyState {
    refusals: Option<Mutex<BTreeMap<u16, u64>>>,
    counters: Counters,
    target: String,
    http: reqwest::Client,
}

pub struct ClientProxy {
    state: Arc<ProxyState>,
    pub origin: String,
    _runtime: tokio::runtime::Runtime,
}

impl ClientProxy {
    pub fn start(target: &str, rtt: Duration) -> Result<Self> {
        Self::new(target, rtt, false)
    }

    pub fn fleet(target: &str) -> Result<Self> {
        Self::new(target, Duration::ZERO, true)
    }

    pub fn take_refusals(&self) -> BTreeMap<u16, u64> {
        std::mem::take(&mut *self.state.refusals.as_ref().unwrap().lock().unwrap())
    }

    fn new(target: &str, rtt: Duration, retry: bool) -> Result<Self> {
        let runtime = runtime()?;
        let state = Arc::new(ProxyState {
            refusals: retry.then(Mutex::default),
            counters: Counters::default(),
            target: target.to_string(),
            http: reqwest::Client::builder().no_proxy().build()?,
        });
        state.counters.set_delay(rtt);
        let router = Router::new()
            .fallback(forward)
            .with_state(Arc::clone(&state));
        let origin = spawn(&runtime, router)?;
        Ok(Self {
            state,
            origin,
            _runtime: runtime,
        })
    }
    pub fn traffic(&self) -> Traffic {
        self.state.counters.traffic()
    }
}

async fn forward(State(state): State<Arc<ProxyState>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let Ok(body) = axum::body::to_bytes(body, usize::MAX).await else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    state.counters.admit(&body).await;
    let mut headers = parts.headers;
    strip_hop_headers(&mut headers);
    // Retry at the wire so native daemon attempts are visible too. A CAS
    // conflict goes back to jj, which owns the new operation and version.
    let request = state
        .http
        .request(parts.method, format!("{}{}", state.target, parts.uri))
        .headers(headers)
        .body(body);
    let answer = loop {
        let Ok(answer) = request.try_clone().expect("buffered body").send().await else {
            return StatusCode::BAD_GATEWAY.into_response();
        };
        let Some(counts) = &state.refusals else {
            break answer;
        };
        let status = answer.status();
        if status.is_client_error() || status.is_server_error() {
            *counts.lock().unwrap().entry(status.as_u16()).or_default() += 1;
        }
        if status != StatusCode::SERVICE_UNAVAILABLE {
            break answer;
        }
        let delay = answer
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok()?.parse().ok())
            .map(Duration::from_secs)
            .unwrap_or(RETRY_PAUSE);
        drop(answer);
        tokio::time::sleep(delay).await;
    };
    let status = answer.status();
    let mut headers = answer.headers().clone();
    strip_hop_headers(&mut headers);
    // Stream it: the event feed never ends, so it must not be collected. Count
    // the bytes as they pass, because a streamed answer has no length.
    let body = answer.bytes_stream().inspect_ok(move |chunk| {
        state
            .counters
            .bytes_out
            .fetch_add(chunk.len() as u64, Ordering::Relaxed);
    });
    let mut response = Response::new(Body::from_stream(body));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

fn strip_hop_headers(headers: &mut HeaderMap) {
    for name in [
        header::HOST,
        header::CONNECTION,
        header::CONTENT_LENGTH,
        header::TRANSFER_ENCODING,
        HeaderName::from_static("keep-alive"),
    ] {
        headers.remove(name);
    }
}

#[test]
fn fleet_replays_the_same_body_and_leaves_cas_conflicts_to_the_caller() -> Result<()> {
    let rt = runtime()?;
    let attempts = Arc::new(AtomicU64::new(0));
    let router = Router::new().fallback(move |headers: HeaderMap, body: Bytes| {
        let n = attempts.fetch_add(1, Ordering::Relaxed);
        async move {
            if headers[header::IF_MATCH] != "v7" || body != b"prepared\0bytes"[..] {
                return StatusCode::BAD_REQUEST.into_response();
            }
            if n == 0 {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [(header::RETRY_AFTER, "1")],
                )
                    .into_response()
            } else {
                StatusCode::PRECONDITION_FAILED.into_response()
            }
        }
    });
    let proxy = ClientProxy::fleet(&spawn(&rt, router)?)?;
    let start = std::time::Instant::now();
    let response = reqwest::blocking::Client::builder()
        .no_proxy()
        .build()?
        .post(&proxy.origin)
        .header(header::IF_MATCH, "v7")
        .body("prepared\0bytes")
        .send()?;
    assert_eq!(response.status(), StatusCode::PRECONDITION_FAILED);
    assert!(start.elapsed() >= Duration::from_secs(1));
    assert_eq!(proxy.take_refusals(), BTreeMap::from([(503, 1), (412, 1)]));
    assert!(proxy.take_refusals().is_empty());
    Ok(())
}
