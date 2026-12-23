//! `POST /api/ops:stream`: the operations that a client missed, with their
//! views and commits, in one streamed answer.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::response::Response;
use jj_tandem_protocol::history_stream::{
    HistoryRequest, MAX_RESPONSE_RECORDS, RESPONSE_BYTE_BUDGET,
};
use jj_tandem_repository::history_transfer::HistoryLimits;

use crate::http::ApiResult;
use crate::streaming::Emit;
use crate::Server;

pub(crate) const PATH: &str = "/api/ops:stream";

pub(crate) async fn stream_history(
    State(server): State<Arc<Server>>,
    request: Request,
) -> ApiResult<Response> {
    let pool = server.stream_admission.history.clone();
    let answer = move |request: HistoryRequest, emit: Emit| {
        let (wanted, held) = (request.wanted.len(), request.held.len());
        tracing::debug!(rpc_method = "streamHistory", wanted, held, "rpc request");
        let limits = HistoryLimits {
            bytes: RESPONSE_BYTE_BUDGET,
            operation_reads: MAX_RESPONSE_RECORDS,
        };
        let summary = server.repository.stream_history(request, limits, emit);
        tracing::info!(
            rpc_method = "streamHistory",
            wanted,
            held,
            operations = summary.operations,
            bytes = summary.bytes,
            more = summary.more,
            "rpc response"
        );
        summary.bytes
    };
    pool.serve(request, HistoryRequest::decode, answer).await
}
