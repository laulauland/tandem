//! What the streamed answers share: a place on the host, a deadline, and a body
//! that holds few bytes in memory.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{FromRequest as _, Request};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse as _, Response};
use futures::StreamExt as _;
use jj_tandem_protocol::wire::{self, WireError};
use jj_tandem_storage::metrics::{Metrics, StreamMetrics};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot, Semaphore};
use tokio::time::Instant;
use tokio_stream::wrappers::ReceiverStream;

use crate::http::{ApiError, ApiResult, RepoLeaseGuard};

/// Takes the next chunk, and returns false once nobody is listening any more.
pub(crate) type Emit<'a> = &'a mut dyn FnMut(Vec<u8>) -> bool;

/// Streams of one kind that a host serves at a time, over all its repositories.
/// Each holds at most one object and `QUEUED_PIECES` pieces, so this bounds memory
/// however many agents clone together. The others are told to come back.
pub(crate) const MAX_ACTIVE_STREAMS: usize = 16;

const QUEUED_PIECES: usize = 2;
const PIECE_BYTES: usize = 64 * 1024;

/// How long a request for history waits here for a place. A publish wakes every
/// daemon of a repository at once, and each stream takes some milliseconds, so
/// a place is free long before a refused client would come back.
const HISTORY_WAIT: Duration = Duration::from_secs(1);

/// Every stream gets this much time, from the moment it has a place.
const GRACE: Duration = Duration::from_secs(30);

/// Each byte sent earns more time at this rate. A reader that is slower loses
/// its place after a while and comes back for the rest, so slow readers
/// together cannot keep the others out.
const SLOWEST_BYTES_PER_SECOND: u64 = 1_000_000;

/// How long a stream may hold its place, once it has sent `sent` bytes.
fn lifetime(grace: Duration, sent: usize) -> Duration {
    grace + Duration::from_micros(sent as u64 * 1_000_000 / SLOWEST_BYTES_PER_SECOND)
}

/// The places of one host. Saves wait for history, so it has places that no
/// clone can take.
#[derive(Clone)]
pub(crate) struct Admission {
    pub(crate) objects: Pool,
    pub(crate) history: Pool,
}

impl Admission {
    pub(crate) fn new(metrics: &Metrics) -> Self {
        Self {
            objects: Pool::new(metrics.object_streams(), Duration::ZERO),
            history: Pool::new(metrics.history_streams(), HISTORY_WAIT),
        }
    }
}

/// The places for one kind of stream.
#[derive(Clone)]
pub(crate) struct Pool {
    places: Arc<Semaphore>,
    /// How long a request waits for a place before it is refused.
    wait: Duration,
    metrics: StreamMetrics,
}

impl Pool {
    fn new(metrics: &StreamMetrics, wait: Duration) -> Self {
        metrics.limit(MAX_ACTIVE_STREAMS);
        Self {
            places: Arc::new(Semaphore::new(MAX_ACTIVE_STREAMS)),
            wait,
            metrics: metrics.clone(),
        }
    }

    /// Take a place, read the question, and answer with what `produce` emits.
    /// `produce` returns how many bytes it read for that.
    pub(crate) async fn serve<Q: Send + 'static>(
        &self,
        request: Request,
        decode: impl FnOnce(&[u8]) -> Result<Q, WireError>,
        produce: impl FnOnce(Q, Emit) -> usize + Send + 'static,
    ) -> ApiResult<Response> {
        // Before the body is read: a caller that has to wait costs nothing here,
        // because it waits at its own end, or here with its headers only.
        let place = Arc::clone(&self.places).acquire_owned();
        let Ok(Ok(permit)) = tokio::time::timeout(self.wait, place).await else {
            self.metrics.rejected();
            return Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "this host serves as many streams as it can",
            ));
        };
        let started = Instant::now();
        let place = (permit, self.metrics.admitted());
        let lease = request.extensions().get::<RepoLeaseGuard>().cloned();
        let body = match tokio::time::timeout(GRACE, Bytes::from_request(request, &())).await {
            Ok(Ok(body)) => body,
            Ok(Err(rejection)) => return Ok(rejection.into_response()),
            Err(_) => {
                return Err(ApiError::new(
                    StatusCode::REQUEST_TIMEOUT,
                    "the request body did not arrive",
                ))
            }
        };
        let question = decode(&body)
            .map_err(|error| ApiError::new(StatusCode::BAD_REQUEST, error.to_string()))?;
        let metrics = self.metrics.clone();
        let span = tracing::Span::current();
        let body = stream(place, started, GRACE, move |emit| {
            // The body outlives the handler, so what fences the repository from
            // deletion has to live here, and no longer than the reads.
            let _lease = lease;
            let _entered = span.enter();
            metrics.read(produce(question, emit));
        });
        Ok(([(header::CONTENT_TYPE, wire::CONTENT_TYPE_FETCH)], body).into_response())
    }
}

