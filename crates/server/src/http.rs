//! The HTTP API surface.
//!
//! Every handler here is a thin translation between an HTTP request and one
//! of the `*_sync` methods on `Server`, which hold the actual logic and know
//! nothing about transports. The shapes worth calling out:
//!
//! * Objects, operations and views are content-addressed, so a `GET` of one
//!   can never go stale and is answered `Cache-Control: immutable`.
//! * Heads are the one mutable resource. `GET /api/heads` carries the CAS
//!   version as an `ETag`; `POST /api/heads` requires a version that the client
//!   has seen in `If-Match`, and answers `412 Precondition Failed`, with the
//!   present state, when the repository never had it.
//! * `GET /api/events` is a wake-up channel, not a data channel. It says a
//!   version happened; a watcher reads `/api/heads` to learn what.
//!
//! The `*_sync` methods block — they drive jj-lib through `pollster` and
//! touch the filesystem and the bucket — so each handler hands its work to
//! `spawn_blocking` rather than stalling a reactor thread.

use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Result;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path, Query, RawQuery, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures::stream::Stream;
use futures::StreamExt as _;
use tokio_stream::wrappers::BroadcastStream;
use tracing::Instrument as _;

use super::{compat_v0_5, BodyPermits, BodyUse, Server};
use jj_tandem_protocol::forge::{
    CheckRun, CompactRequest, CompactResponse, DescribeRequest, ForgeEvent, ForgeRole,
    GitHubMirrorResponse, LandConflictBody, LandRequest, LandResponse, ListBookmarksResponse,
    ListChecksResponse, ListWorkspacesResponse, LogResponse, MirrorSyncRequest, MirrorSyncResponse,
    NewCommitRequest, RebaseRequest, ReportCheckRequest, SearchResponse, SetBookmarkRequest,
    SetGitHubMirrorRequest, SnapshotRequest, SnapshotResponse, SquashRequest, StorageStatsResponse,
    TreeListResponse, WorkspaceSummary,
};
use jj_tandem_protocol::{
    hex::{from_hex, to_hex},
    history_stream,
    http::{etag_for_version, version_from_etag},
    object_stream, wire,
};
use jj_tandem_storage::BucketUnavailable;

// ─── Request size ─────────────────────────────────────────────────────────────
//
// axum defaults every `Bytes` body to 2 MiB, which is not a size anyone chose
// here — it is smaller than plenty of ordinary source files, and a tracked
// file that grows past it stops the workspace snapshotting at all. The 64 MiB
// ceiling preserves the established compatibility limit while remaining
// bounded, because each handler copies the body onto the heap.
//
// The batch endpoint is the one that will press against it — filling a cache
// or cloning a repo means many blobs in one request. A batch that would not
// fit is the caller's to split; the ceiling stays put.

// ─── Router ───────────────────────────────────────────────────────────────────

pub fn router(server: Arc<Server>) -> Router {
    Router::new()
        .route("/api/info", get(get_info))
        .route("/api/objects/{kind}/{id}", get(get_object))
        .route("/api/objects/{kind}", post(put_object))
        .route("/api/objects:batch", post(put_objects_batch))
        .route("/api/ops", get(resolve_op_prefix).post(put_operation))
        .route("/api/ops/{id}", get(get_operation))
        .route("/api/ops:upload", post(put_operation_with_view))
        .route("/api/views", post(put_view))
        .route("/api/views/{id}", get(get_view))
        .route(
            "/api/heads",
            get(get_heads).post(update_heads).layer(small_body()),
        )
        .route("/api/publish", post(publish_prepared))
        .route("/api/events", get(events))
        .route(
            crate::object_stream::PATH,
            post(crate::object_stream::stream_objects)
                .layer(DefaultBodyLimit::max(object_stream::MAX_REQUEST_BYTES)),
        )
        .route(
            crate::history_stream::PATH,
            post(crate::history_stream::stream_history)
                .layer(DefaultBodyLimit::max(history_stream::MAX_REQUEST_BYTES)),
        )
        .route(compat_v0_5::FETCH_PATH, post(compat_v0_5::fetch))
        .route(compat_v0_5::PREFETCH_PATH, post(compat_v0_5::prefetch))
        .route("/api/log", get(get_log))
        .route("/api/diff", get(get_diff))
        .route("/api/tree", get(get_tree))
        .route("/api/files/{*path}", get(get_file))
        .route("/api/search", get(get_search))
        .route("/api/workspaces", get(list_workspaces))
        .route("/api/workspaces/{id}", get(get_workspace))
        .route("/api/workspaces/{id}/snapshot", post(snapshot_workspace))
        .route("/api/workspaces/{id}/new", post(new_workspace_commit))
        .route("/api/workspaces/{id}/describe", post(describe_workspace))
        .route("/api/workspaces/{id}/squash", post(squash_workspace))
        .route("/api/workspaces/{id}/rebase", post(rebase_workspace))
        .route("/api/workspaces/{id}/writer", post(claim_writer_role))
        .route("/api/bookmarks", get(list_bookmarks))
        .route(
            "/api/bookmarks/{*name}",
            post(set_bookmark)
                .delete(delete_bookmark)
                .layer(small_body()),
        )
        .route("/api/land", post(land_change).layer(small_body()))
        .route("/api/checks", get(list_checks).post(report_check))
        .route("/api/storage", get(get_storage_stats))
        .route("/api/compact", post(compact_repository))
        .route(
            "/api/mirror/github",
            get(get_github_mirror)
                .put(put_github_mirror)
                .delete(delete_github_mirror),
        )
        .route("/api/mirror/github/sync", post(sync_github_mirror))
        .route("/api/export/git-bundle", get(export_git_bundle))
        .route("/api/openapi.json", get(openapi_json))
        // Every route above, the handshake included. A server that answered
        // one question to an unauthenticated caller would be telling a
        // stranger which repo it is holding.
        .route_layer(axum::middleware::from_fn_with_state(
            Arc::clone(&server),
            require_authority,
        ))
        // Outside the authority check, so that a refusal has a route too.
        .route_layer(axum::middleware::from_fn(crate::ops::tag_route))
        .layer(DefaultBodyLimit::max(wire::MAX_REQUEST_BODY_BYTES))
        .with_state(server)
}

/// For the publishes whose body stays in memory while they wait for their group,
/// after they gave the memory budget back.
fn small_body() -> DefaultBodyLimit {
    DefaultBodyLimit::max(1024 * 1024)
}

/// A request body that sends nothing for this time ends. A body of any size that
/// goes on, also slowly, can take the time that it needs.
const BODY_IDLE: Duration = Duration::from_secs(30);

/// End `body` with an error, and set `has_stopped`, when it is idle.
fn with_idle_limit(body: Body, has_stopped: Arc<AtomicBool>) -> Body {
    let chunks = body.into_data_stream();
    Body::from_stream(futures::stream::unfold(chunks, move |mut chunks| {
        let has_stopped = Arc::clone(&has_stopped);
        async move {
            let chunk = match tokio::time::timeout(BODY_IDLE, chunks.next()).await {
                Ok(chunk) => chunk?,
                Err(idle) => {
                    has_stopped.store(true, Ordering::Relaxed);
                    Err(axum::Error::new(idle))
                }
            };
            Some((chunk, chunks))
        }
    }))
}

// ─── Authentication ───────────────────────────────────────────────────────────

/// Resolve the caller once, and hand what it authorizes to the handler.
///
/// The handler gets an `Authority`, not a credential: nothing downstream of
/// here has to know how the identity was established, and nothing downstream
/// can forget to check it.
async fn require_authority(
    State(server): State<Arc<Server>>,
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> ApiResult<Response> {
    const CONTROL_BODY_MAX_BYTES: usize = 16 * 1024;
    let context = if let Some(context) = request
        .extensions()
        .get::<crate::auth::PeerContext>()
        .cloned()
    {
        context
    } else {
        let peer_addr = crate::auth::peer_addr(request.extensions());
        crate::auth::authenticate_request(&server.auth_mode, peer_addr, request.headers(), None)
            .await
            .map_err(|(status, message)| {
                tracing::debug!(
                    path = %request.uri().path(),
                    status = status.as_u16(),
                    "refused an unauthenticated request"
                );
                ApiError::new(status, message)
            })?
    };
    let authority = context.authority.clone();

    let path = request.uri().path();
    let method = request.method();
    if method == Method::POST && path == "/api/checks" && !context.can_write_checks() {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "this identity cannot report CI checks",
        ));
    }
    let is_stream = method == Method::POST
        && matches!(
            path,
            crate::object_stream::PATH | crate::history_stream::PATH
        );
    let is_compat_read = method == Method::POST
        && matches!(path, compat_v0_5::FETCH_PATH | compat_v0_5::PREFETCH_PATH);
    let readonly_check_allowed =
        method == Method::POST && path == "/api/checks" && context.can_write_checks();
    if method != Method::GET
        && method != Method::HEAD
        && !is_stream
        && !is_compat_read
        && !readonly_check_allowed
        && authority.is_readonly()
    {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "read-only authority cannot mutate a repository",
        ));
    }

    request.extensions_mut().insert(context);
    request.extensions_mut().insert(authority);
    // Authenticate the headers first, then acquire before an extractor polls
    // the body. GET includes the long-lived event stream and therefore never
    // consumes a decoded-body permit.
    let body_use = body_use(request.method(), request.uri().path());
    // The place comes first. A publish that waits for the memory or for its
    // group then costs the other repositories nothing.
    let publish_place = match body_use {
        BodyUse::Publish => {
            let place = server.repository.admit_publish();
            Some(place.map_err(|busy| ApiError::from_publish(busy.into()))?)
        }
        BodyUse::WriterControl | BodyUse::Other => None,
    };
    // A stream has a small body and an admission of its own. With one of the few
    // body permits, a slow reader would hold up every write.
    let body_permit = if requires_body_permit(request.method()) && !is_stream {
        let permits = server.admit_body(body_use, content_length(request.headers()));
        let permits = permits.await.map_err(ApiError::internal)?;
        Some(HeldBody(Arc::new(Mutex::new(permits))))
    } else {
        None
    };
    // Who holds a place or memory must send, or somebody else gets it.
    let has_stopped = Arc::new(AtomicBool::new(false));
    if let Some(body_permit) = &body_permit {
        request.extensions_mut().insert(body_permit.clone());
        request = request.map(|body| with_idle_limit(body, Arc::clone(&has_stopped)));
    }
    let unless_stopped = |answer: ApiResult<Response>| match has_stopped.load(Ordering::Relaxed) {
        true => Err(ApiError::new(
            StatusCode::REQUEST_TIMEOUT,
            format!(
                "the request body sent nothing for {} s",
                BODY_IDLE.as_secs()
            ),
        )),
        false => answer,
    };
    let lease_guard = if request.uri().path() == "/api/events" {
        None
    } else {
        request.extensions().get::<RepoLeaseGuard>().cloned()
    };
    if body_permit.is_some() || publish_place.is_some() || lease_guard.is_some() {
        if body_use == BodyUse::WriterControl {
            let (parts, body) = request.into_parts();
            let bytes = match axum::body::to_bytes(body, CONTROL_BODY_MAX_BYTES).await {
                Ok(bytes) => bytes,
                Err(_) => {
                    return unless_stopped(Err(ApiError::new(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "writer claim body exceeds 16 KiB",
                    )))
                }
            };
            request = axum::http::Request::from_parts(parts, Body::from(bytes));
        }
        // A disconnected caller cancels this middleware future, but Tokio
        // detaches the task. Its decoded body, admission charge, and repo
        // lease guard therefore live together until all downstream work ends.
        let span = tracing::Span::current();
        let answer = tokio::spawn(
            async move {
                let _body_permit = body_permit;
                let _publish_place = publish_place;
                let _lease_guard = lease_guard;
                next.run(request).await
            }
            .instrument(span),
        )
        .await
        .map_err(|error| ApiError::internal(anyhow::anyhow!("request task failed: {error}")));
        unless_stopped(answer)
    } else {
        Ok(next.run(request).await)
    }
}

/// Opaque per-repository lease guard attached by `ForgeServer` so in-flight
/// handlers keep the repository fenced from deletion even if the client
/// disconnects or an extractor consumes `Request`.
#[derive(Clone)]
pub(crate) struct RepoLeaseGuard(
    #[expect(dead_code, reason = "held for its drop")]
    pub(crate)  Arc<dyn std::any::Any + Send + Sync>,
);

/// The memory permits of a request. They end with it, or earlier with
/// [`release_body`].
#[derive(Clone)]
struct HeldBody(Arc<Mutex<BodyPermits>>);

/// Give the memory permits back, just before a publish waits for its group.
/// Nothing large of the body may be alive after this.
fn release_body(extensions: &axum::http::Extensions) {
    if let Some(HeldBody(permits)) = extensions.get() {
        permits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

fn body_use(method: &Method, path: &str) -> BodyUse {
    let is_bookmark = path.starts_with("/api/bookmarks/");
    match (method, path) {
        // They wait for the publish lane or the lock of the repository.
        (&Method::POST, "/api/heads" | "/api/publish" | "/api/land" | "/api/compact") => {
            BodyUse::Publish
        }
        (&Method::POST | &Method::DELETE, _) if is_bookmark => BodyUse::Publish,
        (&Method::POST, _) if path.ends_with("/writer") => BodyUse::WriterControl,
        _ => BodyUse::Other,
    }
}

fn content_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

fn requires_body_permit(method: &Method) -> bool {
    matches!(*method, Method::POST | Method::PUT | Method::PATCH)
}

/// The authority the middleware resolved for this request.
///
/// It put one there for every route on this router, so a missing extension is
/// a wiring mistake rather than an unauthenticated caller, and it is answered
/// 401 rather than trusted.
fn authority_of(extensions: &axum::http::Extensions) -> ApiResult<&crate::auth::Authority> {
    extensions.get::<crate::auth::Authority>().ok_or_else(|| {
        ApiError::new(
            StatusCode::UNAUTHORIZED,
            "this request carries no resolved authority",
        )
    })
}

/// Who waits in the publish lane. The agents of one identity take turns by the
/// workspaces that they name.
fn caller_of(
    extensions: &axum::http::Extensions,
    authority: jj_tandem_repository::PublishAuthority,
    workspace: &str,
) -> jj_tandem_repository::Caller {
    let context = extensions.get::<crate::auth::PeerContext>();
    let identity = context.map_or("", |context| context.identity.as_str());
    jj_tandem_repository::Caller {
        authority,
        peer: jj_tandem_repository::Peer {
            identity: identity.to_string(),
            workspace: workspace.to_string(),
        },
    }
}

// ─── Error shape ──────────────────────────────────────────────────────────────

/// A failure, rendered the way every endpoint renders one: a status plus a
/// JSON body the client turns straight back into an error message.
pub(crate) struct ApiError {
    status: StatusCode,
    message: String,
    conflicted_paths: Option<Vec<String>>,
}

impl ApiError {
    pub(crate) fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            conflicted_paths: None,
        }
    }

    fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    pub(crate) fn from_forge(error: anyhow::Error) -> Self {
        if let Some(conflict) = error.downcast_ref::<jj_tandem_repository::LandConflict>() {
            return Self {
                status: StatusCode::CONFLICT,
                message: format!("{error:#}"),
                conflicted_paths: Some(conflict.conflicted_paths.clone()),
            };
        }
        if error
            .downcast_ref::<jj_tandem_repository::ShardConflict>()
            .is_some()
        {
            return Self::new(StatusCode::CONFLICT, format!("{error:#}"));
        }
        if let Some(status) = publish_refusal(&error) {
            return Self::new(status, format!("{error:#}"));
        }
        if error
            .downcast_ref::<crate::github_mirror::MirrorPushError>()
            .is_some()
        {
            return Self::new(StatusCode::BAD_GATEWAY, format!("{error:#}"));
        }
        if error
            .downcast_ref::<jj_tandem_repository::NotFound>()
            .is_some()
        {
            return Self::new(StatusCode::NOT_FOUND, format!("{error:#}"));
        }
        Self::internal(error)
    }

    /// A read failure is only a 404 when the object really is absent.
    ///
    /// Answering every read failure with 404 makes a disk or permission fault
    /// look exactly like a missing object, and a client that caches the
    /// conclusion — which the immutable-cache model invites it to — remembers
    /// a fault as a fact. So the server says which one it was: `NotFound` is a
    /// 404, a malformed id is a 400, and anything else is a 500 the caller may
    /// retry.
    fn from_read(error: anyhow::Error) -> Self {
        if error.downcast_ref::<super::NotFound>().is_some() {
            Self::new(StatusCode::NOT_FOUND, format!("{error:#}"))
        } else if error.downcast_ref::<super::MalformedId>().is_some() {
            Self::new(StatusCode::BAD_REQUEST, format!("{error:#}"))
        } else {
            Self::internal(error)
        }
    }

    fn from_publish(error: anyhow::Error) -> Self {
        match publish_refusal(&error) {
            Some(status) => Self::new(status, format!("{error:#}")),
            None => Self::internal(error),
        }
    }

    fn from_write(error: anyhow::Error) -> Self {
        Self::new(StatusCode::BAD_REQUEST, format!("{error:#}"))
    }

    pub(crate) fn internal(error: anyhow::Error) -> Self {
        Self::new(failure_status(&error), format!("{error:#}"))
    }
}

