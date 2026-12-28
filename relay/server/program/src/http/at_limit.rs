//! What the relay answers when as many connections are open as it allows: its health check, so
//! that a full relay is not taken for a broken one and started again, and to everything else a
//! refusal at once, so that a device tries again later instead of waiting for nothing.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use cairndb_sync::protocol::{ErrorCode, Value};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::{Shared, health, refused};

/// How many connections past the limit are open at once. They count towards no other limit.
const PLACES: usize = 16;
/// How long each of them may be open.
const LIFE: Duration = Duration::from_secs(2);
/// The bytes of a request's headers kept in memory, the least that the HTTP library allows.
const BUFFER: usize = 8 << 10;
/// The wait told with a refusal, in milliseconds.
const RETRY: u64 = 5_000;

/// A place for the next connection.
pub(super) enum Place {
    /// Within `max_connections`.
    Within(OwnedSemaphorePermit),
    /// One of the few past it.
    Past(OwnedSemaphorePermit),
}

/// The places past the limit.
pub(super) fn places() -> Arc<Semaphore> {
    Arc::new(Semaphore::new(PLACES))
}

/// Waits for a place in `open`, or else in `past`.
pub(super) async fn next_place(open: &Arc<Semaphore>, past: &Arc<Semaphore>) -> Option<Place> {
    tokio::select! {
        biased;
        place = open.clone().acquire_owned() => place.ok().map(Place::Within),
        place = past.clone().acquire_owned() => place.ok().map(Place::Past),
    }
}

/// Answers one request on `stream`, in a task that holds `place` and ends within [`LIFE`].
pub(super) fn serve(stream: TcpStream, shared: Arc<Shared>, place: OwnedSemaphorePermit) {
    tokio::spawn(async move {
        let service = hyper::service::service_fn(move |request| answer(shared.clone(), request));
        let http = hyper::server::conn::http1::Builder::new()
            .keep_alive(false)
            .max_buf_size(BUFFER)
            .serve_connection(TokioIo::new(stream), service);
        // A connection that fails or takes too long just ends.
        let _ = tokio::time::timeout(LIFE, http).await;
        drop(place);
    });
}

async fn answer(shared: Arc<Shared>, request: Request<Incoming>) -> Result<Response, Infallible> {
    if request.method() == Method::GET && request.uri().path() == "/v1/health" {
        return Ok(health(State(shared)).await);
    }
    Ok(refused(
        StatusCode::SERVICE_UNAVAILABLE,
        ErrorCode::Unavailable,
        Value::Uint(RETRY),
    ))
}