/// A body with the chunks that `produce` emits. `emit` returns false once the
/// reader is gone, or its `lifetime` since `started` has passed and it is not
/// ready for more. The body then ends without the end marker.
///
/// Past that time a reader that keeps up still gets what comes: when the reads
/// of the repository are slow, that is not its fault.
///
/// The place counts bytes in memory. It is therefore held longer than
/// `produce`, until the body is read to its end or dropped, or the time is up.
fn stream(
    place: impl Send + 'static,
    started: Instant,
    grace: Duration,
    produce: impl FnOnce(Emit) + Send + 'static,
) -> Body {
    let (sender, receiver) = mpsc::channel::<Bytes>(QUEUED_PIECES);
    let (body_alive, body_gone) = oneshot::channel::<Infallible>();
    let runtime = Handle::current();
    tokio::task::spawn_blocking(move || {
        let mut sent = 0;
        produce(&mut |chunk| {
            let mut chunk = Bytes::from(chunk);
            while !chunk.is_empty() {
                let piece = chunk.split_to(chunk.len().min(PIECE_BYTES));
                let len = piece.len();
                let left = lifetime(grace, sent).saturating_sub(started.elapsed());
                // Without time left this still sends if the queue has room.
                if runtime.block_on(sender.send_timeout(piece, left)).is_err() {
                    return false;
                }
                sent += len;
            }
            true
        });
        drop(sender);
        runtime.spawn(async move {
            let _ = tokio::time::timeout_at(started + lifetime(grace, sent), body_gone).await;
            drop(place);
        });
    });
    Body::from_stream(ReceiverStream::new(receiver).map(move |piece| {
        let _ = &body_alive;
        Ok::<_, Infallible>(piece)
    }))
}

#[cfg(test)]
mod tests {
    use jj_tandem_protocol::object_stream;

    use super::*;

    const LONG: Duration = Duration::from_secs(60);
    const SHORT: Duration = Duration::from_millis(50);

    /// Wait for the only permit of `admission` to come back.
    async fn released(admission: &Arc<Semaphore>) {
        let _permit = tokio::time::timeout(LONG, admission.acquire())
            .await
            .expect("the permit comes back")
            .unwrap();
    }

    /// Start a stream of `chunks` chunks, and wait until its producer is done.
    /// Returns the body, and how many chunks were accepted.
    async fn start(
        admission: &Arc<Semaphore>,
        grace: Duration,
        chunks: Vec<Vec<u8>>,
    ) -> (Body, usize) {
        let permit = Arc::clone(admission).try_acquire_owned().unwrap();
        let (done, produced) = oneshot::channel();
        let body = stream(permit, Instant::now(), grace, move |emit| {
            let accepted = chunks.into_iter().take_while(|chunk| emit(chunk.clone()));
            done.send(accepted.count()).unwrap();
        });
        (body, produced.await.unwrap())
    }

    #[tokio::test]
    async fn a_place_is_kept_while_bytes_wait_for_the_reader() {
        let admission = Arc::new(Semaphore::new(1));
        let (body, accepted) = start(&admission, LONG, vec![b"unread".to_vec()]).await;
        assert_eq!(accepted, 1);
        // The producer has finished. Give a wrong release time to happen.
        tokio::time::sleep(SHORT).await;
        assert_eq!(admission.available_permits(), 0);

        let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        assert_eq!(&bytes[..], b"unread");
        released(&admission).await;
    }

    #[tokio::test]
    async fn a_dropped_body_frees_its_place() {
        let admission = Arc::new(Semaphore::new(1));
        let (body, _) = start(&admission, LONG, vec![b"unread".to_vec()]).await;
        drop(body);
        released(&admission).await;
    }

    #[tokio::test]
    async fn a_reader_that_stalls_loses_its_place() {
        let admission = Arc::new(Semaphore::new(1));
        // Everything fits in the queue: the stall comes after the production.
        let (_body, accepted) = start(&admission, SHORT, vec![b"unread".to_vec()]).await;
        assert_eq!(accepted, 1);
        released(&admission).await;

        // The queue is full: the stall ends the production.
        let chunks = vec![vec![1]; QUEUED_PIECES + 2];
        let (_body, accepted) = start(&admission, SHORT, chunks).await;
        assert_eq!(accepted, QUEUED_PIECES);
        released(&admission).await;
    }

    #[tokio::test]
    async fn a_place_is_kept_for_the_time_that_its_bytes_earned() {
        let admission = Arc::new(Semaphore::new(1));
        let begin = Instant::now();
        let chunks = vec![vec![1; PIECE_BYTES]; QUEUED_PIECES];
        let (_body, accepted) = start(&admission, Duration::ZERO, chunks).await;
        assert_eq!(accepted, QUEUED_PIECES);
        released(&admission).await;
        let earned = lifetime(Duration::ZERO, QUEUED_PIECES * PIECE_BYTES);
        assert!(begin.elapsed() >= earned, "{:?}", begin.elapsed());
    }