/// The status of a failure of this host. An outage of the bucket is worth a retry.
pub(crate) fn failure_status(error: &anyhow::Error) -> StatusCode {
    match error.is::<BucketUnavailable>() {
        true => StatusCode::SERVICE_UNAVAILABLE,
        false => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// The status of a publish that was refused for a known reason. Anything else
/// that goes wrong while publishing is a 500.
pub(crate) fn publish_refusal(error: &anyhow::Error) -> Option<StatusCode> {
    if error.is::<jj_tandem_repository::ScopeDenied>() {
        Some(StatusCode::FORBIDDEN)
    } else if error.is::<jj_tandem_repository::MissingObject>() {
        Some(StatusCode::UNPROCESSABLE_ENTITY)
    } else if let Some(jj_tandem_repository::HostBusy::Closed) = error.downcast_ref() {
        // It does not pass, so it is no 503.
        None
    } else if error.is::<jj_tandem_repository::HostBusy>() || error.is::<BucketUnavailable>() {
        Some(StatusCode::SERVICE_UNAVAILABLE)
    } else if error.is::<jj_tandem_repository::InvalidRequest>()
        || error.is::<jj_tandem_repository::MalformedId>()
    {
        Some(StatusCode::BAD_REQUEST)
    } else {
        None
    }
}

/// The JSON of an error. A 503 is always about a state that passes, so it says
/// when to come again.
pub(crate) fn error_response(status: StatusCode, error: String) -> Response {
    let mut response = (status, Json(wire::ErrorBody { error })).into_response();
    if status == StatusCode::SERVICE_UNAVAILABLE {
        let seconds = HeaderValue::from_static("1");
        response.headers_mut().insert(header::RETRY_AFTER, seconds);
    }
    response
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        if let Some(conflicted_paths) = self.conflicted_paths {
            return (
                self.status,
                Json(LandConflictBody {
                    error: self.message,
                    conflicted_paths,
                }),
            )
                .into_response();
        }
        error_response(self.status, self.message)
    }
}

pub(crate) type ApiResult<T> = std::result::Result<T, ApiError>;

/// Run a blocking `Server` method off the reactor.
///
/// The failure comes back as it was raised, so that each handler can decide
/// what its own failure means in HTTP terms.
pub(crate) async fn blocking<T, F>(server: &Arc<Server>, work: F) -> Result<T>
where
    F: FnOnce(&Server) -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    let server = Arc::clone(server);
    let span = tracing::Span::current();
    tokio::task::spawn_blocking(move || {
        let _entered = span.enter();
        work(&server)
    })
    .await
    .map_err(|e| anyhow::anyhow!("worker task failed: {e}"))?
}

// ─── Handlers: repo info ──────────────────────────────────────────────────────

async fn get_info(State(server): State<Arc<Server>>) -> ApiResult<Json<wire::RepoInfoBody>> {
    tracing::debug!(rpc_method = "getInfo", "rpc request");
    let body = blocking(&server, |server| Ok(server.repo_info_body()))
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(body))
}

// ─── Handlers: objects ────────────────────────────────────────────────────────

fn immutable_bytes(data: Vec<u8>, etag: &str) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(wire::CONTENT_TYPE_OCTETS),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(wire::IMMUTABLE_CACHE_CONTROL),
    );
    if let Ok(value) = HeaderValue::from_str(&format!("\"{etag}\"")) {
        headers.insert(header::ETAG, value);
    }
    (headers, data).into_response()
}

async fn get_object(
    State(server): State<Arc<Server>>,
    Path((kind, id_hex)): Path<(String, String)>,
) -> ApiResult<Response> {
    let kind = validated_kind(&kind)?;
    let id = parse_hex(&id_hex, "object id")?;

    tracing::debug!(rpc_method = "getObject", kind = %kind, object_id = %id_hex, "rpc request");

    let object = blocking(&server, move |server| {
        server.repository.read_object(kind, &id)
    })
    .await
    .map_err(ApiError::from_read)?;

    tracing::debug!(rpc_method = "getObject", kind = %kind, object_id = %id_hex, bytes = object.data().len(), "rpc response");
    let normalized = matches!(object, object_stream::Answer::NormalizedTree(_));
    let mut response = match object {
        object_stream::Answer::Found(data) | object_stream::Answer::NormalizedTree(data) => {
            immutable_bytes(data, &id_hex)
        }
        object_stream::Answer::Missing | object_stream::Answer::Unavailable => {
            return Err(ApiError::new(
                StatusCode::NOT_FOUND,
                format!("{kind} not found: {id_hex}"),
            ))
        }
    };
    if normalized {
        response
            .headers_mut()
            .insert(wire::HEADER_NORMALIZED_TREE, HeaderValue::from_static("1"));
    }
    Ok(response)
}

async fn put_object(
    State(server): State<Arc<Server>>,
    Path(kind): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let kind = validated_kind(&kind)?;
    let body_len = body.len();
    tracing::info!(rpc_method = "putObject", kind = %kind, bytes = body_len, "rpc request");

    let data = body.to_vec();
    drop(body);
    let (id, normalized) = blocking(&server, move |server| {
        server.repository.put_object_sync(kind, &data)
    })
    .await
    .map_err(ApiError::from_write)?;

    tracing::info!(
        rpc_method = "putObject",
        kind = %kind,
        object_id = %to_hex(&id),
        bytes = body_len,
        normalized_bytes = normalized.len(),
        "rpc response"
    );
    Ok(id_and_bytes(wire::HEADER_OBJECT_ID, &id, normalized))
}

async fn put_objects_batch(State(server): State<Arc<Server>>, body: Bytes) -> ApiResult<Response> {
    let items = wire::decode_batch_request(&body)
        .map_err(|e| ApiError::bad_request(format!("bad batch frame: {e}")))?;
    drop(body);
    tracing::info!(
        rpc_method = "putObjectsBatch",
        items = items.len(),
        "rpc request"
    );

    let outcomes = blocking(&server, move |server| {
        Ok(items
            .into_iter()
            .map(|item| {
                let Some(kind) = wire::kind_name(item.kind) else {
                    return wire::BatchOutcome::Failed {
                        message: format!("unknown object kind: {}", item.kind),
                    };
                };
                match server.repository.put_object_sync(kind, &item.data) {
                    Ok((id, normalized)) => wire::BatchOutcome::Written { id, normalized },
                    Err(error) => wire::BatchOutcome::Failed {
                        message: format!("{error:#}"),
                    },
                }
            })
            .collect::<Vec<_>>())
    })
    .await
    .map_err(ApiError::internal)?;

    tracing::info!(
        rpc_method = "putObjectsBatch",
        items = outcomes.len(),
        "rpc response"
    );
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(wire::CONTENT_TYPE_BATCH),
    );
    Ok((headers, wire::encode_batch_response(&outcomes)).into_response())
}

// ─── Handlers: operations and views ───────────────────────────────────────────

#[derive(serde::Deserialize)]
struct PrefixQuery {
    prefix: Option<String>,
}

async fn get_operation(
    State(server): State<Arc<Server>>,
    Path(id_hex): Path<String>,
) -> ApiResult<Response> {
    let id = parse_hex(&id_hex, "operation id")?;
    tracing::debug!(rpc_method = "getOperation", operation_id = %id_hex, "rpc request");

    let data = blocking(&server, move |server| {
        server.repository.get_operation_sync(&id)
    })
    .await
    .map_err(ApiError::from_read)?;

    tracing::debug!(rpc_method = "getOperation", operation_id = %id_hex, bytes = data.len(), "rpc response");
    Ok(immutable_bytes(data, &id_hex))
}

async fn put_operation(State(server): State<Arc<Server>>, body: Bytes) -> ApiResult<Response> {
    let body_len = body.len();
    tracing::info!(rpc_method = "putOperation", bytes = body_len, "rpc request");
    let data = body.to_vec();
    drop(body);
    let id = blocking(&server, move |server| {
        server.repository.put_operation_sync(&data)
    })
    .await
    .map_err(ApiError::from_write)?;

    tracing::info!(rpc_method = "putOperation", operation_id = %to_hex(&id), bytes = body_len, "rpc response");
    Ok(id_and_bytes(wire::HEADER_OPERATION_ID, &id, Vec::new()))
}

async fn put_operation_with_view(
    State(server): State<Arc<Server>>,
    body: Bytes,
) -> ApiResult<Response> {
    let body_len = body.len();
    tracing::info!(
        rpc_method = "putOperationWithView",
        bytes = body_len,
        "rpc request"
    );
    let (view, operation) = wire::decode_operation_upload(&body).map_err(ApiError::bad_request)?;
    let view = view.to_vec();
    let operation = operation.to_vec();
    drop(body);
    let (view_id, id) = blocking(&server, move |server| {
        server
            .repository
            .put_operation_with_view_sync(&view, &operation)
    })
    .await
    .map_err(ApiError::from_write)?;
    tracing::info!(rpc_method = "putOperationWithView", operation_id = %to_hex(&id), bytes = body_len, "rpc response");
    let mut response = id_and_bytes(wire::HEADER_OPERATION_ID, &id, Vec::new());
    response.headers_mut().insert(
        wire::HEADER_VIEW_ID,
        HeaderValue::from_str(&to_hex(&view_id)).expect("hex ID"),
    );
    Ok(response)
}

async fn get_view(
    State(server): State<Arc<Server>>,
    Path(id_hex): Path<String>,
) -> ApiResult<Response> {
    let id = parse_hex(&id_hex, "view id")?;
    tracing::debug!(rpc_method = "getView", view_id = %id_hex, "rpc request");

    let data = blocking(&server, move |server| server.repository.get_view_sync(&id))
        .await
        .map_err(ApiError::from_read)?;

    tracing::debug!(rpc_method = "getView", view_id = %id_hex, bytes = data.len(), "rpc response");
    Ok(immutable_bytes(data, &id_hex))
}

async fn put_view(State(server): State<Arc<Server>>, body: Bytes) -> ApiResult<Response> {
    let body_len = body.len();
    tracing::info!(rpc_method = "putView", bytes = body_len, "rpc request");
    let data = body.to_vec();
    drop(body);
    let id = blocking(&server, move |server| {
        server.repository.put_view_sync(&data)
    })
    .await
    .map_err(ApiError::from_write)?;

    tracing::info!(rpc_method = "putView", view_id = %to_hex(&id), bytes = body_len, "rpc response");
    Ok(id_and_bytes(wire::HEADER_VIEW_ID, &id, Vec::new()))
}

async fn resolve_op_prefix(
    State(server): State<Arc<Server>>,
    Query(query): Query<PrefixQuery>,
) -> ApiResult<Json<wire::PrefixBody>> {
    let prefix = query
        .prefix
        .ok_or_else(|| ApiError::bad_request("GET /api/ops needs a ?prefix= to resolve"))?;
    if !prefix.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(ApiError::bad_request("prefix must be hex"));
    }
    tracing::debug!(rpc_method = "resolveOperationIdPrefix", prefix = %prefix, "rpc request");

    let lookup = prefix.clone();
    let resolved = blocking(&server, move |server| {
        server.repository.resolve_operation_id_prefix_sync(&lookup)
    })
    .await
    .map_err(ApiError::internal)?;

    let (resolution, matched) = match resolved {
        jj_tandem_repository::PrefixResolution::NoMatch => ("noMatch", None),
        jj_tandem_repository::PrefixResolution::SingleMatch(id) => ("singleMatch", Some(id)),
        jj_tandem_repository::PrefixResolution::Ambiguous => ("ambiguous", None),
    };

    tracing::debug!(
        rpc_method = "resolveOperationIdPrefix",
        prefix = %prefix,
        resolution = %resolution,
        "rpc response"
    );
    Ok(Json(wire::PrefixBody {
        resolution: resolution.to_string(),
        id: matched.map(|id| to_hex(&id)),
    }))
}

// ─── Handlers: heads ──────────────────────────────────────────────────────────

fn heads_response(status: StatusCode, body: wire::HeadsBody) -> Response {
    let mut headers = HeaderMap::new();
    if let Ok(value) = HeaderValue::from_str(&etag_for_version(body.version)) {
        headers.insert(header::ETAG, value);
    }
    // Heads move. A cache that answered this from a store would hand a client
    // a version it must then lose a CAS race to discover is stale.
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    (status, headers, Json(body)).into_response()
}

async fn get_heads(State(server): State<Arc<Server>>) -> ApiResult<Response> {
    tracing::debug!(rpc_method = "getHeads", "rpc request");
    let state = blocking(&server, |server| server.repository.get_heads_sync())
        .await
        .map_err(ApiError::internal)?;
    tracing::debug!(
        rpc_method = "getHeads",
        version = state.version,
        heads = state.heads.len(),
        workspace_heads = state.workspace_heads.len(),
        "rpc response"
    );
    Ok(heads_response(
        StatusCode::OK,
        wire::HeadsBody {
            version: state.version,
            heads: state.heads,
            workspace_heads: state.workspace_heads,
            unseen_workspaces: state.unseen_workspaces,
        },
    ))
}

async fn publish_prepared(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    body: Bytes,
) -> ApiResult<Response> {
    expected_version_from_if_match(&headers)?;
    let request = wire::decode_prepared_publish(&body)
        .map_err(|_| ApiError::bad_request("invalid prepared publish frame"))?;
    let authority = authority_of(&extensions)?;
    if !request.heads.workspace_id.is_empty() && !authority.may_act_for(&request.heads.workspace_id)
    {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "workspace scope denied",
        ));
    }
    authority.to_publish_authority().ok_or_else(|| {
        ApiError::new(StatusCode::FORBIDDEN, "read-only authority cannot publish")
    })?;
    tracing::debug!(
        rpc_method = "publishPrepared",
        objects = request.objects.len(),
        bytes = body.len(),
        "rpc request"
    );
    drop(body);
    let heads = request.heads.clone();
    blocking(&server, move |server| {
        server.repository.stage_prepared_publish_sync(&request)
    })
    .await
    .map_err(|error| {
        match error.downcast_ref::<jj_tandem_repository::PreparedPublishError>() {
            Some(jj_tandem_repository::PreparedPublishError::IdentityMismatch) => ApiError::new(
                StatusCode::CONFLICT,
                "prepared identity or normalized payload differs; heads were not published",
            ),
            Some(jj_tandem_repository::PreparedPublishError::Invalid) => {
                ApiError::bad_request("invalid prepared publish")
            }
            None => ApiError::internal(error),
        }
    })?;
    update_heads(State(server), headers, extensions, Json(heads)).await
}

async fn update_heads(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Json(mut request): Json<wire::UpdateHeadsBody>,
) -> ApiResult<Response> {
    let expected_version = expected_version_from_if_match(&headers)?;
    let authority = authority_of(&extensions)?.clone();
    let publish_authority = authority.to_publish_authority().ok_or_else(|| {
        ApiError::new(StatusCode::FORBIDDEN, "read-only authority cannot publish")
    })?;

    // The workspace a publish attributes itself to has to be the one the
    // caller speaks for. A publish that names no workspace attributes nothing,
    // which any authority may do — the view-diff check below is what actually
    // decides what it is allowed to change.
    if !request.workspace_id.is_empty() && !authority.may_act_for(&request.workspace_id) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            format!(
                "this identity does not speak for workspace {}",
                request.workspace_id
            ),
        ));
    }

    let new_id = parse_hex(&request.new_id, "new operation id")?;
    let new_id_hex = request.new_id.clone();
    let workspace_id = if request.workspace_id.is_empty() {
        None
    } else {
        Some(request.workspace_id.clone())
    };
    let caller = caller_of(&extensions, publish_authority, &request.workspace_id);

    let started = Instant::now();
    let old_ids = std::mem::take(&mut request.old_ids).len();
    tracing::debug!(
        rpc_method = "updateOpHeads",
        expected_version,
        old_ids,
        new_id = %request.new_id,
        workspace_id = request.workspace_id.as_str(),
        "rpc request"
    );

    let workspace_for_call = workspace_id.clone();
    let new_for_call = new_id.clone();
    release_body(&extensions);
    let result = blocking(&server, move |server| {
        server.update_op_heads_sync(new_for_call, expected_version, workspace_for_call, caller)
    })
    .await
    .map_err(ApiError::from_publish)?;

    let status = if result.ok {
        server.notify_mirror_changed();
        StatusCode::OK
    } else {
        StatusCode::PRECONDITION_FAILED
    };
    tracing::debug!(
        rpc_method = "updateOpHeads",
        ok = result.ok,
        status = status.as_u16(),
        version = result.version,
        heads = result.heads.len(),
        workspace_heads = result.workspace_heads.len(),
        new_id = %new_id_hex,
        latency_ms = started.elapsed().as_millis() as u64,
        "rpc response"
    );

    Ok(heads_response(
        status,
        wire::HeadsBody {
            version: result.version,
            heads: result.heads.iter().map(|id| to_hex(id)).collect(),
            workspace_heads: result.workspace_heads,
            unseen_workspaces: Vec::new(),
        },
    ))
}

/// The CAS version a client is publishing against, taken from `If-Match`.
///
/// The header is required: a publish without one is a client that thinks it
/// can overwrite whatever is there, which is the race the CAS exists to stop.
fn expected_version_from_if_match(headers: &HeaderMap) -> ApiResult<u64> {
    let raw = headers
        .get(header::IF_MATCH)
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::PRECONDITION_REQUIRED,
                "POST /api/heads needs an If-Match with the version it read",
            )
        })?
        .to_str()
        .map_err(|_| ApiError::bad_request("If-Match is not text"))?;

    version_from_etag(raw)
        .ok_or_else(|| ApiError::bad_request(format!("If-Match {raw:?} is not a head version")))
}

