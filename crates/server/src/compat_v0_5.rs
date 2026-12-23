//! Compatibility only: the two batch routes that a v0.5.0 client calls. When
//! those clients are gone, delete this file, its routes, and the file of the
//! same name in the repository crate.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::header::CONTENT_TYPE;
use axum::response::IntoResponse;
use axum::Json;
use jj_tandem_protocol::wire;
use jj_tandem_repository::compat_v0_5::PrefetchRequest;

use crate::http::{blocking, ApiError, ApiResult};
use crate::Server;

pub(crate) const FETCH_PATH: &str = "/api/objects:fetch";
pub(crate) const PREFETCH_PATH: &str = "/api/trees:prefetch";

pub(crate) async fn fetch(
    State(server): State<Arc<Server>>,
    body: Bytes,
) -> ApiResult<impl IntoResponse> {
    let frames = blocking(&server, move |server| server.repository.fetch_v0_5(&body))
        .await
        .map_err(ApiError::from_forge)?;
    Ok(([(CONTENT_TYPE, wire::CONTENT_TYPE_FETCH)], frames))
}

pub(crate) async fn prefetch(
    State(server): State<Arc<Server>>,
    Json(request): Json<PrefetchRequest>,
) -> ApiResult<impl IntoResponse> {
    let answer = blocking(&server, move |server| {
        server.repository.prefetch_v0_5(&request)
    })
    .await
    .map_err(ApiError::from_forge)?;
    let headers = [
        (CONTENT_TYPE.as_str(), wire::CONTENT_TYPE_FETCH.to_string()),
        (wire::HEADER_COMMIT_ID, answer.commit_id),
        ("tandem-tree-id", answer.tree_id),
    ];
    Ok((headers, answer.body))
}
