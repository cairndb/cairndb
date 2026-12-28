//! What the relay answers when as many connections are open as it allows: its health check, so
//! that a full relay is not taken for a broken one and started again, and to everything else a
//! refusal at once, so that a device tries again later instead of waiting for nothing.

use std::convert::Infallible;
use std::net::IpAddr;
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

/// How many connections past the limit are open at once, from anywhere, and how long each may be.
/// They count towards no other limit, and have none per address, since behind a proxy all come
/// from one.
const PLACES: usize = 14;
const LIFE: Duration = Duration::from_secs(2);
/// How many more there are for this host's own, so that others that hold the rest never keep the
/// health check of the relay's container from being answered, and how long each may be: as long as
/// `cairndb-relay health` waits.
const OWN_PLACES: usize = 2;
const OWN_LIFE: Duration = Duration::from_secs(5);
/// The bytes of a request's headers kept in memory: an app token may have 8 KiB.
const BUFFER: usize = 16 << 10;
/// The wait told with a refusal, in milliseconds.
const RETRY: u64 = 5_000;

/// The places past the limit.
pub(super) struct Past {
    anyone: Arc<Semaphore>,
    own: Arc<Semaphore>,
}

/// A place for the next connection, taken before it is known who it is from.
pub(super) enum Place {
    /// Within `max_connections`.
    Within(OwnedSemaphorePermit),
    /// Past it, for anyone.
    Anyone(OwnedSemaphorePermit),
    /// Past it, for this host's own.
    Own(OwnedSemaphorePermit),
}

impl Past {
    pub(super) fn new() -> Self {
        Self {
            anyone: Arc::new(Semaphore::new(PLACES)),
            own: Arc::new(Semaphore::new(OWN_PLACES)),
        }
    }

    /// Waits for a place in `open`, or else past it.
    pub(super) async fn next(&self, open: &Arc<Semaphore>) -> Option<Place> {
        tokio::select! {
            biased;
            place = open.clone().acquire_owned() => place.ok().map(Place::Within),
            place = self.anyone.clone().acquire_owned() => place.ok().map(Place::Anyone),
            place = self.own.clone().acquire_owned() => place.ok().map(Place::Own),
        }
    }

    /// The place past the limit that a connection from `peer` gets when `held` was taken for it,
    /// and how long it may be open; `None` when only this host's own are left and it is not one.
    fn settle(&self, held: Place, peer: IpAddr) -> Option<(OwnedSemaphorePermit, Duration)> {
        let own = peer.to_canonical().is_loopback();
        let (place, for_own) = match held {
            Place::Own(place) => (place, true),
            Place::Within(place) | Place::Anyone(place) => (place, false),
        };
        let free = |places: &Arc<Semaphore>| places.clone().try_acquire_owned().ok();
        match (for_own, own) {
            (true, true) => Some((place, OWN_LIFE)),
            (true, false) => free(&self.anyone).map(|place| (place, LIFE)),
            (false, true) => {
                Some(free(&self.own).map_or((place, LIFE), |longer| (longer, OWN_LIFE)))
            }
            (false, false) => Some((place, LIFE)),
        }
    }

    /// Answers one request on `stream`, from `peer`, in a task that holds its place and ends in
    /// time, or closes it when there is no place for it.
    pub(super) fn serve(&self, stream: TcpStream, peer: IpAddr, shared: Arc<Shared>, held: Place) {
        let Some((place, life)) = self.settle(held, peer) else {
            return;
        };
        tokio::spawn(async move {
            let service =
                hyper::service::service_fn(move |request| answer(shared.clone(), request));
            let http = hyper::server::conn::http1::Builder::new()
                .keep_alive(false)
                .max_buf_size(BUFFER)
                .serve_connection(TokioIo::new(stream), service);
            // A connection that fails or takes too long just ends.
            let _ = tokio::time::timeout(life, http).await;
            drop(place);
        });
    }
}

async fn answer(shared: Arc<Shared>, request: Request<Incoming>) -> Result<Response, Infallible> {
    let reads = matches!(*request.method(), Method::GET | Method::HEAD);
    if reads && request.uri().path() == "/v1/health" {
        return Ok(health(State(shared)).await);
    }
    Ok(refused(
        StatusCode::SERVICE_UNAVAILABLE,
        ErrorCode::Unavailable,
        Value::Uint(RETRY),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// However many connections others hold, the next one from this host gets a place.
    #[tokio::test]
    async fn others_never_take_the_places_of_this_hosts_own() {
        let (past, open) = (Past::new(), Arc::new(Semaphore::new(0)));
        let other = IpAddr::from([203, 0, 113, 9]);
        let mut held = Vec::new();
        for _ in 0..PLACES {
            let place = past.next(&open).await.unwrap();
            let (place, life) = past.settle(place, other).expect("a place");
            assert_eq!(life, LIFE);
            held.push(place);
        }
        for _ in 0..100 {
            let place = past.next(&open).await.unwrap();
            assert!(past.settle(place, other).is_none(), "closed at once");
        }
        for own in ["127.0.0.1", "::ffff:127.0.0.1"] {
            let place = past.next(&open).await.unwrap();
            let (place, life) = past.settle(place, own.parse().unwrap()).expect("a place");
            assert_eq!(life, OWN_LIFE);
            held.push(place);
        }
        // With all taken, the next waits until one ends, and may take any that is free.
        let wait = Duration::from_millis(20);
        assert!(tokio::time::timeout(wait, past.next(&open)).await.is_err());
        drop(held.remove(0));
        let place = past.next(&open).await.unwrap();
        assert!(past.settle(place, "::1".parse().unwrap()).is_some());
    }
}