// ─── Handlers: the writer role ────────────────────────────────────────────────

/// `POST /api/workspaces/{id}/writer` — claiming or renewing the writer role.
///
/// A claim by the holder that already has it is a renewal and always answers
/// 200. A claim by anybody else while the current one still stands is a 409,
/// carrying who holds it and for how much longer.
async fn claim_writer_role(
    State(server): State<Arc<Server>>,
    extensions: axum::http::Extensions,
    Path(workspace_id): Path<String>,
    Json(request): Json<wire::ClaimWriterBody>,
) -> ApiResult<Json<wire::WriterRoleBody>> {
    if !authority_of(&extensions)?.may_act_for(&workspace_id) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            format!("this identity does not speak for workspace {workspace_id}"),
        ));
    }
    let holder = request.holder.trim().to_string();
    if holder.is_empty() {
        return Err(ApiError::bad_request(
            "a writer-role claim needs a holder to name who is asking",
        ));
    }
    let ttl = request
        .ttl_seconds
        .map(std::time::Duration::from_secs)
        .unwrap_or(super::writer::DEFAULT_WRITER_TTL);

    tracing::info!(
        rpc_method = "claimWriterRole",
        workspace_id = %workspace_id,
        holder = %holder,
        "rpc request"
    );

    let claimed = blocking(&server, move |server| {
        Ok(server.claim_writer_role_sync(&workspace_id, &holder, ttl))
    })
    .await
    .map_err(ApiError::internal)?;

    match claimed {
        Ok(role) => Ok(Json(wire::WriterRoleBody {
            workspace_id: role.workspace_id,
            holder: role.holder,
            expires_in_seconds: role.expires_in.as_secs(),
        })),
        Err(conflict) => Err(ApiError::new(StatusCode::CONFLICT, conflict.to_string())),
    }
}

// ─── Handlers: forge objects, queries, and intents ───────────────────────────

fn publish_authority_of(extensions: &axum::http::Extensions) -> ApiResult<super::PublishAuthority> {
    authority_of(extensions)?
        .to_publish_authority()
        .ok_or_else(|| ApiError::new(StatusCode::FORBIDDEN, "read-only authority cannot publish"))
}

fn publish_authority_for_workspace(
    extensions: &axum::http::Extensions,
    workspace_id: &str,
) -> ApiResult<super::PublishAuthority> {
    let authority = authority_of(extensions)?;
    if !authority.may_act_for(workspace_id) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            format!("this identity does not speak for workspace {workspace_id}"),
        ));
    }
    authority
        .to_publish_authority()
        .ok_or_else(|| ApiError::new(StatusCode::FORBIDDEN, "read-only authority cannot publish"))
}

#[derive(serde::Deserialize)]
struct LogQuery {
    revset: Option<String>,
    limit: Option<usize>,
}

async fn get_log(
    State(server): State<Arc<Server>>,
    Query(query): Query<LogQuery>,
) -> ApiResult<Json<LogResponse>> {
    let limit = query.limit.unwrap_or(100);
    let revset = query.revset.filter(|value| !value.trim().is_empty());
    let response = blocking(&server, move |server| {
        server.log_sync(revset.as_deref(), limit)
    })
    .await
    .map_err(ApiError::from_forge)?;
    Ok(Json(response))
}

#[derive(serde::Deserialize)]
struct DiffQuery {
    rev: Option<String>,
    to: Option<String>,
    from: Option<String>,
    path: Option<String>,
}

async fn get_diff(
    State(server): State<Arc<Server>>,
    Query(query): Query<DiffQuery>,
) -> ApiResult<Json<jj_tandem_protocol::forge::DiffResponse>> {
    let target = query.to.or(query.rev).unwrap_or_else(|| "@".to_string());
    let from = query.from.filter(|value| !value.trim().is_empty());
    let path = query.path.filter(|value| !value.trim().is_empty());
    let response = blocking(&server, move |server| {
        server.diff_sync(from.as_deref(), &target, path.as_deref())
    })
    .await
    .map_err(ApiError::from_forge)?;
    Ok(Json(response))
}

async fn get_tree(
    State(server): State<Arc<Server>>,
    RawQuery(raw_query): RawQuery,
) -> ApiResult<Json<TreeListResponse>> {
    let mut rev: Option<String> = None;
    let mut path: Option<String> = None;
    let mut sparse: Vec<String> = Vec::new();
    for (key, value) in url::form_urlencoded::parse(raw_query.as_deref().unwrap_or("").as_bytes()) {
        match key.as_ref() {
            "rev" => rev = Some(value.into_owned()),
            "path" => path = Some(value.into_owned()),
            "sparse" => {
                for part in value
                    .split(',')
                    .map(str::trim)
                    .filter(|part| !part.is_empty())
                {
                    sparse.push(part.to_string());
                }
            }
            _ => {}
        }
    }
    let rev = rev
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "@".to_string());
    let path = path.filter(|value| !value.trim().is_empty());
    let response = blocking(&server, move |server| {
        server.list_tree_sync(&rev, path.as_deref(), &sparse)
    })
    .await
    .map_err(ApiError::from_forge)?;
    Ok(Json(response))
}

#[derive(serde::Deserialize)]
struct RevQuery {
    rev: Option<String>,
}

async fn get_file(
    State(server): State<Arc<Server>>,
    Path(path): Path<String>,
    Query(query): Query<RevQuery>,
) -> ApiResult<Response> {
    let rev = query
        .rev
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "@".to_string());
    let path = path.trim_start_matches('/').to_string();
    let (commit_id, file_id, executable, data) =
        blocking(&server, move |server| server.read_file_sync(&rev, &path))
            .await
            .map_err(ApiError::from_forge)?;
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(wire::CONTENT_TYPE_OCTETS),
    );
    if let Ok(value) = HeaderValue::from_str(&commit_id) {
        headers.insert(wire::HEADER_COMMIT_ID, value);
    }
    if let Ok(value) = HeaderValue::from_str(&file_id) {
        headers.insert(wire::HEADER_FILE_ID, value);
    }
    headers.insert(
        wire::HEADER_EXECUTABLE,
        HeaderValue::from_static(if executable { "true" } else { "false" }),
    );
    Ok((headers, data).into_response())
}

#[derive(serde::Deserialize)]
struct SearchQuery {
    q: String,
    rev: Option<String>,
    path: Option<String>,
    regex: Option<bool>,
    limit: Option<usize>,
}

async fn get_search(
    State(server): State<Arc<Server>>,
    Query(query): Query<SearchQuery>,
) -> ApiResult<Json<SearchResponse>> {
    let rev = query
        .rev
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "@".to_string());
    let path = query.path.filter(|value| !value.trim().is_empty());
    let is_regex = query.regex.unwrap_or(false);
    let limit = query.limit.unwrap_or(100);
    let response = blocking(&server, move |server| {
        server.search_sync(&rev, &query.q, path.as_deref(), is_regex, limit)
    })
    .await
    .map_err(ApiError::from_forge)?;
    Ok(Json(response))
}

async fn list_workspaces(
    State(server): State<Arc<Server>>,
) -> ApiResult<Json<ListWorkspacesResponse>> {
    let response = blocking(&server, |server| server.list_workspaces_sync())
        .await
        .map_err(ApiError::from_forge)?;
    Ok(Json(response))
}

async fn get_workspace(
    State(server): State<Arc<Server>>,
    Path(workspace_id): Path<String>,
) -> ApiResult<Json<WorkspaceSummary>> {
    let response = blocking(&server, move |server| {
        server.get_workspace_sync(&workspace_id)
    })
    .await
    .map_err(ApiError::from_forge)?;
    Ok(Json(response))
}

async fn snapshot_workspace(
    State(server): State<Arc<Server>>,
    extensions: axum::http::Extensions,
    Path(workspace_id): Path<String>,
    Json(request): Json<SnapshotRequest>,
) -> ApiResult<Json<SnapshotResponse>> {
    let authority = publish_authority_for_workspace(&extensions, &workspace_id)?;
    let response = blocking(&server, move |server| {
        server.snapshot_workspace_sync(&workspace_id, &request, &authority)
    })
    .await
    .map_err(ApiError::from_forge)?;
    Ok(Json(response))
}

async fn new_workspace_commit(
    State(server): State<Arc<Server>>,
    extensions: axum::http::Extensions,
    Path(workspace_id): Path<String>,
    Json(request): Json<NewCommitRequest>,
) -> ApiResult<Json<SnapshotResponse>> {
    let authority = publish_authority_for_workspace(&extensions, &workspace_id)?;
    let response = blocking(&server, move |server| {
        server.new_workspace_commit_sync(&workspace_id, &request, &authority)
    })
    .await
    .map_err(ApiError::from_forge)?;
    Ok(Json(response))
}

async fn describe_workspace(
    State(server): State<Arc<Server>>,
    extensions: axum::http::Extensions,
    Path(workspace_id): Path<String>,
    Json(request): Json<DescribeRequest>,
) -> ApiResult<Json<SnapshotResponse>> {
    let authority = publish_authority_for_workspace(&extensions, &workspace_id)?;
    let response = blocking(&server, move |server| {
        server.describe_workspace_sync(&workspace_id, &request, &authority)
    })
    .await
    .map_err(ApiError::from_forge)?;
    Ok(Json(response))
}

async fn squash_workspace(
    State(server): State<Arc<Server>>,
    extensions: axum::http::Extensions,
    Path(workspace_id): Path<String>,
    Json(request): Json<SquashRequest>,
) -> ApiResult<Json<SnapshotResponse>> {
    let authority = publish_authority_for_workspace(&extensions, &workspace_id)?;
    let response = blocking(&server, move |server| {
        server.squash_workspace_sync(&workspace_id, &request, &authority)
    })
    .await
    .map_err(ApiError::from_forge)?;
    Ok(Json(response))
}

async fn rebase_workspace(
    State(server): State<Arc<Server>>,
    extensions: axum::http::Extensions,
    Path(workspace_id): Path<String>,
    Json(request): Json<RebaseRequest>,
) -> ApiResult<Json<SnapshotResponse>> {
    let authority = publish_authority_for_workspace(&extensions, &workspace_id)?;
    let response = blocking(&server, move |server| {
        server.rebase_workspace_sync(&workspace_id, &request, &authority)
    })
    .await
    .map_err(ApiError::from_forge)?;
    Ok(Json(response))
}

async fn list_bookmarks(
    State(server): State<Arc<Server>>,
) -> ApiResult<Json<ListBookmarksResponse>> {
    let response = blocking(&server, |server| server.list_bookmarks_sync())
        .await
        .map_err(ApiError::from_forge)?;
    Ok(Json(response))
}

async fn set_bookmark(
    State(server): State<Arc<Server>>,
    extensions: axum::http::Extensions,
    Path(name): Path<String>,
    Json(request): Json<SetBookmarkRequest>,
) -> ApiResult<StatusCode> {
    let name = name.trim_start_matches('/').to_string();
    let caller = caller_of(&extensions, publish_authority_of(&extensions)?, "");
    release_body(&extensions);
    blocking(&server, move |server| {
        server.set_bookmark_sync(&name, &request.rev, caller)
    })
    .await
    .map_err(ApiError::from_forge)?;
    server.notify_mirror_changed();
    Ok(StatusCode::OK)
}

async fn delete_bookmark(
    State(server): State<Arc<Server>>,
    extensions: axum::http::Extensions,
    Path(name): Path<String>,
) -> ApiResult<StatusCode> {
    let name = name.trim_start_matches('/').to_string();
    let caller = caller_of(&extensions, publish_authority_of(&extensions)?, "");
    blocking(&server, move |server| {
        server.delete_bookmark_sync(&name, caller)
    })
    .await
    .map_err(ApiError::from_forge)?;
    server.notify_mirror_changed();
    Ok(StatusCode::OK)
}

async fn land_change(
    State(server): State<Arc<Server>>,
    extensions: axum::http::Extensions,
    Json(request): Json<LandRequest>,
) -> ApiResult<Json<LandResponse>> {
    let workspace = request.source.strip_prefix("workspace:").unwrap_or("");
    let caller = caller_of(&extensions, publish_authority_of(&extensions)?, workspace);
    release_body(&extensions);
    let response = blocking(&server, move |server| server.land_sync(request, caller))
        .await
        .map_err(ApiError::from_forge)?;
    server.notify_mirror_changed();
    Ok(Json(response))
}

// ─── Handlers: checks and API description ────────────────────────────────────

#[derive(serde::Deserialize)]
struct ChecksQuery {
    change_id: Option<String>,
    commit_id: Option<String>,
    rev: Option<String>,
}

async fn list_checks(
    State(server): State<Arc<Server>>,
    Query(query): Query<ChecksQuery>,
) -> ApiResult<Json<ListChecksResponse>> {
    let change_id = query.change_id.filter(|value| !value.trim().is_empty());
    let commit_id = query.commit_id.filter(|value| !value.trim().is_empty());
    let rev = query.rev.filter(|value| !value.trim().is_empty());
    let response = blocking(&server, move |server| {
        server.list_checks_sync(change_id.as_deref(), commit_id.as_deref(), rev.as_deref())
    })
    .await
    .map_err(ApiError::from_forge)?;
    Ok(Json(response))
}

async fn report_check(
    State(server): State<Arc<Server>>,
    extensions: axum::http::Extensions,
    Json(request): Json<ReportCheckRequest>,
) -> ApiResult<(StatusCode, Json<CheckRun>)> {
    let context = extensions
        .get::<crate::auth::PeerContext>()
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "this request carries no resolved peer context",
            )
        })?
        .clone();
    if !context.can_write_checks() {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "this identity cannot report CI checks",
        ));
    }
    let reporter = context.identity;
    let run = blocking(&server, move |server| {
        server.report_check_sync(request, reporter)
    })
    .await
    .map_err(ApiError::from_forge)?;
    Ok((StatusCode::OK, Json(run)))
}

async fn openapi_json() -> Json<serde_json::Value> {
    Json(crate::openapi::openapi_document())
}

// ─── Handlers: storage and export ─────────────────────────────────────────────

#[derive(serde::Deserialize, Default)]
struct ExportGitBundleQuery {
    #[serde(default)]
    rev: Option<String>,
    #[serde(default)]
    branch: Option<String>,
}

async fn export_git_bundle(
    State(server): State<Arc<Server>>,
    Query(query): Query<ExportGitBundleQuery>,
) -> ApiResult<Response> {
    let bytes = blocking(&server, move |server| {
        server.export_git_bundle_sync(query.rev.as_deref(), query.branch.as_deref())
    })
    .await
    .map_err(ApiError::from_forge)?;
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, wire::CONTENT_TYPE_OCTETS),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"repo.bundle\"",
            ),
        ],
        bytes,
    )
        .into_response())
}

async fn get_storage_stats(
    State(server): State<Arc<Server>>,
) -> ApiResult<Json<StorageStatsResponse>> {
    let response = blocking(&server, |server| server.storage_stats_sync())
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(response))
}

async fn compact_repository(
    State(server): State<Arc<Server>>,
    extensions: axum::http::Extensions,
    Json(request): Json<CompactRequest>,
) -> ApiResult<Json<CompactResponse>> {
    if !authority_of(&extensions)?.is_admin() {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "admin authority is required to compact repository storage",
        ));
    }
    release_body(&extensions);
    let response = blocking(&server, move |server| server.compact_sync(request.gc))
        .await
        .map_err(ApiError::from_forge)?;
    Ok(Json(response))
}

// ─── Handlers: GitHub push mirror ────────────────────────────────────────────

async fn get_github_mirror(
    State(server): State<Arc<Server>>,
) -> ApiResult<Json<GitHubMirrorResponse>> {
    let response = blocking(&server, |server| server.get_github_mirror_sync())
        .await
        .map_err(ApiError::from_forge)?;
    Ok(Json(response))
}

fn require_forge_admin(extensions: &axum::http::Extensions, action: &str) -> ApiResult<()> {
    if extensions
        .get::<crate::auth::PeerContext>()
        .is_some_and(|context| {
            context.grants.iter().any(|grant| {
                grant.role == ForgeRole::Admin && grant.repos.iter().any(|pattern| pattern == "*")
            })
        })
    {
        Ok(())
    } else {
        Err(ApiError::new(
            StatusCode::FORBIDDEN,
            format!("forge admin authority is required to {action}"),
        ))
    }
}

async fn put_github_mirror(
    State(server): State<Arc<Server>>,
    extensions: axum::http::Extensions,
    Json(request): Json<SetGitHubMirrorRequest>,
) -> ApiResult<Json<GitHubMirrorResponse>> {
    require_forge_admin(&extensions, "configure the GitHub mirror")?;
    let response = blocking(&server, move |server| {
        server.set_github_mirror_sync(request)
    })
    .await
    .map_err(ApiError::from_forge)?;
    server.notify_mirror_changed();
    Ok(Json(response))
}

async fn delete_github_mirror(
    State(server): State<Arc<Server>>,
    extensions: axum::http::Extensions,
) -> ApiResult<StatusCode> {
    require_forge_admin(&extensions, "delete the GitHub mirror")?;
    let deleted = blocking(&server, |server| server.delete_github_mirror_sync())
        .await
        .map_err(ApiError::from_forge)?;
    if deleted {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "GitHub mirror is not configured",
        ))
    }
}