    #[tokio::test]
    async fn the_queue_holds_small_pieces_of_a_large_object() {
        let admission = Arc::new(Semaphore::new(1));
        let data: Vec<u8> = (0..5 * PIECE_BYTES + 1).map(|n| (n % 251) as u8).collect();
        let permit = Arc::clone(&admission).try_acquire_owned().unwrap();
        let copy = data.clone();
        let body = stream(permit, Instant::now(), LONG, move |emit| {
            assert!(emit(copy))
        });
        let pieces: Vec<Bytes> = body
            .into_data_stream()
            .map(|piece| piece.unwrap())
            .collect()
            .await;
        assert_eq!(pieces.len(), 6);
        assert!(pieces.iter().all(|piece| piece.len() <= PIECE_BYTES));
        assert_eq!(pieces.concat(), data);
        released(&admission).await;
    }

    #[test]
    fn sent_bytes_earn_time_at_the_slowest_rate() {
        let second = Duration::from_secs(1);
        assert_eq!(lifetime(second, 0), second);
        assert_eq!(lifetime(second, 500_000), second * 3 / 2);
        assert_eq!(lifetime(GRACE, 32_000_000), 62 * second);
    }

    /// It takes a piece in time, each time, and is still too slow.
    #[tokio::test]
    async fn a_reader_that_trickles_loses_its_place() {
        let admission = Arc::new(Semaphore::new(1));
        let permit = Arc::clone(&admission).try_acquire_owned().unwrap();
        let grace = Duration::from_millis(200);
        let body = stream(permit, Instant::now(), grace, |emit| {
            emit(vec![1; 40 * PIECE_BYTES]);
        });
        let mut pieces = body.into_data_stream();
        for _ in 0..20 {
            tokio::time::sleep(grace / 2).await;
            let _ = pieces.next().await;
        }
        assert_eq!(admission.available_permits(), 1);
    }

    #[tokio::test]
    async fn a_reader_that_keeps_up_with_a_slow_repository_gets_everything() {
        let admission = Arc::new(Semaphore::new(1));
        let permit = Arc::clone(&admission).try_acquire_owned().unwrap();
        let body = stream(permit, Instant::now(), SHORT, |emit| {
            for piece in 0..3 {
                std::thread::sleep(SHORT);
                assert!(emit(vec![piece]));
            }
        });
        let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        assert_eq!(&bytes[..], [0, 1, 2]);
        released(&admission).await;
    }

    #[tokio::test]
    async fn a_panic_frees_the_place_and_ends_the_body_without_its_mark() {
        let admission = Arc::new(Semaphore::new(1));
        let permit = Arc::clone(&admission).try_acquire_owned().unwrap();
        let body = stream(permit, Instant::now(), LONG, |emit| {
            assert!(emit(b"TBOS".to_vec()));
            panic!("read failed");
        });
        let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        assert_eq!(&bytes[..], b"TBOS");
        let mut answers = object_stream::AnswerReader::new(&bytes[..], 1).unwrap();
        assert!(answers.next_answer().is_err());
        released(&admission).await;
    }

    /// A link of 300 KB/s loses its place several times, and each time it has
    /// got further.
    #[tokio::test]
    async fn a_slow_link_gets_everything_in_several_streams() {
        const OBJECT: usize = 20_000;
        let admission = Arc::new(Semaphore::new(1));
        let objects: Vec<Vec<u8>> = (0..40).map(|n| vec![n; OBJECT]).collect();
        let mut received: Vec<Vec<u8>> = Vec::new();
        let mut streams = 0;
        while received.len() < objects.len() {
            streams += 1;
            let permit = Arc::clone(&admission).acquire_owned().await.unwrap();
            let rest = objects[received.len()..].to_vec();
            let asked = rest.len();
            let body = stream(permit, Instant::now(), 6 * SHORT, move |emit| {
                let mut chunk = Vec::new();
                object_stream::push_header(&mut chunk);
                for object in rest {
                    object_stream::push_answer(&mut chunk, &object_stream::Answer::Found(object));
                    if !emit(std::mem::take(&mut chunk)) {
                        return;
                    }
                }
                object_stream::push_end(&mut chunk, asked);
                emit(chunk);
            });
            let mut pieces = body.into_data_stream();
            let mut bytes = Vec::new();
            while let Some(piece) = pieces.next().await {
                let piece = piece.unwrap();
                tokio::time::sleep(Duration::from_secs_f64(piece.len() as f64 / 300_000.0)).await;
                bytes.extend(piece);
            }
            let before = received.len();
            let mut answers = object_stream::AnswerReader::new(&bytes[..], asked).unwrap();
            while let Ok(Some(object_stream::Answer::Found(data))) = answers.next_answer() {
                received.push(data);
            }
            assert!(received.len() > before, "stream {streams} brought nothing");
        }
        assert!(streams > 1);
        assert_eq!(received, objects);
    }
}
