//! The door of the API. It is open only while this server is the active one.

use std::sync::{Arc, OnceLock};

use axum::body::{Body, HttpBody as _};
use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::response::Response;
use axum::Router;
use futures::StreamExt as _;
use jj_tandem_storage::guard::Guard;
use tokio::sync::watch;
use tower::ServiceExt as _;

use crate::http::error_response;

#[derive(Clone)]
pub struct Gate {
    guard: Guard,
    api: Arc<OnceLock<Router>>,
    leaving: watch::Sender<bool>,
}

impl Gate {
    pub fn new(guard: Guard) -> Self {
        Self {
            guard,
            api: Arc::default(),
            leaving: watch::Sender::new(false),
        }
    }

    /// Give all requests to `api` from now on.
    pub fn open(&self, api: Router) {
        assert!(self.api.set(api).is_ok(), "a gate opens once");
    }

    /// End the event streams, which have no end of their own. Their clients
    /// connect again, to the next active server.
    pub fn leave(&self) {
        self.leaving.send_replace(true);
    }

    pub fn router(&self) -> Router {
        Router::new().fallback(answer).with_state(self.clone())
    }
}

/// The later checks are for an answer that takes longer than the lease. It can
/// have data that is old by now, so no part of it leaves after the lease.
async fn answer(State(gate): State<Gate>, request: Request) -> Response {
    let Some(api) = gate.api.get().filter(|_| gate.guard.is_open()) else {
        return not_active();
    };
    let Ok(response) = api.clone().oneshot(request).await;
    if !gate.guard.is_open() {
        return not_active();
    }
    if response.body().is_end_stream() {
        return response;
    }
    let is_event_stream = response
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|kind| kind.as_bytes().starts_with(b"text/event-stream"));
    let mut leaving = gate.leaving.subscribe();
    let left = async move {
        if !is_event_stream {
            return std::future::pending().await;
        }
        // An error says that the gate itself is gone.
        let _ = leaving.wait_for(|leaving| *leaving).await;
    };
    let guard = gate.guard;
    response.map(|body| {
        let parts = body.into_data_stream().map(move |part| {
            guard.check().map_err(axum::Error::new)?;
            part
        });
        Body::from_stream(parts.take_until(Box::pin(left)))
    })
}

fn not_active() -> Response {
    let error = "this server is not the active server of its bucket; try again";
    error_response(StatusCode::SERVICE_UNAVAILABLE, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use std::time::Duration;

    async fn ask(gate: &Gate, path: &str) -> Response {
        let request = Request::get(path).body(Body::empty()).unwrap();
        let Ok(response) = gate.router().oneshot(request).await;
        response
    }

    #[tokio::test]
    async fn only_an_active_server_answers_also_after_a_long_handler() {
        let guard = Guard::closed();
        let gate = Gate::new(guard.clone());
        assert_eq!(ask(&gate, "/").await.status(), 503);

        let expires = guard.clone();
        let api = Router::new().route("/", get(|| async { "answer" })).route(
            "/long",
            get(move || {
                expires.set(None);
                async { "too late" }
            }),
        );
        gate.open(api);
        assert_eq!(ask(&gate, "/").await.status(), 503, "no lease");
        guard.set(Some(Duration::MAX));
        assert_eq!(ask(&gate, "/").await.status(), 200);
        assert_eq!(ask(&gate, "/long").await.status(), 503);
        assert_eq!(ask(&gate, "/").await.status(), 503);
    }

    /// An API with one answer, which has these parts.
    fn parts(kind: &'static str, parts: &'static [&'static str]) -> Router {
        let answer = move || async move {
            let parts = futures::stream::iter(parts.iter().map(Ok::<_, std::io::Error>));
            let body = Body::from_stream(parts.map(|part| part.map(|part| part.as_bytes())));
            ([(header::CONTENT_TYPE, kind)], body)
        };
        Router::new().route("/", get(answer))
    }

    #[tokio::test]
    async fn no_part_of_an_answer_leaves_after_the_lease() {
        for kind in ["application/octet-stream", "text/event-stream"] {
            let guard = Guard::closed();
            guard.set(Some(Duration::MAX));
            let gate = Gate::new(guard.clone());
            gate.open(parts(kind, &["first", "late"]));
            let mut body = ask(&gate, "/").await.into_body().into_data_stream();
            assert_eq!(body.next().await.unwrap().unwrap(), "first");
            guard.set(None);
            // An error, so the client knows that the answer is not complete.
            assert!(body.next().await.unwrap().is_err(), "{kind}");
        }
    }

    #[tokio::test]
    async fn a_server_that_leaves_completes_its_answers() {
        let gate = Gate::new(Guard::default());
        gate.open(parts("application/octet-stream", &["first", "last"]));
        let answer = ask(&gate, "/").await;
        gate.leave();
        let body = axum::body::to_bytes(answer.into_body(), 32).await.unwrap();
        assert_eq!(body, "firstlast");
    }

    #[tokio::test]
    async fn an_event_stream_ends_when_the_server_leaves() {
        let guard = Guard::closed();
        guard.set(Some(Duration::MAX));
        let gate = Gate::new(guard);
        let events = || async {
            let endless = futures::stream::pending::<Result<Vec<u8>, std::io::Error>>();
            let kind = [(header::CONTENT_TYPE, "text/event-stream")];
            (kind, Body::from_stream(endless))
        };
        gate.open(Router::new().route("/events", get(events)));
        let response = ask(&gate, "/events").await;
        let mut body = tokio::spawn(axum::body::to_bytes(response.into_body(), 1));
        let early = tokio::time::timeout(Duration::from_millis(20), &mut body).await;
        assert!(early.is_err(), "it ended before the server left");
        gate.leave();
        assert!(body.await.unwrap().unwrap().is_empty());
    }
}