async fn sync_github_mirror(
    State(server): State<Arc<Server>>,
    extensions: axum::http::Extensions,
    body: Bytes,
) -> ApiResult<Json<MirrorSyncResponse>> {
    require_forge_admin(&extensions, "sync the GitHub mirror")?;
    let request: MirrorSyncRequest = if body.iter().all(|byte| byte.is_ascii_whitespace()) {
        MirrorSyncRequest::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|error| ApiError::bad_request(format!("invalid JSON body: {error}")))?
    };
    let response = server
        .sync_github_mirror(true, request.force)
        .await
        .map_err(ApiError::from_forge)?;
    Ok(Json(response))
}

// ─── Handlers: events ─────────────────────────────────────────────────────────

/// Best-effort wake-ups. A slow reader misses versions rather than holding
/// the publisher up, which is safe precisely because the event carries no
/// data: the next read of `/api/heads` catches up on everything skipped.
async fn events(
    State(server): State<Arc<Server>>,
) -> Sse<impl Stream<Item = std::result::Result<Event, Infallible>>> {
    tracing::info!(rpc_method = "events", "watcher subscribed");
    // The stream owns the guard, so the count ends when the connection does.
    let subscriber = server.repository.metrics().event_subscriber();
    let stream =
        BroadcastStream::new(server.repository.subscribe_forge_events()).filter_map(move |event| {
            let _counted = &subscriber;
            async move {
                let event = event.ok()?;
                let (name, data) = match event {
                    ForgeEvent::HeadsUpdated { version } => {
                        let body = wire::HeadsEventBody { version };
                        ("heads", serde_json::to_string(&body).ok()?)
                    }
                    ForgeEvent::WorkspaceUpdated { .. } => {
                        ("workspace_updated", serde_json::to_string(&event).ok()?)
                    }
                    ForgeEvent::RepoLanded { .. } => {
                        ("repo_landed", serde_json::to_string(&event).ok()?)
                    }
                    ForgeEvent::CheckUpdated { .. } => {
                        ("check_updated", serde_json::to_string(&event).ok()?)
                    }
                };
                Some(Ok(Event::default().event(name).data(data)))
            }
        });

    Sse::new(stream).keep_alive(KeepAlive::default())
}

// ─── Helpers ──────────────────────────────────────────────────────────────────

/// The path segment as a kind, or the 400 that refuses it.
///
/// The answer is the canonical `&'static str` rather than a copy of the
/// segment, so a handler can keep one for its tracing lines and hand the same
/// one to `spawn_blocking` without cloning either.
fn validated_kind(kind: &str) -> ApiResult<&'static str> {
    wire::canonical_kind_name(kind)
        .ok_or_else(|| ApiError::bad_request(format!("unknown object kind: {kind}")))
}

fn parse_hex(hex: &str, what: &str) -> ApiResult<Vec<u8>> {
    from_hex(hex).map_err(|e| ApiError::bad_request(format!("{what} is not hex: {e}")))
}

fn id_and_bytes(header_name: &'static str, id: &[u8], body: Vec<u8>) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(wire::CONTENT_TYPE_OCTETS),
    );
    if let Ok(value) = HeaderValue::from_str(&to_hex(id)) {
        headers.insert(header_name, value);
    }
    (headers, body).into_response()
}

#[cfg(test)]
mod admission_tests {
    use super::*;
    use prost::Message as _;
    use std::time::Duration;
    use tower::ServiceExt as _;

