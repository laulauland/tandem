//! `POST /api/objects:stream`: many immutable objects in one streamed answer.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::response::Response;
use jj_tandem_protocol::object_stream;
use jj_tandem_repository::object_transfer::RESPONSE_BYTE_BUDGET;

use crate::http::ApiResult;
use crate::streaming::Emit;
use crate::Server;

pub(crate) const PATH: &str = "/api/objects:stream";

pub(crate) async fn stream_objects(
    State(server): State<Arc<Server>>,
    request: Request,
) -> ApiResult<Response> {
    let pool = server.stream_admission.objects.clone();
    let answer = move |keys: Vec<object_stream::ObjectKey>, emit: Emit| {
        let requested = keys.len();
        tracing::debug!(rpc_method = "streamObjects", requested, "rpc request");
        let summary = server
            .repository
            .stream_objects(&keys, RESPONSE_BYTE_BUDGET, emit);
        tracing::info!(
            rpc_method = "streamObjects",
            requested,
            answered = summary.answered,
            bytes = summary.bytes,
            "rpc response"
        );
        summary.bytes
    };
    pool.serve(request, object_stream::decode_request, answer)
        .await
}