    fn gated_request(
        uri: &'static str,
    ) -> (
        axum::http::Request<axum::body::Body>,
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let stream = futures::stream::once(async move {
            let _ = entered_tx.send(());
            let _ = release_rx.await;
            Ok::<_, Infallible>(Bytes::from_static(b"{}"))
        });
        let request = axum::http::Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from_stream(stream))
            .unwrap();
        (request, entered_rx, release_tx)
    }

    fn test_router(bodies: crate::BodyAdmission) -> (tempfile::TempDir, Router) {
        let directory = tempfile::tempdir().unwrap();
        let server = super::super::Server::new_with_faults_and_budget(
            directory.path().to_path_buf(),
            None,
            crate::auth::AuthMode::None,
            jj_tandem_repository::FaultPoints::inert(),
            Arc::new(jj_tandem_repository::StagingBudget::default()),
            bodies,
        )
        .unwrap();
        (directory, router(Arc::new(server)))
    }

    fn faulty_router(
        bodies: crate::BodyAdmission,
        faults: &Arc<jj_tandem_repository::FaultPoints>,
    ) -> (tempfile::TempDir, Router) {
        let (directory, server) = faulty_server(bodies, faults);
        (directory, router(server))
    }

    /// With a bucket of its own, and under these faults.
    fn faulty_server(
        bodies: crate::BodyAdmission,
        faults: &Arc<jj_tandem_repository::FaultPoints>,
    ) -> (tempfile::TempDir, Arc<Server>) {
        let directory = tempfile::tempdir().unwrap();
        let bucket = directory.path().join("bucket");
        let server = super::super::Server::new_with_faults_and_budget(
            directory.path().join("cache"),
            Some(bucket.to_str().unwrap()),
            crate::auth::AuthMode::None,
            Arc::clone(faults),
            Arc::new(jj_tandem_repository::StagingBudget::default()),
            bodies,
        )
        .unwrap();
        server.durably_initialize().unwrap();
        (directory, Arc::new(server))
    }

    async fn publish_child(router: Router, description: &str) -> StatusCode {
        let request = |method, uri: &str, body: axum::body::Body| {
            axum::http::Request::builder()
                .method(method)
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(body)
                .unwrap()
        };
        let heads_response = router
            .clone()
            .oneshot(request(
                axum::http::Method::GET,
                "/api/heads",
                axum::body::Body::empty(),
            ))
            .await
            .unwrap();
        let etag = heads_response.headers()[header::ETAG].clone();
        let heads_bytes = axum::body::to_bytes(heads_response.into_body(), usize::MAX)
            .await
            .unwrap();
        let heads: serde_json::Value = serde_json::from_slice(&heads_bytes).unwrap();
        let old = heads["heads"][0].as_str().unwrap();
        let operation_response = router
            .clone()
            .oneshot(request(
                axum::http::Method::GET,
                &format!("/api/ops/{old}"),
                axum::body::Body::empty(),
            ))
            .await
            .unwrap();
        let operation_bytes = axum::body::to_bytes(operation_response.into_body(), usize::MAX)
            .await
            .unwrap();
        let mut operation =
            jj_tandem_repository::protos::simple_op_store::Operation::decode(operation_bytes)
                .unwrap();
        operation.parents = vec![from_hex(old).unwrap()];
        operation.metadata.get_or_insert_default().description = description.to_owned();
        let upload = router
            .clone()
            .oneshot(request(
                axum::http::Method::POST,
                "/api/ops",
                axum::body::Body::from(operation.encode_to_vec()),
            ))
            .await
            .unwrap();
        assert_eq!(upload.status(), StatusCode::OK);
        let new_id = upload.headers()[wire::HEADER_OPERATION_ID]
            .to_str()
            .unwrap()
            .to_owned();
        let body = serde_json::to_vec(&serde_json::json!({
            "oldIds": [old], "newId": new_id, "workspaceId": ""
        }))
        .unwrap();
        let mut publish = request(
            axum::http::Method::POST,
            "/api/heads",
            axum::body::Body::from(body),
        );
        publish.headers_mut().insert(header::IF_MATCH, etag);
        router.oneshot(publish).await.unwrap().status()
    }

    #[tokio::test]
    async fn a_publish_that_no_host_could_restore_is_a_bad_request() {
        let (_directory, router) = test_router(crate::BodyAdmission::default());
        let send = |uri: &str, version: Option<&str>, body: Vec<u8>| {
            let mut request = axum::http::Request::builder()
                .method(axum::http::Method::POST)
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json");
            if let Some(version) = version {
                request = request.header(header::IF_MATCH, version);
            }
            let request = request.body(axum::body::Body::from(body)).unwrap();
            let router = router.clone();
            async move {
                let response = router.oneshot(request).await.unwrap();
                let status = response.status();
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                (status, String::from_utf8(body.to_vec()).unwrap())
            }
        };

        let publish = br#"{"oldIds": [], "newId": "00", "workspaceId": ""}"#;
        let (status, body) = send("/api/heads", Some("\"0\""), publish.to_vec()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("1 bytes instead of 64"), "{body}");

        let operation = jj_tandem_repository::protos::simple_op_store::Operation {
            view_id: vec![0; 64],
            ..Default::default()
        };
        let (status, body) = send("/api/ops", None, operation.encode_to_vec()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("operation has no parents"), "{body}");
    }

    async fn claim_writer(router: Router, holder: &str, ttl_seconds: u64) -> StatusCode {
        let body = serde_json::to_vec(&serde_json::json!({
            "holder": holder,
            "ttlSeconds": ttl_seconds,
        }))
        .unwrap();
        let request = axum::http::Request::builder()
            .method(axum::http::Method::POST)
            .uri("/api/workspaces/agent-a/writer")
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(body))
            .unwrap();
        router.oneshot(request).await.unwrap().status()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_blocked_wal_publish_does_not_block_another_router() {
        struct ReleaseWal(Arc<jj_tandem_repository::FaultPoints>);
        impl Drop for ReleaseWal {
            fn drop(&mut self) {
                self.0.release_wal_write();
            }
        }
        let temporary = tempfile::tempdir().unwrap();
        let bodies = crate::BodyAdmission::default();
        let faults = jj_tandem_repository::FaultPoints::inert();
        let make = |name: &str| {
            let cache = temporary.path().join(format!("{name}-cache"));
            let bucket = temporary.path().join(format!("{name}-bucket"));
            let server = super::super::Server::new_with_faults_and_budget(
                cache,
                Some(bucket.to_str().unwrap()),
                crate::auth::AuthMode::None,
                faults.clone(),
                Arc::new(jj_tandem_repository::StagingBudget::default()),
                bodies.clone(),
            )
            .unwrap();
            server.durably_initialize().unwrap();
            router(Arc::new(server))
        };
        let first = make("first");
        let second = make("second");
        assert_eq!(
            claim_writer(first.clone(), "healthy-daemon", 0).await,
            StatusCode::OK
        );
        faults.hold_next_wal_write();
        let release = ReleaseWal(faults.clone());
        let blocked = tokio::spawn(publish_child(first.clone(), "blocked"));
        tokio::task::spawn_blocking({
            let faults = faults.clone();
            move || faults.wait_for_held_wal_write()
        })
        .await
        .unwrap();
        assert_eq!(
            claim_writer(first.clone(), "healthy-daemon", 30).await,
            StatusCode::OK,
            "writer renewal must not wait for repository WAL work"
        );
        assert_eq!(
            claim_writer(first.clone(), "competing-daemon", 30).await,
            StatusCode::CONFLICT,
            "renewal must keep a competing daemon out while publish is gated"
        );
        let unrelated =
            tokio::time::timeout(Duration::from_secs(10), publish_child(second, "unrelated"))
                .await
                .expect("another repository did not durably acknowledge before gate release");
        assert_eq!(unrelated, StatusCode::OK);
        drop(release);
        assert_eq!(blocked.await.unwrap(), StatusCode::OK);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn writer_renewal_has_a_reserved_bounded_body_slot() {
        let bodies = crate::BodyAdmission::default();
        let (_directory, router) = test_router(bodies.clone());
        let (_other_directory, other) = test_router(bodies);
        let mut active = Vec::new();
        let mut releases = Vec::new();
        for service in [&router, &router, &other] {
            let (request, entered, release) = gated_request("/api/objects/file");
            let service = service.clone();
            active.push(tokio::spawn(async move { service.oneshot(request).await }));
            releases.push(release);
            entered.await.unwrap();
        }
        let (fourth, mut fourth_entered, fourth_release) = gated_request("/api/objects/file");
        let service = router.clone();
        let queued = tokio::spawn(async move { service.oneshot(fourth).await });
        tokio::task::yield_now().await;
        assert!(matches!(
            fourth_entered.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));

        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(1),
                claim_writer(router.clone(), "healthy-daemon", 30),
            )
            .await
            .expect("writer renewal waited behind general request bodies"),
            StatusCode::OK
        );

        for release in releases {
            let _ = release.send(());
        }
        for task in active {
            let _ = task.await;
        }
        tokio::time::timeout(Duration::from_secs(1), &mut fourth_entered)
            .await
            .unwrap()
            .unwrap();
        let _ = fourth_release.send(());
        let _ = queued.await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn three_wal_blocked_publishes_and_a_fourth_waiter_leave_renewal_available() {
        let temporary = tempfile::tempdir().unwrap();
        let bodies = crate::BodyAdmission::default();
        let mut faults = Vec::new();
        let mut routers = Vec::new();
        for index in 0..4 {
            let fault = jj_tandem_repository::FaultPoints::inert();
            let cache = temporary.path().join(format!("cache-{index}"));
            let bucket = temporary.path().join(format!("bucket-{index}"));
            let server = super::super::Server::new_with_faults_and_budget(
                cache,
                Some(bucket.to_str().unwrap()),
                crate::auth::AuthMode::None,
                fault.clone(),
                Arc::new(jj_tandem_repository::StagingBudget::default()),
                bodies.clone(),
            )
            .unwrap();
            server.durably_initialize().unwrap();
            faults.push(fault);
            routers.push(router(Arc::new(server)));
        }
        assert_eq!(
            claim_writer(routers[0].clone(), "healthy", 0).await,
            StatusCode::OK
        );
        let mut blocked = Vec::new();
        for (index, fault) in faults.iter().take(3).enumerate() {
            fault.hold_next_wal_write();
            blocked.push(tokio::spawn(publish_child(
                routers[index].clone(),
                "blocked",
            )));
        }
        struct ReleaseWals(Vec<Arc<jj_tandem_repository::FaultPoints>>);
        impl Drop for ReleaseWals {
            fn drop(&mut self) {
                for fault in &self.0 {
                    fault.release_wal_write();
                }
            }
        }
        let release = ReleaseWals(faults[..3].to_vec());
        for fault in faults.iter().take(3) {
            tokio::task::spawn_blocking({
                let fault = fault.clone();
                move || fault.wait_for_held_wal_write()
            })
            .await
            .unwrap();
        }
        let fourth = tokio::spawn(publish_child(routers[3].clone(), "waiting"));
        tokio::task::yield_now().await;
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(1),
                claim_writer(routers[0].clone(), "healthy", 30),
            )
            .await
            .expect("renewal waited behind saturated general body admission"),
            StatusCode::OK
        );
        assert_eq!(
            claim_writer(routers[0].clone(), "competitor", 30).await,
            StatusCode::CONFLICT
        );
        drop(release);
        for task in blocked {
            assert_eq!(task.await.unwrap(), StatusCode::OK);
        }
        assert_eq!(fourth.await.unwrap(), StatusCode::OK);
    }

    #[test]
    fn only_methods_with_decoded_request_bodies_need_a_permit() {
        assert!(requires_body_permit(&axum::http::Method::POST));
        assert!(requires_body_permit(&axum::http::Method::PUT));
        assert!(requires_body_permit(&axum::http::Method::PATCH));
        assert!(!requires_body_permit(&axum::http::Method::GET));
        assert!(!requires_body_permit(&axum::http::Method::HEAD));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn real_router_retains_body_permits_through_cancel_and_excludes_sse() {
        let bodies = crate::BodyAdmission::default();
        let mut directories = Vec::new();
        let mut faults = Vec::new();
        let mut routers = Vec::new();
        for _ in 0..4 {
            let directory = tempfile::tempdir().unwrap();
            let fault = jj_tandem_repository::FaultPoints::inert();
            let server = super::super::Server::new_with_faults_and_budget(
                directory.path().to_path_buf(),
                None,
                crate::auth::AuthMode::None,
                fault.clone(),
                Arc::new(jj_tandem_repository::StagingBudget::default()),
                bodies.clone(),
            )
            .unwrap();
            directories.push(directory);
            faults.push(fault);
            routers.push(router(Arc::new(server)));
        }
        let request = |entered: tokio::sync::oneshot::Sender<()>,
                       release: tokio::sync::oneshot::Receiver<()>| {
            let stream = futures::stream::once(async move {
                let _ = entered.send(());
                let _ = release.await;
                Ok::<_, Infallible>(Bytes::from_static(b"body"))
            });
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/objects/file")
                .body(axum::body::Body::from_stream(stream))
                .unwrap()
        };

        let mut releases = Vec::new();
        let mut active = Vec::new();
        for index in 0..3 {
            faults[index].hold_next_object_write();
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            releases.push(release_tx);
            let router = routers[index].clone();
            active.push(tokio::spawn(async move {
                router.oneshot(request(entered_tx, release_rx)).await
            }));
            entered_rx.await.unwrap();
        }

        let sse = axum::http::Request::builder()
            .uri("/api/events")
            .body(axum::body::Body::empty())
            .unwrap();
        let response =
            tokio::time::timeout(Duration::from_secs(1), routers[3].clone().oneshot(sse))
                .await
                .expect("SSE must not wait for body admission")
                .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let (fourth_entered_tx, mut fourth_entered_rx) = tokio::sync::oneshot::channel();
        let (fourth_release_tx, fourth_release_rx) = tokio::sync::oneshot::channel();
        let fourth_router = routers[3].clone();
        let fourth = tokio::spawn(async move {
            fourth_router
                .oneshot(request(fourth_entered_tx, fourth_release_rx))
                .await
        });
        tokio::task::yield_now().await;
        assert!(matches!(
            fourth_entered_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        active[0].abort();
        let _ = (&mut active[0]).await;
        assert!(
            matches!(
                fourth_entered_rx.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ),
            "client cancellation released a live body charge"
        );
        releases.remove(0).send(()).unwrap();
        faults[0].release_object_write();
        tokio::time::timeout(Duration::from_secs(1), &mut fourth_entered_rx)
            .await
            .expect("fourth body should be polled after actual work releases capacity")
            .unwrap();
        let _ = fourth_release_tx.send(());
        for (index, release) in releases.into_iter().enumerate() {
            let _ = release.send(());
            faults[index + 1].release_object_write();
        }
        let _ = fourth.await;
        for task in active.into_iter().skip(1) {
            let _ = task.await;
        }
        drop(directories);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cancelled_post_and_delete_retain_repo_lease_guard_while_sse_releases_it() {
        let directory = tempfile::tempdir().unwrap();
        let fault = jj_tandem_repository::FaultPoints::inert();
        let server = Arc::new(
            super::super::Server::new_with_faults_and_budget(
                directory.path().to_path_buf(),
                None,
                crate::auth::AuthMode::None,
                fault.clone(),
                Arc::new(jj_tandem_repository::StagingBudget::default()),
                crate::BodyAdmission::default(),
            )
            .unwrap(),
        );
        let real_router = router(Arc::clone(&server));

        // 1. POST /api/objects/file (Bytes extractor consumes Request).
        let post_token = Arc::new(());
        fault.hold_next_object_write();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let mut post_req = axum::http::Request::builder()
            .method("POST")
            .uri("/api/objects/file")
            .body(axum::body::Body::from_stream(futures::stream::once(
                async move {
                    let _ = entered_tx.send(());
                    let _ = release_rx.await;
                    Ok::<_, Infallible>(Bytes::from_static(b"leased-body"))
                },
            )))
            .unwrap();
        post_req.extensions_mut().insert(RepoLeaseGuard(
            Arc::clone(&post_token) as Arc<dyn std::any::Any + Send + Sync>
        ));
        let mut post_task = tokio::spawn({
            let router = real_router.clone();
            async move { router.oneshot(post_req).await }
        });
        entered_rx.await.unwrap();
        post_task.abort();
        let _ = (&mut post_task).await;
        assert!(
            Arc::strong_count(&post_token) > 1,
            "client cancel dropped RepoLeaseGuard before POST worker finished"
        );
        let _ = release_tx.send(());
        fault.release_object_write();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while Arc::strong_count(&post_token) > 1 {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // 2. DELETE route through require_authority (bypasses body_permit).
        let del_token = Arc::new(());
        let (del_entered_tx, del_entered_rx) = tokio::sync::oneshot::channel();
        let (del_release_tx, del_release_rx) = tokio::sync::oneshot::channel();
        let del_entered = Arc::new(tokio::sync::Mutex::new(Some(del_entered_tx)));
        let del_release = Arc::new(tokio::sync::Mutex::new(Some(del_release_rx)));
        let del_router = axum::Router::new()
            .route(
                "/api/bookmarks/slow",
                axum::routing::delete(move || {
                    let del_entered = Arc::clone(&del_entered);
                    let del_release = Arc::clone(&del_release);
                    async move {
                        if let Some(tx) = del_entered.lock().await.take() {
                            let _ = tx.send(());
                        }
                        if let Some(rx) = del_release.lock().await.take() {
                            let _ = rx.await;
                        }
                        StatusCode::NO_CONTENT
                    }
                }),
            )
            .route_layer(axum::middleware::from_fn_with_state(
                Arc::clone(&server),
                require_authority,
            ));
        let mut del_req = axum::http::Request::builder()
            .method("DELETE")
            .uri("/api/bookmarks/slow")
            .body(axum::body::Body::empty())
            .unwrap();
        del_req.extensions_mut().insert(RepoLeaseGuard(
            Arc::clone(&del_token) as Arc<dyn std::any::Any + Send + Sync>
        ));
        let mut del_task = tokio::spawn(async move { del_router.oneshot(del_req).await });
        del_entered_rx.await.unwrap();
        del_task.abort();
        let _ = (&mut del_task).await;
        assert!(
            Arc::strong_count(&del_token) > 1,
            "client cancel dropped RepoLeaseGuard before DELETE handler finished"
        );
        let _ = del_release_tx.send(());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while Arc::strong_count(&del_token) > 1 {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // 3. GET /api/events excludes RepoLeaseGuard so SSE never blocks deletion.
        let sse_token = Arc::new(());
        let mut sse_req = axum::http::Request::builder()
            .method("GET")
            .uri("/api/events")
            .body(axum::body::Body::empty())
            .unwrap();
        sse_req.extensions_mut().insert(RepoLeaseGuard(
            Arc::clone(&sse_token) as Arc<dyn std::any::Any + Send + Sync>
        ));
        let sse_resp = real_router.oneshot(sse_req).await.unwrap();
        assert_eq!(sse_resp.status(), StatusCode::OK);
        assert_eq!(
            Arc::strong_count(&sse_token),
            1,
            "SSE response must not retain RepoLeaseGuard"
        );
        drop(sse_resp);
    }

    /// Waiting publishes hold only the memory that their bodies take. The queue
    /// has an end, and a refusal says when to come again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_full_publish_queue_refuses_with_a_time_and_delays_no_other_repository() {
        const LANDS: usize = 200;
        let bodies = crate::BodyAdmission::default();
        let faults = jj_tandem_repository::FaultPoints::inert();
        let (_first_directory, first) = faulty_router(bodies.clone(), &faults);
        let (_other_directory, other) = test_router(bodies);

        let held = hold_a_publish(&first, &faults).await;
        // Not of a workspace: such lands wait for each other before the queue.
        let land = r#"{"source":"nobody"}"#;
        let request = || {
            axum::http::Request::post("/api/land")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CONTENT_LENGTH, land.len())
                .body(axum::body::Body::from(land))
                .unwrap()
        };
        let mut lands = tokio::task::JoinSet::new();
        for _ in 0..LANDS {
            let router = first.clone();
            let request = request();
            lands.spawn(async move { router.oneshot(request).await.unwrap() });
        }
        // The group is held, so the first answers are the refusals.
        let refusal = lands.join_next().await.unwrap().unwrap();
        assert_eq!(refusal.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(refusal.headers()[header::RETRY_AFTER], "1");
        assert_eq!(publish_child(other, "other").await, StatusCode::OK);

        faults.release_wal_write();
        assert_eq!(held.await.unwrap(), StatusCode::OK);
        let mut answers = lands.join_all().await;
        answers.retain(|answer| answer.status() != StatusCode::SERVICE_UNAVAILABLE);
        assert!(answers.len() >= 100, "{} waited", answers.len());
        for answer in answers {
            assert!(answer.status().is_client_error(), "{}", answer.status());
        }
        assert_eq!(publish_child(first, "after").await, StatusCode::OK);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn queued_publishes_do_not_monopolize_body_permits_across_repositories() {
        // Room for four bodies of any size.
        let bodies = crate::BodyAdmission {
            bodies: Arc::new(tokio::sync::Semaphore::new(
                4 * crate::LARGEST_BODY as usize,
            )),
        };
        let (_first_dir, first) = test_router(bodies.clone());
        let (_other_dir, other) = test_router(bodies.clone());
        let (_last_dir, last) = test_router(bodies);

        let (active_request, active_entered, active_release) = gated_request("/api/heads");
        let active_router = first.clone();
        let active = tokio::spawn(async move { active_router.oneshot(active_request).await });
        active_entered.await.unwrap();

        let mut queued = Vec::new();
        let mut queued_entered = Vec::new();
        let mut queued_releases = Vec::new();
        for _ in 0..3 {
            let (request, entered, release) = gated_request("/api/heads");
            let router = first.clone();
            queued.push(tokio::spawn(async move { router.oneshot(request).await }));
            queued_entered.push(entered);
            queued_releases.push(release);
        }
        tokio::task::yield_now().await;
        for entered in &mut queued_entered {
            assert!(matches!(
                entered.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ));
        }

        let mut unrelated = Vec::new();
        let mut unrelated_releases = Vec::new();
        for router in [&other, &other, &last] {
            let (request, entered, release) = gated_request("/api/objects/file");
            let router = router.clone();
            unrelated.push(tokio::spawn(async move { router.oneshot(request).await }));
            unrelated_releases.push(release);
            tokio::time::timeout(Duration::from_secs(1), entered)
                .await
                .expect("another repository should retain the three free body permits")
                .unwrap();
        }

        for release in unrelated_releases {
            let _ = release.send(());
        }
        for task in unrelated {
            let _ = task.await;
        }
        let _ = active_release.send(());
        let _ = active.await;
        for release in queued_releases {
            let _ = release.send(());
        }
        for task in queued {
            let _ = task.await;
        }
    }

    /// Start a publish and stop it at the bucket.
    async fn hold_a_publish(
        router: &Router,
        faults: &Arc<jj_tandem_repository::FaultPoints>,
    ) -> tokio::task::JoinHandle<StatusCode> {
        faults.hold_next_wal_write();
        let held = tokio::spawn(publish_child(router.clone(), "held"));
        let wait = Arc::clone(faults);
        tokio::task::spawn_blocking(move || wait.wait_for_held_wal_write())
            .await
            .unwrap();
        held
    }

    /// The publishes that wait for two slow repositories hold no memory for
    /// request bodies.
    #[tokio::test(flavor = "multi_thread")]
    async fn full_queues_of_two_repositories_delay_no_third_one() {
        let bodies = crate::BodyAdmission::default();
        let faults = [0, 1].map(|_| jj_tandem_repository::FaultPoints::inert());
        let slow = [0, 1].map(|at| faulty_router(bodies.clone(), &faults[at]));
        let (_directory, third) = test_router(bodies);
        let mut work = tokio::task::JoinSet::new();
        for (faults, (_, router)) in faults.iter().zip(&slow) {
            let held = hold_a_publish(router, faults).await;
            let mut lands = tokio::task::JoinSet::new();
            for number in 0..200 {
                let land = format!(r#"{{"source":"workspace:w{number}"}}"#);
                let request = axum::http::Request::post("/api/land")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::CONTENT_LENGTH, land.len())
                    .body(axum::body::Body::from(land))
                    .unwrap();
                let router = router.clone();
                lands.spawn(async move { router.oneshot(request).await.unwrap().status() });
            }
            // The first refusal comes when this caller has its share of the queue.
            let refusal = lands.join_next().await.unwrap().unwrap();
            assert_eq!(refusal, StatusCode::SERVICE_UNAVAILABLE);
            work.spawn(async move {
                lands.join_all().await;
                held.await.unwrap();
            });
        }
        let answer = publish_child(third, "third");
        let answer = tokio::time::timeout(Duration::from_secs(5), answer).await;
        // Before the assertion, or the threads would wait for ever.
        faults.iter().for_each(|faults| faults.release_wal_write());
        work.join_all().await;
        assert_eq!(answer, Ok(StatusCode::OK));
    }

    /// A repository has only a part of the places for waiting publishes, and
    /// each request gives its place back.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_repository_past_its_places_is_refused_before_its_body_is_read() {
        let share = jj_tandem_repository::PUBLISH_PLACES / 2;
        let (_directory, router) = test_router(crate::BodyAdmission::default());
        let mut releases = Vec::new();
        let mut waiting = tokio::task::JoinSet::new();
        let refusal = loop {
            let (request, mut entered, release) = gated_request("/api/bookmarks/b");
            let router = router.clone();
            waiting.spawn(async move {
                let answer = router.oneshot(request).await.unwrap();
                (answer, entered.try_recv().is_ok())
            });
            releases.push(release);
            // The refused one is not always the one that was sent last.
            if releases.len() > share {
                let (refusal, was_read) = waiting.join_next().await.unwrap().unwrap();
                assert!(!was_read);
                break refusal;
            }
        };
        assert_eq!(refusal.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(refusal.headers()[header::RETRY_AFTER], "1");
        assert_eq!(waiting.len(), share);
        drop(releases);
        waiting.join_all().await;
        assert_eq!(publish_child(router, "after").await, StatusCode::OK);
    }

    #[test]
    fn the_changes_of_the_heads_wait_for_a_group() {
        for (method, path, expected) in [
            (Method::POST, "/api/heads", BodyUse::Publish),
            (Method::POST, "/api/publish", BodyUse::Publish),
            (Method::POST, "/api/land", BodyUse::Publish),
            (Method::POST, "/api/compact", BodyUse::Publish),
            (Method::POST, "/api/bookmarks/b", BodyUse::Publish),
            (Method::POST, "/api/bookmarks/a/writer", BodyUse::Publish),
            (Method::DELETE, "/api/bookmarks/b", BodyUse::Publish),
            (
                Method::POST,
                "/api/workspaces/w/writer",
                BodyUse::WriterControl,
            ),
            (Method::GET, "/api/workspaces/w/writer", BodyUse::Other),
            (Method::GET, "/api/bookmarks/b", BodyUse::Other),
            (Method::DELETE, "/api/heads", BodyUse::Other),
            (Method::POST, "/api/objects/file", BodyUse::Other),
        ] {
            assert_eq!(body_use(&method, path), expected, "{method} {path}");
        }
    }

    /// Such a body stays in memory after its permits went back.
    #[tokio::test]
    async fn a_waiting_publish_keeps_a_body_of_one_mebibyte_at_most() {
        let (_directory, router) = test_router(crate::BodyAdmission::default());
        let limit = 1024 * 1024;
        for (length, is_too_large) in [(limit, false), (limit + 1, true)] {
            for path in ["/api/heads", "/api/bookmarks/b", "/api/land"] {
                let request = axum::http::Request::post(path)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(axum::body::Body::from(vec![b' '; length]))
                    .unwrap();
                let status = router.clone().oneshot(request).await.unwrap().status();
                let refused = status == StatusCode::PAYLOAD_TOO_LARGE;
                assert_eq!(refused, is_too_large, "{path} {length} {status}");
            }
        }
    }

    #[tokio::test]
    async fn streams_and_publishes_do_not_wait_for_each_other() {
        let history = history_stream::HistoryRequest::default().encode();
        let objects = object_stream::encode_request(&[object_stream::ObjectKey {
            kind: object_stream::ObjectKind::File,
            id: [1; 20],
        }]);
        let streams = [
            (crate::history_stream::PATH, history),
            (crate::object_stream::PATH, objects),
        ];
        let ask = |router: &Router, path: &str, body: axum::body::Body| {
            let request = axum::http::Request::post(path).body(body).unwrap();
            router.clone().oneshot(request)
        };

        let no_memory = crate::BodyAdmission {
            bodies: Arc::new(tokio::sync::Semaphore::new(0)),
        };
        let (_directory, router) = test_router(no_memory);
        for (path, body) in &streams {
            let answer = ask(&router, path, body.clone().into());
            let answer = tokio::time::timeout(Duration::from_secs(5), answer).await;
            let answer = answer.expect("a stream needs none").unwrap();
            assert_eq!(answer.status(), StatusCode::OK, "{path}");
        }

        let (_directory, router) = test_router(crate::BodyAdmission::default());
        let mut all_places = Vec::new();
        for (path, _) in &streams {
            for _ in 0..crate::streaming::MAX_ACTIVE_STREAMS {
                let endless = futures::stream::pending::<Result<Bytes, Infallible>>();
                let endless = axum::body::Body::from_stream(endless);
                let mut stream = Box::pin(ask(&router, path, endless));
                assert!(futures::poll!(stream.as_mut()).is_pending());
                all_places.push(stream);
            }
            let refused = ask(&router, path, axum::body::Body::empty()).await.unwrap();
            assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
        }
        let publish = publish_child(router, "beside");
        let publish = tokio::time::timeout(Duration::from_secs(5), publish).await;
        assert_eq!(publish, Ok(StatusCode::OK));
    }

    /// A body without a `Content-Length` can take a third of the memory, but not
    /// while its publish waits.
    #[tokio::test(flavor = "multi_thread")]
    async fn waiting_publishes_without_a_length_delay_no_other_repository() {
        let bodies = crate::BodyAdmission::default();
        let faults = jj_tandem_repository::FaultPoints::inert();
        let (_slow_directory, slow) = faulty_router(bodies.clone(), &faults);
        let (_directory, other) = test_router(bodies);
        let held = hold_a_publish(&slow, &faults).await;
        let mut work = tokio::task::JoinSet::new();
        for number in 0..3 {
            let (entered, was_read) = tokio::sync::oneshot::channel();
            let body = futures::stream::once(async move {
                let _ = entered.send(());
                let land = format!(r#"{{"source":"workspace:w{number}"}}"#);
                Ok::<_, Infallible>(Bytes::from(land))
            });
            let request = axum::http::Request::post("/api/land")
                .header(header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from_stream(body))
                .unwrap();
            let router = slow.clone();
            work.spawn(async move { router.oneshot(request).await.unwrap() });
            was_read.await.unwrap();
        }
        let answer = publish_child(other, "other");
        let answer = tokio::time::timeout(Duration::from_secs(5), answer).await;
        faults.release_wal_write();
        work.join_all().await;
        assert_eq!(held.await.unwrap(), StatusCode::OK);
        assert_eq!(answer, Ok(StatusCode::OK));
    }

    /// A land waits for its group and holds the lock of its workspace. The saves
    /// of this workspace wait for the lock with their bodies in memory.
    #[tokio::test(flavor = "multi_thread")]
    async fn saves_that_wait_for_a_land_delay_no_other_repository() {
        let bodies = crate::BodyAdmission::default();
        let faults = jj_tandem_repository::FaultPoints::inert();
        let (_slow_directory, slow_server) = faulty_server(bodies.clone(), &faults);
        let slow = router(Arc::clone(&slow_server));
        let (_directory, other) = test_router(bodies);
        let send = |path: &str, body: &'static str| {
            let (entered, was_read) = tokio::sync::oneshot::channel();
            let body = futures::stream::once(async move {
                let _ = entered.send(());
                Ok::<_, Infallible>(Bytes::from_static(body.as_bytes()))
            });
            let request = axum::http::Request::post(path)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from_stream(body))
                .unwrap();
            let router = slow.clone();
            let answer = async move { router.oneshot(request).await.unwrap().status() };
            (answer, was_read)
        };
        let save = |content| send("/api/workspaces/w1/snapshot", content);
        let first = r#"{"description":"d","changes":[{"path":"a","action":"upsert","contentBase64":"YQ=="}]}"#;
        let second = r#"{"description":"e","changes":[{"path":"b","action":"upsert","contentBase64":"Yg=="}]}"#;
        assert_eq!(save(first).0.await, StatusCode::OK);
        let held = hold_a_publish(&slow, &faults).await;
        let (land, _) = send("/api/land", r#"{"source":"workspace:w1"}"#);
        let land = tokio::spawn(land);
        // A land in the queue has the lock. One whose body was read may not have
        // it yet, and a save that comes first ends and gives its memory back.
        let queued = "tandem_publish_queued{repository=\"single\"} 1\n";
        let metrics = slow_server.repository.metrics();
        while !metrics.render(slow_server.sample(true)).contains(queued) {
            assert!(!land.is_finished(), "the land does not wait");
            tokio::task::yield_now().await;
        }
        let mut work = tokio::task::JoinSet::new();
        for _ in 0..2 {
            let (save, was_read) = save(second);
            work.spawn(save);
            was_read.await.unwrap();
        }
        let (last, mut last_was_read) = save(second);
        work.spawn(last);
        let answer = publish_child(other, "other");
        let answer = tokio::time::timeout(Duration::from_secs(5), answer).await;
        let is_last_read = last_was_read.try_recv().is_ok();
        faults.release_wal_write();
        let saves = work.join_all().await;
        assert_eq!(saves, [StatusCode::OK; 3]);
        assert_eq!(land.await.unwrap(), StatusCode::OK);
        assert_eq!(held.await.unwrap(), StatusCode::OK);
        assert_eq!(answer, Ok(StatusCode::OK));
        assert!(!is_last_read, "the memory of the repository is full");
    }

    /// Each route that waits in the lane gives the memory back before.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_waiting_publish_holds_no_memory_for_its_body() {
        let content = r#"{"description":"d","changes":[{"path":"a","action":"upsert","contentBase64":"YQ=="}]}"#;
        for (path, body) in [
            ("/api/land", r#"{"source":"workspace:w"}"#),
            ("/api/bookmarks/b", r#"{"rev":"@"}"#),
            ("/api/compact", "{}"),
        ] {
            let bodies = crate::BodyAdmission::default();
            let faults = jj_tandem_repository::FaultPoints::inert();
            let (_directory, router) = faulty_router(bodies.clone(), &faults);
            let send = |path: &str, body: Body| {
                let request = axum::http::Request::post(path)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(body)
                    .unwrap();
                router.clone().oneshot(request)
            };
            let save = send("/api/workspaces/w/snapshot", content.into()).await;
            assert_eq!(save.unwrap().status(), StatusCode::OK);
            let held = hold_a_publish(&router, &faults).await;
            let (entered, was_read) = tokio::sync::oneshot::channel();
            let body = futures::stream::once(async move {
                let _ = entered.send(());
                Ok::<_, Infallible>(Bytes::from_static(body.as_bytes()))
            });
            let waiting = tokio::spawn(send(path, Body::from_stream(body)));
            was_read.await.unwrap();
            let all = bodies.bodies.acquire_many(crate::BODY_UNITS as u32);
            let is_free = tokio::time::timeout(Duration::from_secs(5), all)
                .await
                .is_ok();
            let is_waiting = !waiting.is_finished();
            faults.release_wal_write();
            assert_eq!(held.await.unwrap(), StatusCode::OK);
            let answer = waiting.await.unwrap().unwrap().status();
            assert!(answer.is_success(), "{path} {answer}");
            assert!(is_waiting, "{path} does not wait");
            assert!(is_free, "{path} keeps the memory");
        }
    }

    /// One byte each `pause`, for ever.
    fn trickle(path: &str, pause: Duration) -> axum::extract::Request {
        let bytes = futures::stream::repeat(()).then(move |()| async move {
            tokio::time::sleep(pause).await;
            Ok::<_, Infallible>(Bytes::from_static(b"x"))
        });
        axum::http::Request::post(path)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from_stream(bytes))
            .unwrap()
    }

    const ROUTES_WITH_A_BODY: [&str; 5] = [
        "/api/objects/file",
        "/api/workspaces/w/snapshot",
        "/api/publish",
        "/api/land",
        "/api/workspaces/w/writer",
    ];

    #[tokio::test(start_paused = true)]
    async fn a_body_that_sends_nothing_ends_and_gives_its_memory_back() {
        for path in ROUTES_WITH_A_BODY {
            let bodies = crate::BodyAdmission::default();
            let (_directory, router) = test_router(bodies.clone());
            let started = tokio::time::Instant::now();
            let answer = router.clone().oneshot(trickle(path, BODY_IDLE * 2));
            let answer = answer.await.unwrap();
            assert_eq!(answer.status(), StatusCode::REQUEST_TIMEOUT, "{path}");
            assert_eq!(started.elapsed().as_secs(), BODY_IDLE.as_secs(), "{path}");
            assert_eq!(bodies.bodies.available_permits(), crate::BODY_UNITS);
            assert_eq!(claim_writer(router, "next", 30).await, StatusCode::OK);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_body_that_goes_on_has_the_time_that_it_needs() {
        let (_directory, router) = test_router(crate::BodyAdmission::default());
        let started = tokio::time::Instant::now();
        let slow = trickle("/api/objects/file", BODY_IDLE - Duration::from_secs(1));
        let slow = slow.map(|body| Body::from_stream(body.into_data_stream().take(10)));
        let answer = router.oneshot(slow).await.unwrap();
        assert_eq!(answer.status(), StatusCode::OK);
        assert_eq!(started.elapsed(), 10 * (BODY_IDLE - Duration::from_secs(1)));
    }

    /// Silent or slow callers of one repository hurt only this one, and the
    /// silent ones only for the idle time.
    #[tokio::test(start_paused = true)]
    async fn slow_bodies_of_one_repository_delay_no_other() {
        for pause in [BODY_IDLE - Duration::from_secs(1), BODY_IDLE * 2] {
            let bodies = crate::BodyAdmission::default();
            let (_slow_directory, slow) = test_router(bodies.clone());
            let (_directory, other) = test_router(bodies.clone());
            let mut work = tokio::task::JoinSet::new();
            for path in ROUTES_WITH_A_BODY.repeat(3) {
                work.spawn(slow.clone().oneshot(trickle(path, pause)));
            }
            // All of them have the places that they can get.
            tokio::time::sleep(Duration::from_secs(1)).await;
            let free = crate::BODY_UNITS - crate::REPOSITORY_BODY_UNITS;
            assert_eq!(bodies.bodies.available_permits(), free);

            let started = tokio::time::Instant::now();
            assert_eq!(claim_writer(other.clone(), "w", 30).await, StatusCode::OK);
            assert_eq!(publish_child(other, "other").await, StatusCode::OK);
            assert!(started.elapsed() < Duration::from_secs(1), "{pause:?}");
            if pause > BODY_IDLE {
                assert_eq!(publish_child(slow, "own").await, StatusCode::OK);
                assert_eq!(work.join_all().await.len(), 15);
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_bucket_outage_is_a_503_with_a_time() {
        let faults = jj_tandem_repository::FaultPoints::inert();
        let (directory, router) = faulty_router(crate::BodyAdmission::default(), &faults);
        let send = |uri: &str, body: &'static str| {
            let request = axum::http::Request::post(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(body))
                .unwrap();
            let router = router.clone();
            async move { router.oneshot(request).await.unwrap() }
        };
        let snapshot = r#"{"description":"d","changes":[{"path":"a","action":"upsert","contentBase64":"YQ=="}]}"#;
        let requests = [
            ("/api/workspaces/w/snapshot", snapshot),
            ("/api/land", r#"{"source":"workspace:w"}"#),
            ("/api/bookmarks/release", r#"{"rev":"@"}"#),
        ];
        let (bucket, away) = (
            directory.path().join("bucket"),
            directory.path().join("away"),
        );
        for (uri, body) in requests {
            // A file in the place of the directory fails each read and write.
            std::fs::rename(&bucket, &away).unwrap();
            std::fs::write(&bucket, "").unwrap();
            let outage = send(uri, body).await;
            std::fs::remove_file(&bucket).unwrap();
            std::fs::rename(&away, &bucket).unwrap();
            assert_eq!(outage.status(), StatusCode::SERVICE_UNAVAILABLE, "{uri}");
            assert_eq!(outage.headers()[header::RETRY_AFTER], "1", "{uri}");
            assert_eq!(send(uri, body).await.status(), StatusCode::OK, "{uri}");
        }
        faults.fail_wal_writes(1);
        let status = publish_child(router.clone(), "outage").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(publish_child(router, "after").await, StatusCode::OK);
    }
}

#[cfg(test)]
mod auth_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Method, Request};
    use tower::ServiceExt as _;

    fn request(method: Method, uri: &str, body: Body, actor: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(actor) = actor {
            builder = builder.header("x-tandem-as", actor);
        }
        builder.body(body).unwrap()
    }

    #[tokio::test]
    async fn readonly_authority_reads_but_rejects_every_mutation_route() {
        let directory = tempfile::tempdir().unwrap();
        let server = super::super::Server::new_with_faults_and_budget(
            directory.path().to_path_buf(),
            None,
            crate::auth::AuthMode::None,
            jj_tandem_repository::FaultPoints::inert(),
            Arc::new(jj_tandem_repository::StagingBudget::default()),
            crate::BodyAdmission::default(),
        )
        .unwrap();
        let app = router(Arc::new(server));

        for uri in ["/api/info", "/api/heads"] {
            let response = app
                .clone()
                .oneshot(request(Method::GET, uri, Body::empty(), Some("readonly")))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "GET {uri}");
        }
        let sse = app
            .clone()
            .oneshot(request(
                Method::GET,
                "/api/events",
                Body::empty(),
                Some("readonly"),
            ))
            .await
            .unwrap();
        assert_eq!(sse.status(), StatusCode::OK);

        let mutating = [
            ("/api/objects/file", "file bytes"),
            ("/api/objects:batch", ""),
            ("/api/ops", ""),
            ("/api/ops:upload", ""),
            ("/api/views", ""),
            ("/api/heads", "{}"),
            ("/api/publish", ""),
            ("/api/workspaces/agent-a/writer", "{}"),
        ];
        for (uri, body) in mutating {
            let response = app
                .clone()
                .oneshot(request(
                    Method::POST,
                    uri,
                    Body::from(body),
                    Some("readonly"),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "POST {uri}");
        }

        // A workspace authority is still allowed to reach its own writer route.
        let response = app
            .oneshot(request(
                Method::POST,
                "/api/workspaces/agent-a/writer",
                Body::from(r#"{"holder":"daemon"}"#),
                Some("workspace:agent-a"),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
}

#[cfg(test)]
mod forge_v2_tests {
    use prost::Message as _;

    use super::*;
    use axum::body::Body;
    use axum::http::{Method, Request};
    use jj_tandem_protocol::forge::CheckStatus;
    use tower::ServiceExt as _;

    fn test_app() -> (tempfile::TempDir, Router) {
        test_app_with(crate::auth::AuthMode::None)
    }

    fn test_app_with(auth_mode: crate::auth::AuthMode) -> (tempfile::TempDir, Router) {
        let (directory, server) = test_server(auth_mode);
        (directory, router(server))
    }

    fn test_server(auth_mode: crate::auth::AuthMode) -> (tempfile::TempDir, Arc<Server>) {
        let directory = tempfile::tempdir().unwrap();
        let bucket = directory.path().join("bucket");
        let repo = directory.path().join("repo");
        std::fs::create_dir_all(&bucket).unwrap();
        let server = super::super::Server::new_with_faults_and_budget(
            repo,
            Some(bucket.to_string_lossy().as_ref()),
            auth_mode,
            jj_tandem_repository::FaultPoints::inert(),
            Arc::new(jj_tandem_repository::StagingBudget::default()),
            crate::BodyAdmission::default(),
        )
        .unwrap();
        server.durably_initialize().unwrap();
        (directory, Arc::new(server))
    }

    fn json_body(value: serde_json::Value) -> Body {
        Body::from(serde_json::to_vec(&value).unwrap())
    }

    fn request(method: Method, uri: &str, body: Body, actor: Option<&str>) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(actor) = actor {
            builder = builder.header("x-tandem-as", actor);
        }
        builder.body(body).unwrap()
    }

    async fn call(
        app: &Router,
        method: Method,
        uri: &str,
        body: Body,
        actor: Option<&str>,
    ) -> (StatusCode, HeaderMap, Bytes) {
        let response = app
            .clone()
            .oneshot(request(method, uri, body, actor))
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, headers, bytes)
    }

    async fn seed_default_workspace(app: &Router) {
        let body = serde_json::json!({
            "description": "seed",
            "changes": [{
                "path": "hello.txt",
                "action": "upsert",
                "contentBase64": "aGVsbG8K"
            }]
        });
        let (status, _, bytes) = call(
            app,
            Method::POST,
            "/api/workspaces/default/snapshot",
            json_body(body),
            None,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "seed snapshot failed: {}",
            String::from_utf8_lossy(&bytes)
        );
    }

    #[tokio::test]
    async fn ci_identity_reports_and_lists_checks_while_readonly_and_workspace_are_denied() {
        let (_directory, app) = test_app();
        let snapshot_body = serde_json::json!({
            "description": "seed",
            "changes": [{
                "path": "hello.txt",
                "action": "upsert",
                "contentBase64": "aGVsbG8K"
            }]
        });
        let (status, _, bytes) = call(
            &app,
            Method::POST,
            "/api/workspaces/ws/snapshot",
            json_body(snapshot_body),
            None,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "snapshot failed: {}",
            String::from_utf8_lossy(&bytes)
        );
        let snapshot: SnapshotResponse = serde_json::from_slice(&bytes).unwrap();

        let report = serde_json::json!({
            "name": "lint",
            "changeId": snapshot.change_id,
            "commitId": snapshot.commit_id,
            "status": "passed"
        });
        let (status, _, bytes) = call(
            &app,
            Method::POST,
            "/api/checks",
            json_body(report.clone()),
            Some("ci"),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "report check failed: {}",
            String::from_utf8_lossy(&bytes)
        );
        let run: CheckRun = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(run.name, "lint");
        assert_eq!(run.reporter, "local:ci");
        assert_eq!(run.status, CheckStatus::Passed);
        assert_eq!(run.change_id, snapshot.change_id);
        assert_eq!(run.commit_id, snapshot.commit_id);

        let (status, _, bytes) = call(
            &app,
            Method::GET,
            "/api/checks?rev=workspace:ws",
            Body::empty(),
            Some("readonly"),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "list checks failed: {}",
            String::from_utf8_lossy(&bytes)
        );
        let listed: ListChecksResponse = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(listed.checks.len(), 1);
        assert_eq!(listed.checks[0].name, "lint");
        assert_eq!(listed.checks[0].reporter, "local:ci");

        // The right to report a check is no right to change the repository.
        let (status, _, _) = call(
            &app,
            Method::POST,
            "/api/heads",
            json_body(serde_json::json!({})),
            Some("ci"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        for actor in ["readonly", "workspace:agent-a"] {
            let (status, _, bytes) = call(
                &app,
                Method::POST,
                "/api/checks",
                json_body(report.clone()),
                Some(actor),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "report as {actor}: {}",
                String::from_utf8_lossy(&bytes)
            );
        }
    }

    #[tokio::test]
    async fn openapi_json_is_available_from_repository_router() {
        let (_directory, app) = test_app();
        let (status, _, bytes) =
            call(&app, Method::GET, "/api/openapi.json", Body::empty(), None).await;
        assert_eq!(status, StatusCode::OK);
        let doc: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(doc["openapi"], "3.1.0");
        for path in [
            "/api/land",
            "/api/checks",
            "/api/storage",
            "/api/compact",
            "/api/mirror/github",
            "/api/mirror/github/sync",
            "/api/workspaces/{id}/snapshot",
            "/api/objects:stream",
            "/api/ops:stream",
            "/api/objects:fetch",
            "/api/trees:prefetch",
            "/api/search",
        ] {
            assert!(
                doc["paths"].get(path).is_some(),
                "OpenAPI document is missing path {path}"
            );
        }
        assert!(doc["paths"]["/api/storage"]["get"].is_object());
        assert!(doc["paths"]["/api/compact"]["post"].is_object());
        assert!(doc["paths"]["/api/mirror/github"]["get"].is_object());
        assert!(doc["paths"]["/api/mirror/github"]["put"].is_object());
        assert!(doc["paths"]["/api/mirror/github"]["delete"].is_object());
        assert!(doc["paths"]["/api/mirror/github/sync"]["post"].is_object());
        for schema in [
            "StorageStatsResponse",
            "CompactRequest",
            "CompactResponse",
            "MirrorSyncState",
            "GitHubMirrorConfig",
            "SetGitHubMirrorRequest",
            "MirrorSyncStatus",
            "GitHubMirrorResponse",
            "MirrorSyncRequest",
            "MirrorSyncResponse",
        ] {
            assert!(
                doc["components"]["schemas"].get(schema).is_some(),
                "OpenAPI document is missing schema {schema}"
            );
        }
    }

    #[tokio::test]
    async fn github_mirror_routes_enforce_admin_mutations_and_allow_reads() {
        let (_directory, app) = test_app();
        let body = serde_json::json!({
            "owner": "acme",
            "repo": "demo",
            "bookmarks": ["main"],
            "force": false,
            "enabled": true
        });

        for actor in ["readonly", "ci", "workspace:agent-a"] {
            let (status, _, bytes) = call(
                &app,
                Method::GET,
                "/api/mirror/github",
                Body::empty(),
                Some(actor),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::OK,
                "GET /api/mirror/github as {actor}: {}",
                String::from_utf8_lossy(&bytes)
            );
            let mirror: GitHubMirrorResponse = serde_json::from_slice(&bytes).unwrap();
            assert!(!mirror.app_configured);
            assert!(mirror.config.is_none());

            let (status, _, bytes) = call(
                &app,
                Method::PUT,
                "/api/mirror/github",
                json_body(body.clone()),
                Some(actor),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "PUT /api/mirror/github as {actor}: {}",
                String::from_utf8_lossy(&bytes)
            );

            let (status, _, bytes) = call(
                &app,
                Method::DELETE,
                "/api/mirror/github",
                Body::empty(),
                Some(actor),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "DELETE /api/mirror/github as {actor}: {}",
                String::from_utf8_lossy(&bytes)
            );

            let (status, _, bytes) = call(
                &app,
                Method::POST,
                "/api/mirror/github/sync",
                Body::empty(),
                Some(actor),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "POST /api/mirror/github/sync as {actor}: {}",
                String::from_utf8_lossy(&bytes)
            );
        }

        // Admin sync before configuration returns 400.
        let (status, _, _) = call(
            &app,
            Method::POST,
            "/api/mirror/github/sync",
            Body::empty(),
            Some("admin"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Admin configure, read, sync without server GitHub App (400), delete, repeat delete (404).
        let (status, _, bytes) = call(
            &app,
            Method::PUT,
            "/api/mirror/github",
            json_body(body),
            Some("admin"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let configured: GitHubMirrorResponse = serde_json::from_slice(&bytes).unwrap();
        assert!(!configured.app_configured);
        let cfg = configured.config.expect("mirror config");
        assert_eq!(cfg.owner, "acme");
        assert_eq!(cfg.repo, "demo");
        assert_eq!(cfg.bookmarks, vec!["main".to_string()]);

        let (status, _, _) = call(
            &app,
            Method::POST,
            "/api/mirror/github/sync",
            Body::empty(),
            Some("admin"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, _, _) = call(
            &app,
            Method::DELETE,
            "/api/mirror/github",
            Body::empty(),
            Some("admin"),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (status, _, _) = call(
            &app,
            Method::DELETE,
            "/api/mirror/github",
            Body::empty(),
            Some("admin"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn storage_stats_allows_admin_and_readonly() {
        let (_directory, app) = test_app();
        seed_default_workspace(&app).await;

        for actor in [None, Some("admin"), Some("readonly")] {
            let (status, _, bytes) =
                call(&app, Method::GET, "/api/storage", Body::empty(), actor).await;
            assert_eq!(
                status,
                StatusCode::OK,
                "GET /api/storage as {actor:?}: {}",
                String::from_utf8_lossy(&bytes)
            );
            let stats: StorageStatsResponse = serde_json::from_slice(&bytes).unwrap();
            assert!(!stats.backend.is_empty());
            assert!(!stats.location.is_empty());
        }
    }

    #[tokio::test]
    async fn compact_requires_admin_and_updates_storage_stats() {
        let (_directory, app) = test_app();
        seed_default_workspace(&app).await;

        let (status, _, bytes) = call(
            &app,
            Method::GET,
            "/api/storage",
            Body::empty(),
            Some("readonly"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let before: StorageStatsResponse = serde_json::from_slice(&bytes).unwrap();

        for actor in ["readonly", "ci", "workspace:agent-a"] {
            let (status, _, bytes) = call(
                &app,
                Method::POST,
                "/api/compact",
                json_body(serde_json::json!({"gc": true})),
                Some(actor),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "POST /api/compact as {actor}: {}",
                String::from_utf8_lossy(&bytes)
            );
        }

        let (status, _, bytes) = call(
            &app,
            Method::POST,
            "/api/compact",
            json_body(serde_json::json!({"gc": true})),
            Some("admin"),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "POST /api/compact as admin: {}",
            String::from_utf8_lossy(&bytes)
        );
        let compact: CompactResponse = serde_json::from_slice(&bytes).unwrap();
        assert!(!compact.checkpoint_id.is_empty());
        assert!(compact.live_segments >= 1);
        assert!(compact.packed_objects >= 1);

        let (status, _, bytes) = call(
            &app,
            Method::GET,
            "/api/storage",
            Body::empty(),
            Some("readonly"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let after: StorageStatsResponse = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            after.checkpoint_id.as_deref(),
            Some(compact.checkpoint_id.as_str())
        );
        assert_eq!(after.segment_count, compact.live_segments);
        assert_eq!(after.indexed_objects, compact.packed_objects);
        assert!(after.segment_count > before.segment_count);
        assert!(after.indexed_objects > before.indexed_objects);
    }

    /// `git hash-object` of "hello\n", which `seed_default_workspace` stores.
    const HELLO_BLOB: object_stream::ObjectKey = object_stream::ObjectKey {
        kind: object_stream::ObjectKind::File,
        id: [
            0xce, 0x01, 0x36, 0x25, 0x03, 0x0b, 0xa8, 0xdb, 0xa9, 0x06, 0xf7, 0x56, 0x96, 0x7f,
            0x9e, 0x9c, 0xa3, 0x94, 0x46, 0x4a,
        ],
    };

    fn read_answers(body: &[u8], requested: usize) -> Vec<object_stream::Answer> {
        let mut reader = object_stream::AnswerReader::new(body, requested).unwrap();
        std::iter::from_fn(|| reader.next_answer().unwrap()).collect()
    }

    async fn fetch_objects(
        app: &Router,
        body: Vec<u8>,
        actor: Option<&str>,
    ) -> (StatusCode, Bytes) {
        let (status, _, bytes) = call(
            app,
            Method::POST,
            crate::object_stream::PATH,
            Body::from(body),
            actor,
        )
        .await;
        (status, bytes)
    }

    #[tokio::test]
    async fn an_object_fetch_answers_each_id_in_request_order() {
        use object_stream::{Answer, ObjectKey, ObjectKind};
        let (_directory, app) = test_app();
        seed_default_workspace(&app).await;
        let unknown = |kind| ObjectKey { kind, id: [7; 20] };
        let keys = [
            unknown(ObjectKind::Tree),
            HELLO_BLOB,
            unknown(ObjectKind::Symlink),
        ];
        let (status, body) = fetch_objects(&app, object_stream::encode_request(&keys), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            read_answers(&body, 3),
            [
                Answer::Missing,
                Answer::Found(b"hello\n".to_vec()),
                Answer::Missing
            ]
        );
    }

    #[tokio::test]
    async fn hostile_object_fetches_are_refused_before_any_read() {
        use object_stream::{encode_request, ObjectKey, ObjectKind, MAX_REQUEST_OBJECTS};
        let (_directory, app) = test_app();
        let keys = |count: usize| -> Vec<ObjectKey> {
            (0..count)
                .map(|index| {
                    let mut id = [0; 20];
                    id[..8].copy_from_slice(&(index as u64 + 1).to_le_bytes());
                    ObjectKey {
                        kind: ObjectKind::File,
                        id,
                    }
                })
                .collect()
        };
        let mut huge_count = encode_request(&keys(1));
        huge_count[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut commit_kind = encode_request(&keys(1));
        commit_kind[8] = wire::KIND_COMMIT as u8;
        let mut truncated = encode_request(&keys(2));
        truncated.pop();
        for (name, body, expected) in [
            ("empty", Vec::new(), StatusCode::BAD_REQUEST),
            ("json", b"{\"ids\":[]}".to_vec(), StatusCode::BAD_REQUEST),
            ("truncated", truncated, StatusCode::BAD_REQUEST),
            ("huge count", huge_count, StatusCode::BAD_REQUEST),
            ("commit", commit_kind, StatusCode::BAD_REQUEST),
            (
                "duplicate",
                encode_request(&[HELLO_BLOB, HELLO_BLOB]),
                StatusCode::BAD_REQUEST,
            ),
            (
                "one id too many",
                encode_request(&keys(MAX_REQUEST_OBJECTS + 1)),
                StatusCode::PAYLOAD_TOO_LARGE,
            ),
        ] {
            let (status, bytes) = fetch_objects(&app, body, None).await;
            assert_eq!(
                status,
                expected,
                "{name}: {}",
                String::from_utf8_lossy(&bytes)
            );
        }
        let most = encode_request(&keys(MAX_REQUEST_OBJECTS));
        let (status, body) = fetch_objects(&app, most, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            read_answers(&body, MAX_REQUEST_OBJECTS).len(),
            MAX_REQUEST_OBJECTS
        );
    }

    #[tokio::test]
    async fn a_full_host_refuses_a_stream_before_it_reads_the_request() {
        let objects = object_stream::encode_request(&[HELLO_BLOB]);
        let history = history_stream::HistoryRequest::default().encode();
        let (object_route, history_route) =
            (crate::object_stream::PATH, crate::history_stream::PATH);
        // This server does not have the object, and no operation is wanted.
        for (path, body, other, other_body, series, sent) in [
            (object_route, &objects, history_route, &history, "object", 5),
            (
                history_route,
                &history,
                object_route,
                &objects,
                "history",
                0,
            ),
        ] {
            let (_directory, server) = test_server(crate::auth::AuthMode::None);
            let app = router(Arc::clone(&server));
            let reported = |line: &str| {
                let line = format!("tandem_{series}_{line}");
                let page = server.repository.metrics().render(server.sample(true));
                assert!(page.lines().any(|actual| actual == line), "{line}\n{page}");
            };
            // A body that never ends: a handler that reads it first would hang.
            let endless =
                || Body::from_stream(futures::stream::pending::<Result<Bytes, Infallible>>());
            let ask = |path: &str, body: Body| {
                app.clone().oneshot(request(Method::POST, path, body, None))
            };
            let mut waiting = Vec::new();
            for _ in 0..crate::streaming::MAX_ACTIVE_STREAMS {
                let mut stream = Box::pin(ask(path, endless()));
                assert!(futures::poll!(stream.as_mut()).is_pending());
                waiting.push(stream);
            }
            let refused = ask(path, endless()).await.unwrap();
            assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(refused.headers()[header::RETRY_AFTER], "1");
            reported("streams_active 16");
            reported("streams_limit 16");
            reported("streams_rejected_total 1");

            // Nothing else waits for a place, not even streams of the other
            // kind, and a place that is free is used.
            let (status, _, _) = call(&app, Method::GET, "/api/info", Body::empty(), None).await;
            assert_eq!(status, StatusCode::OK);
            let served = ask(other, Body::from(other_body.clone())).await.unwrap();
            assert_eq!(served.status(), StatusCode::OK);
            waiting.pop();
            let served = ask(path, Body::from(body.clone())).await.unwrap();
            assert_eq!(served.status(), StatusCode::OK);
            let _ = axum::body::to_bytes(served.into_body(), usize::MAX)
                .await
                .unwrap();
            reported(&format!("stream_bytes_total {sent}"));
        }
    }

    #[tokio::test]
    async fn a_request_for_history_gets_the_next_free_place() {
        let (_directory, app) = test_app();
        let ask =
            |path: &str, body: Body| app.clone().oneshot(request(Method::POST, path, body, None));
        let path = crate::history_stream::PATH;
        let mut places = Vec::new();
        for _ in 0..crate::streaming::MAX_ACTIVE_STREAMS {
            let endless = futures::stream::pending::<Result<Bytes, Infallible>>();
            let mut stream = Box::pin(ask(path, Body::from_stream(endless)));
            assert!(futures::poll!(stream.as_mut()).is_pending());
            places.push(stream);
        }
        let body = history_stream::HistoryRequest::default().encode();
        let mut next = Box::pin(ask(path, Body::from(body)));
        let early = tokio::time::timeout(Duration::from_millis(100), next.as_mut()).await;
        assert!(early.is_err(), "refused, or served without a place");
        places.pop();
        assert_eq!(next.await.unwrap().status(), StatusCode::OK);
    }

    async fn fetch_history(
        app: &Router,
        request: Vec<u8>,
        actor: Option<&str>,
    ) -> (StatusCode, Bytes) {
        let path = crate::history_stream::PATH;
        let (status, _, bytes) = call(app, Method::POST, path, Body::from(request), actor).await;
        (status, bytes)
    }

    /// Two operations after the head, the older one first. Nothing publishes
    /// them.
    async fn two_operations(app: &Router) -> [(history_stream::OperationKey, Vec<u8>); 2] {
        use jj_tandem_repository::protos::simple_op_store::{CommitPredecessors, Operation};
        let (_, _, heads) = call(app, Method::GET, "/api/heads", Body::empty(), None).await;
        let heads: wire::HeadsBody = serde_json::from_slice(&heads).unwrap();
        let path = format!("/api/ops/{}", heads.heads[0]);
        let (_, _, head) = call(app, Method::GET, &path, Body::empty(), None).await;
        let mut operation = Operation::decode(&head[..]).unwrap();
        let mut parent = from_hex(&heads.heads[0]).unwrap();
        let mut stored = Vec::new();
        for step in 1..=2 {
            operation.parents = vec![parent];
            operation.commit_predecessors = vec![CommitPredecessors {
                commit_id: vec![0; 20],
                predecessor_ids: Vec::new(),
            }];
            operation.stores_commit_predecessors = true;
            let metadata = operation.metadata.as_mut().unwrap();
            metadata.end_time.as_mut().unwrap().millis_since_epoch += step;
            let data = operation.encode_to_vec();
            let body = Body::from(data.clone());
            let (status, headers, _) = call(app, Method::POST, "/api/ops", body, None).await;
            assert!(status.is_success(), "{status}");
            parent = from_hex(headers[wire::HEADER_OPERATION_ID].to_str().unwrap()).unwrap();
            stored.push((parent.clone().try_into().unwrap(), data));
        }
        stored.try_into().unwrap()
    }

    #[tokio::test]
    async fn a_history_fetch_gives_the_bytes_of_single_reads_and_changes_nothing() {
        use history_stream::{HistoryItem, HistoryReader, HistoryRequest};
        let (_directory, app) = test_app();
        seed_default_workspace(&app).await;
        let get = |path: String| {
            let app = app.clone();
            async move {
                let (status, _, bytes) =
                    call(&app, Method::GET, &path, Body::empty(), Some("readonly")).await;
                assert_eq!(status, StatusCode::OK, "{path}");
                bytes.to_vec()
            }
        };
        let before = get("/api/heads".into()).await;
        let [older, newer] = two_operations(&app).await;
        let heads: wire::HeadsBody = serde_json::from_slice(&before).unwrap();
        let request = HistoryRequest {
            wanted: vec![newer.0],
            held: vec![from_hex(&heads.heads[0]).unwrap().try_into().unwrap()],
        };
        let (status, body) = fetch_history(&app, request.encode(), Some("readonly")).await;
        assert_eq!(status, StatusCode::OK);
        let mut reader = HistoryReader::new(&body[..]).unwrap();
        for (id, data) in [newer, older] {
            let HistoryItem::Record(record) = reader.next_item().unwrap() else {
                panic!("two operations");
            };
            assert_eq!(record.operation, data);
            assert_eq!(
                record.operation,
                get(format!("/api/ops/{}", to_hex(&id))).await
            );
            let operation =
                jj_tandem_repository::protos::simple_op_store::Operation::decode(&data[..])
                    .unwrap();
            let view_id = to_hex(&operation.view_id);
            assert_eq!(
                record.view,
                Some(get(format!("/api/views/{view_id}")).await)
            );
            let root = get(format!("/api/objects/commit/{}", "00".repeat(20))).await;
            assert_eq!(record.commits, [([0; 20], Some(root))]);
        }
        assert_eq!(
            reader.next_item().unwrap(),
            HistoryItem::End { more: false }
        );
        assert_eq!(get("/api/heads".into()).await, before);
    }

    #[tokio::test]
    async fn hostile_history_fetches_are_refused_before_any_read() {
        use history_stream::{HistoryRequest, MAX_REQUEST_IDS};
        let (_directory, app) = test_app();
        let asking = |count: usize| {
            HistoryRequest {
                wanted: vec![[7; 64]; count],
                held: Vec::new(),
            }
            .encode()
        };
        let mut huge_count = asking(1);
        huge_count[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut truncated = asking(2);
        truncated.pop();
        for (name, body, expected) in [
            ("empty", Vec::new(), StatusCode::BAD_REQUEST),
            ("truncated", truncated, StatusCode::BAD_REQUEST),
            ("huge count", huge_count, StatusCode::BAD_REQUEST),
            (
                "one id too many",
                asking(MAX_REQUEST_IDS + 1),
                StatusCode::PAYLOAD_TOO_LARGE,
            ),
            ("the most ids", asking(MAX_REQUEST_IDS), StatusCode::OK),
        ] {
            let (status, bytes) = fetch_history(&app, body, None).await;
            assert_eq!(status, expected, "{name}: {bytes:?}");
        }
    }

    /// The bytes that v0.5.0 sends and expects, written out: no code of today
    /// may define them.
    #[tokio::test]
    async fn a_v0_5_0_client_can_still_fetch_and_prefetch() {
        fn blob(bytes: &[u8]) -> Vec<u8> {
            [&(bytes.len() as u32).to_le_bytes(), bytes].concat()
        }
        /// The kind, id and data of each frame.
        fn frames(body: &[u8]) -> Vec<(u16, Vec<u8>, Vec<u8>)> {
            fn take<'a>(rest: &mut &'a [u8], len: usize) -> &'a [u8] {
                let (head, tail) = rest.split_at(len);
                *rest = tail;
                head
            }
            fn take_blob(rest: &mut &[u8]) -> Vec<u8> {
                let len = u32::from_le_bytes(take(rest, 4).try_into().unwrap());
                take(rest, len as usize).to_vec()
            }
            let mut rest = body;
            assert_eq!(take(&mut rest, 4), b"TBFS");
            let count = u32::from_le_bytes(take(&mut rest, 4).try_into().unwrap());
            let mut frames = Vec::new();
            while !rest.is_empty() {
                assert_eq!(take(&mut rest, 1), [0], "found");
                let kind = u16::from_le_bytes(take(&mut rest, 2).try_into().unwrap());
                frames.push((kind, take_blob(&mut rest), take_blob(&mut rest)));
            }
            assert_eq!(frames.len(), count as usize);
            frames
        }

        let (_directory, app) = test_app();
        seed_default_workspace(&app).await;
        let post = |path: &'static str, body: Vec<u8>| {
            call(&app, Method::POST, path, Body::from(body), Some("readonly"))
        };

        const FILE: u8 = 2;
        let asked = [
            b"TBFQ\x02\0\0\0".to_vec(),
            vec![FILE, 0],
            blob(&HELLO_BLOB.id),
            vec![FILE, 0],
            blob(&[7; 20]),
        ]
        .concat();
        let (status, headers, body) = post("/api/objects:fetch", asked.clone()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers[header::CONTENT_TYPE],
            "application/vnd.tandem.fetch"
        );
        let expected = [
            b"TBFS\x02\0\0\0".to_vec(),
            vec![0, FILE, 0],
            blob(&HELLO_BLOB.id),
            blob(b"hello\n"),
            vec![1, FILE, 0],
            blob(&[7; 20]),
            blob(b""),
        ]
        .concat();
        assert_eq!(body, expected);

        for (name, bad) in [
            ("a new frame", object_stream::encode_request(&[HELLO_BLOB])),
            ("cut", asked[..asked.len() - 1].to_vec()),
            (
                "one key more than said",
                [&asked[..], &asked[8..34]].concat(),
            ),
            ("unknown kind", b"TBFQ\x01\0\0\0\x63\0\0\0\0\0".to_vec()),
            ("bad id", b"TBFQ\x01\0\0\0\x02\0\x01\0\0\0x".to_vec()),
        ] {
            let (status, _, _) = post("/api/objects:fetch", bad).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{name}");
        }

        let (status, headers, body) = post("/api/trees:prefetch", br#"{"rev":"@"}"#.to_vec()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers[header::CONTENT_TYPE],
            "application/vnd.tandem.fetch"
        );
        let all = frames(&body);
        let kinds: Vec<_> = all.iter().map(|(kind, _, _)| *kind).collect();
        assert_eq!(kinds, [wire::KIND_COMMIT, wire::KIND_TREE, wire::KIND_FILE]);
        assert_eq!(headers["tandem-commit-id"], to_hex(&all[0].1));
        assert_eq!(headers["tandem-tree-id"], to_hex(&all[1].1));
        assert_eq!(all[2].1, HELLO_BLOB.id);
        assert_eq!(all[2].2, b"hello\n");

        let request = serde_json::json!({
            "rev": "@",
            "sparsePaths": ["elsewhere"],
            "haveIds": [to_hex(&all[0].1)],
        });
        let (_, _, body) = post("/api/trees:prefetch", request.to_string().into_bytes()).await;
        assert_eq!(frames(&body), all[1..2]);
        let request = serde_json::json!({"rev": "@", "haveIds": [to_hex(&all[1].1)]});
        let (_, _, body) = post("/api/trees:prefetch", request.to_string().into_bytes()).await;
        assert_eq!(frames(&body), [all[0].clone(), all[2].clone()]);

        let snapshot = serde_json::json!({
            "description": "wide",
            "changes": [
                {"path": "dir/file", "action": "upsert", "contentBase64": "aGVsbG8K"},
                {"path": "dir/link", "action": "symlink", "symlinkTarget": "file"},
                {"path": "other/link", "action": "symlink", "symlinkTarget": "elsewhere"},
            ]
        });
        let path = "/api/workspaces/wide/snapshot";
        let (status, _, body) = call(&app, Method::POST, path, json_body(snapshot), None).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let wide: SnapshotResponse = serde_json::from_slice(&body).unwrap();
        for (sparse, trees, files, links) in [
            (vec![], 3, 1, vec!["elsewhere", "file"]),
            (vec!["dir"], 2, 1, vec!["file"]),
            (vec!["dir/link"], 2, 0, vec!["file"]),
            (vec!["dir/file"], 2, 1, vec![]),
        ] {
            let request = serde_json::json!({"rev": wide.commit_id, "sparsePaths": sparse});
            let (status, _, body) =
                post("/api/trees:prefetch", request.to_string().into_bytes()).await;
            assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
            let data_of = |wanted| {
                let found = frames(&body).into_iter();
                let mut data: Vec<_> = found
                    .filter(|(kind, _, _)| *kind == wanted)
                    .map(|(_, _, data)| String::from_utf8_lossy(&data).into_owned())
                    .collect();
                data.sort();
                data
            };
            assert_eq!(data_of(wire::KIND_TREE).len(), trees, "{sparse:?}");
            assert_eq!(
                data_of(wire::KIND_FILE),
                vec!["hello\n"; files],
                "{sparse:?}"
            );
            assert_eq!(data_of(wire::KIND_SYMLINK), links, "{sparse:?}");
        }
    }

    /// Tailscale knows this peer, but no grant or tag gives it the repository.
    struct Stranger;

    impl crate::tailscale::PeerResolver for Stranger {
        fn whois<'a>(
            &'a self,
            _peer: std::net::SocketAddr,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = anyhow::Result<crate::tailscale::TailscalePeer>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async {
                Ok(crate::tailscale::TailscalePeer {
                    login_name: None,
                    node_name: "stranger".to_string(),
                    tags: vec!["tag:database".to_string()],
                    grants: Vec::new(),
                })
            })
        }
    }

    #[tokio::test]
    async fn an_object_fetch_needs_read_authority() {
        let (_directory, app) = test_app_with(crate::auth::AuthMode::Tailscale {
            resolver: Arc::new(Stranger),
            cap_key: crate::tailscale::DEFAULT_CAP_KEY.to_string(),
        });
        let body = object_stream::encode_request(&[HELLO_BLOB]);

        let (status, _) = fetch_objects(&app, body.clone(), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "no peer address");

        // A development header is no identity here.
        let peer = std::net::SocketAddr::from(([100, 64, 0, 9], 4000));
        let app = app.layer(axum::extract::connect_info::MockConnectInfo(peer));
        let (status, _) = fetch_objects(&app, body, Some("admin")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "peer without a grant");
    }

    #[tokio::test]
    async fn readonly_authority_can_read_forge_queries_and_fetch_objects() {
        let (_directory, app) = test_app();
        seed_default_workspace(&app).await;

        let (status, headers, body) = call(
            &app,
            Method::POST,
            crate::object_stream::PATH,
            Body::from(object_stream::encode_request(&[HELLO_BLOB])),
            Some("readonly"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], wire::CONTENT_TYPE_FETCH);
        assert_eq!(
            read_answers(&body, 1),
            [object_stream::Answer::Found(b"hello\n".to_vec())]
        );

        for uri in [
            "/api/search?q=hello",
            "/api/tree?rev=@",
            "/api/files/hello.txt?rev=@",
            "/api/log?revset=@",
            "/api/diff?rev=@",
        ] {
            let (status, _, body) =
                call(&app, Method::GET, uri, Body::empty(), Some("readonly")).await;
            assert_eq!(
                status,
                StatusCode::OK,
                "GET {uri} failed: {}",
                String::from_utf8_lossy(&body)
            );
        }

        for (uri, body) in [
            ("/api/workspaces/agent-a/snapshot", serde_json::json!({})),
            (
                "/api/land",
                serde_json::json!({"source": "workspace:default"}),
            ),
            ("/api/bookmarks/main", serde_json::json!({"rev": "@"})),
        ] {
            let (status, _, _) =
                call(&app, Method::POST, uri, json_body(body), Some("readonly")).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "POST {uri}");
        }
    }

    #[tokio::test]
    async fn workspace_authority_is_scoped_to_its_own_workspace_and_bookmarks() {
        let (_directory, app) = test_app();
        let snapshot = serde_json::json!({
            "changes": [{
                "path": "hello.txt",
                "action": "upsert",
                "contentBase64": "aGVsbG8K"
            }]
        });
        let (status, _, bytes) = call(
            &app,
            Method::POST,
            "/api/workspaces/agent-a/snapshot",
            json_body(snapshot),
            Some("workspace:agent-a"),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "own snapshot failed: {}",
            String::from_utf8_lossy(&bytes)
        );

        let (status, _, bytes) = call(
            &app,
            Method::POST,
            "/api/bookmarks/agent-a/feat",
            json_body(serde_json::json!({"rev": "workspace:agent-a"})),
            Some("workspace:agent-a"),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "own bookmark failed: {}",
            String::from_utf8_lossy(&bytes)
        );

        let (status, _, _) = call(
            &app,
            Method::POST,
            "/api/workspaces/agent-b/snapshot",
            json_body(serde_json::json!({})),
            Some("workspace:agent-a"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, _, _) = call(
            &app,
            Method::POST,
            "/api/land",
            json_body(serde_json::json!({"source": "workspace:agent-a"})),
            Some("workspace:agent-a"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn snapshot_land_conflict_and_file_round_trip() {
        let (_directory, app) = test_app();
        let first = serde_json::json!({
            "description": "first",
            "changes": [{
                "path": "hello.txt",
                "action": "upsert",
                "contentBase64": "aGVsbG8K"
            }]
        });
        let (status, _, bytes) = call(
            &app,
            Method::POST,
            "/api/workspaces/agent-a/snapshot",
            json_body(first),
            None,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "first snapshot failed: {}",
            String::from_utf8_lossy(&bytes)
        );
        let first_snapshot: SnapshotResponse = serde_json::from_slice(&bytes).unwrap();

        let (status, _, bytes) = call(
            &app,
            Method::POST,
            "/api/land",
            json_body(serde_json::json!({"source": "workspace:agent-a"})),
            None,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "first land failed: {}",
            String::from_utf8_lossy(&bytes)
        );
        let mut landed: LandResponse = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(landed.target_bookmark, "main");
        assert!(!landed.has_conflict);
        assert!(landed.conflicted_paths.is_empty());

        let second = serde_json::json!({
            "description": "second",
            "changes": [{
                "path": "hello.txt",
                "action": "upsert",
                "contentBase64": "Y29uZmxpY3QK"
            }]
        });
        let (status, _, bytes) = call(
            &app,
            Method::POST,
            "/api/workspaces/agent-a/snapshot",
            json_body(second),
            None,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "second snapshot failed: {}",
            String::from_utf8_lossy(&bytes)
        );
        let second_snapshot: SnapshotResponse = serde_json::from_slice(&bytes).unwrap();
        assert_ne!(second_snapshot.commit_id, first_snapshot.commit_id);

        // Somebody else changes the file on main in the meantime.
        for (path, body) in [
            (
                "/api/workspaces/agent-b/snapshot",
                serde_json::json!({
                    "baseRev": "main",
                    "description": "other",
                    "changes": [{
                        "path": "hello.txt",
                        "action": "upsert",
                        "contentBase64": "b3RoZXIK"
                    }]
                }),
            ),
            (
                "/api/land",
                serde_json::json!({"source": "workspace:agent-b"}),
            ),
        ] {
            let (status, _, bytes) = call(&app, Method::POST, path, json_body(body), None).await;
            assert_eq!(
                status,
                StatusCode::OK,
                "{}",
                String::from_utf8_lossy(&bytes)
            );
            if path == "/api/land" {
                landed = serde_json::from_slice(&bytes).unwrap();
            }
        }

        let (status, _, bytes) = call(
            &app,
            Method::POST,
            "/api/land",
            json_body(serde_json::json!({"source": "workspace:agent-a"})),
            None,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "conflicting land failed: {}",
            String::from_utf8_lossy(&bytes)
        );
        let conflict: LandConflictBody = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(conflict.conflicted_paths, vec!["hello.txt".to_string()]);

        let (status, headers, bytes) = call(
            &app,
            Method::GET,
            "/api/files/hello.txt?rev=main",
            Body::empty(),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(&bytes[..], b"other\n");
        assert_eq!(headers[header::CONTENT_TYPE], wire::CONTENT_TYPE_OCTETS);
        assert_eq!(
            headers[wire::HEADER_COMMIT_ID],
            landed.landed_commit_id.as_str()
        );
        assert!(headers.contains_key(wire::HEADER_FILE_ID));
        assert_eq!(headers[wire::HEADER_EXECUTABLE], "false");
    }

    async fn post(app: &Router, path: &str, body: serde_json::Value) -> serde_json::Value {
        let (status, _, bytes) = call(app, Method::POST, path, json_body(body), None).await;
        let text = String::from_utf8_lossy(&bytes);
        assert_eq!(status, StatusCode::OK, "{path}: {text}");
        serde_json::from_slice(&bytes).unwrap()
    }

    /// Give each file these bytes, or delete it.
    async fn save(
        app: &Router,
        workspace: &str,
        files: &[(&str, Option<&str>)],
    ) -> serde_json::Value {
        use base64::Engine as _;
        let change = |(path, bytes): &(&str, Option<&str>)| match bytes {
            Some(bytes) => {
                let content = base64::engine::general_purpose::STANDARD.encode(bytes);
                serde_json::json!({"path": path, "action": "upsert", "contentBase64": content})
            }
            None => serde_json::json!({"path": path, "action": "delete"}),
        };
        let changes: Vec<_> = files.iter().map(change).collect();
        let path = format!("/api/workspaces/{workspace}/snapshot");
        post(app, &path, serde_json::json!({"changes": changes})).await
    }

    async fn land(app: &Router, workspace: &str) -> serde_json::Value {
        let source = format!("workspace:{workspace}");
        post(app, "/api/land", serde_json::json!({"source": source})).await
    }

    /// The bytes of a file on main, or nothing if it is not there.
    async fn on_main(app: &Router, path: &str) -> Option<String> {
        let uri = format!("/api/files/{path}?rev=main");
        let (status, _, bytes) = call(app, Method::GET, &uri, Body::empty(), None).await;
        match status {
            StatusCode::NOT_FOUND => None,
            _ => {
                assert_eq!(status, StatusCode::OK, "{path}");
                Some(String::from_utf8(bytes.to_vec()).unwrap())
            }
        }
    }

    /// The most frequent work of an agent: save, land, save, land, from one
    /// workspace that stays where it is while others land too. Each round edits
    /// one line again, undoes the edit of the round before, and deletes a file
    /// that the round before added.
    #[tokio::test]
    async fn a_workspace_lands_again_after_each_save() {
        let (_directory, app) = test_app();
        let base = [("kept", Some("kept\n")), ("undone", Some("0\n"))];
        save(&app, "base", &base).await;
        land(&app, "base").await;
        let on_base = serde_json::json!({"baseRev": "main", "changes": []});
        post(&app, "/api/workspaces/agent/snapshot", on_base).await;

        let mut change_ids = std::collections::HashSet::new();
        for round in 1..=5 {
            let other = format!("other-{round}");
            save(&app, &other, &[(&other, Some(&other))]).await;
            let edited = format!("round {round}\n\0");
            let undone = if round % 2 == 0 { "0\n" } else { "1\n" };
            let [own, last] = [round, round - 1].map(|round| format!("own-{round}"));
            let mut files = vec![
                ("edited", Some(&edited[..])),
                ("undone", Some(undone)),
                (&own, Some(&own)),
            ];
            if round > 1 {
                files.push((&last, None));
            }
            let saved = save(&app, "agent", &files).await;
            assert!(change_ids.insert(saved["changeId"].to_string()));
            land(&app, &other).await;
            let landed = land(&app, "agent").await;
            assert_eq!(landed["hasConflict"], false);
            assert_eq!(landed["changeId"], saved["changeId"]);
            assert_ne!(landed["landedCommitId"], landed["previousCommitId"]);
            let again = land(&app, "agent").await;
            assert_eq!(again["landedCommitId"], landed["landedCommitId"]);
            assert_eq!(again["headVersion"], landed["headVersion"]);

            files.push(("kept", Some("kept\n")));
            let others: Vec<_> = (1..=round).map(|round| format!("other-{round}")).collect();
            files.extend(others.iter().map(|other| (&other[..], Some(&other[..]))));
            for (path, expected) in files {
                let actual = on_main(&app, path).await;
                assert_eq!(actual.as_deref(), expected, "{path} after round {round}");
            }
        }
    }
}
