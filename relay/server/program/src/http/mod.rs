//! The relay's HTTP endpoints (`spec/sync.md` section 4.1): the WebSocket at `/v1/sync`
//! (`socket`), the blob requests (`blobs`), the app's server's requests about accounts
//! (`accounts`), and `/v1/health`. Each request becomes a
//! [`Command`] to the relay's thread.
//!
//! HTTP is plain: TLS is ended in front of the relay, by a proxy or the host's load balancer
//! (the crate's README). Before a request reaches the relay's thread, the program's own limits
//! apply: connections open at once, overall (`at_limit`) and per client address (`limits`),
//! requests a second per address, the memory for bytes in flight (blob transfers apart from
//! WebSocket messages, and those from large replies), and time limits on reading a request's
//! headers (10 seconds) and on writing an answer (`write_deadline`, a minute), and the bytes a
//! WebSocket reads before a login (`read_limit`). Requests from web pages are let through from
//! the relay's own origin and the origins the operator lists (`cors`).

mod accounts;
mod at_limit;
mod blobs;
pub(crate) mod cors;
mod limits;
mod read_limit;
mod socket;
mod write_deadline;

use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use cairndb_sync::protocol::{Body as MessageBody, ErrorCode, Message, Value};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::TcpListener;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use tower_service::Service;

use crate::actor::Command;
use crate::config::Config;
use crate::keys::AccountKeys;
use crate::network::Network;
use crate::object_storage::ObjectStorage;
use at_limit::Place;
use blobs::MovedBlobs;
use limits::{AddressSlot, Addresses, Rates, Transfers};

/// How long a client has to send a request's headers.
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);
/// How long to wait after a failed accept before the next.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);
/// How long, once the relay has stopped, each WebSocket has to write its `goodbye` and
/// close, and other connections to end, before the program ends anyway.
const STOP_DRAIN: Duration = Duration::from_secs(5);

/// What every request handler shares.
struct Shared {
    commands: mpsc::Sender<Command>,
    next_connection: AtomicU64,
    client_address_header: Option<String>,
    trusted_proxies: Vec<Network>,
    /// Whether a connection that is not from a trusted proxy has sent the client address
    /// header: told once, as a sign that the proxy is not listed.
    warned_untrusted: AtomicBool,
    /// The memory for WebSocket messages read and not yet handled, one permit a byte. Large
    /// replies have memory of their own ([`crate::reply_memory`]), so that a client that does
    /// not read them never holds up another's messages.
    budget: Arc<Semaphore>,
    /// The memory for blob transfers in flight, upload parts and download answers, one permit
    /// a byte: apart from [`Shared::budget`], so that slow transfers never hold up sync.
    transfer_budget: Arc<Semaphore>,
    /// How much that is in all.
    transfer_bytes: usize,
    /// The downloads of what the operator's object storage holds, if there is one.
    moved: Option<MovedBlobs>,
    /// The connections each client address holds open.
    addresses: Arc<Addresses>,
    /// The blob uploads and downloads each client address, and each session token, has in
    /// flight.
    transfers: Transfers,
    rates: Rates,
    /// The relay's largest blob, given with `tooLarge`.
    max_blob_bytes: u64,
    /// The cookie that carries the app's token when no header does, for the app's access hook.
    app_token_cookie: String,
    /// The keys with which the app's server asks about accounts; none when it may not.
    account_keys: AccountKeys,
    /// The relay's own origin, as a browser writes it: always let in (`cors`).
    own_origin: Option<String>,
    /// The web origins whose pages may make requests (`cors`). None: no CORS headers, and a
    /// request with an `Origin` other than [`Shared::own_origin`] is refused.
    allowed_origins: Vec<String>,
}

/// A connection's places in the connection limits, overall and for its address. When it
/// becomes a WebSocket, the HTTP connection ends while the socket stays open: the WebSocket
/// takes them, and gives them back when it closes.
#[derive(Clone)]
struct Places(Arc<Mutex<Option<Held>>>);

/// A connection's place overall, and for its address unless it is from a trusted proxy.
type Held = (OwnedSemaphorePermit, Option<AddressSlot>);

impl Places {
    fn take(&self) -> Option<Held> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

/// Who a request is from: the client's address, and whether it came through a trusted proxy
/// (whose own connection does not count against the client's address).
#[derive(Clone, Copy)]
struct Client {
    address: IpAddr,
    proxied: bool,
}

/// Serves the relay on `listener` until `stop` is ready; then stops the relay's thread, which
/// says `goodbye` to every WebSocket and closes the store, and gives the connections a few
/// seconds to end. Bytes in flight take memory from the three shares of the buffer that `config`
/// gives: WebSocket messages and blob transfers here, large replies on the relay's thread.
pub async fn serve(
    listener: TcpListener,
    commands: mpsc::Sender<Command>,
    storage: Option<Arc<ObjectStorage>>,
    config: &Config,
    stop: impl Future<Output = ()>,
) {
    // Downloads from the object storage have a share of their own, so that a slow storage never
    // holds up uploads and what the relay's store serves.
    let moved_bytes = storage.as_ref().map_or(0, |_| config.moved_bytes());
    let moved = storage.map(|storage| MovedBlobs::new(storage, moved_bytes));
    let transfer_bytes = config.transfer_bytes - moved_bytes;
    let shared = Arc::new(Shared {
        commands,
        next_connection: AtomicU64::new(1),
        client_address_header: config.client_address_header.clone(),
        trusted_proxies: config.trusted_proxies.clone(),
        warned_untrusted: AtomicBool::new(false),
        budget: Arc::new(Semaphore::new(config.message_bytes())),
        transfer_budget: Arc::new(Semaphore::new(transfer_bytes)),
        transfer_bytes,
        moved,
        addresses: Arc::new(Addresses::new(config.connections_per_address)),
        transfers: Transfers::new(config.transfers_at_once()),
        rates: Rates::new(),
        max_blob_bytes: config.settings.max_blob_bytes,
        app_token_cookie: config.app_token_cookie.clone(),
        account_keys: config.account_keys.clone(),
        own_origin: cors::normalize(&config.settings.origin),
        allowed_origins: config.allowed_origins.clone(),
    });
    let mut router = Router::new()
        .route("/v1/health", get(health))
        .route("/v1/sync", get(socket::sync_socket).post(plain_request))
        .route(
            "/v1/blobs/{sync_id}/{address}",
            get(blobs::blob)
                .head(blobs::blob)
                .put(blobs::blob)
                .delete(blobs::blob),
        );
    if !shared.account_keys.is_empty() {
        let account = get(accounts::account)
            .put(accounts::account)
            .delete(accounts::account);
        router = router.route("/v1/accounts/{account}", account);
    }
    let router = router.with_state(shared.clone());
    let open = Arc::new(Semaphore::new(config.max_connections));
    tokio::select! {
        () = accept(&listener, &router, &shared, &open) => {}
        () = stop => {}
    }
    drop(listener);
    eprintln!("cairndb-relay: stopping");
    let (reply, stopped) = oneshot::channel();
    if shared.commands.send(Command::Stop { reply }).is_ok() {
        let _ = stopped.await;
    }
    // Each connection gives its places back when it ends: wait for all of them, a while.
    let all = u32::try_from(config.max_connections).unwrap_or(u32::MAX);
    let _ = tokio::time::timeout(STOP_DRAIN, open.acquire_many(all)).await;
}

/// Accepts connections and serves each on a task of its own, for ever.
async fn accept(
    listener: &TcpListener,
    router: &Router,
    shared: &Arc<Shared>,
    open: &Arc<Semaphore>,
) {
    let past = at_limit::places();
    loop {
        // At most `max_connections` at once, and a few more for the health check.
        let Some(place) = at_limit::next_place(open, &past).await else {
            return;
        };
        // An error here is passing, such as running out of file handles: the relay keeps
        // serving the connections it has and tries again shortly.
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                eprintln!("cairndb-relay: accepting a connection: {error}");
                tokio::time::sleep(ACCEPT_RETRY).await;
                continue;
            }
        };
        let place = match place {
            Place::Within(place) => place,
            // One may have closed since the relay began to wait for this connection.
            Place::Past(past) => {
                let Ok(place) = open.clone().try_acquire_owned() else {
                    at_limit::serve(stream, shared.clone(), past);
                    continue;
                };
                place
            }
        };
        // A connection from a proxy carries many clients: they count by the address it gives.
        let from_proxy = is_trusted(shared, peer);
        let slot = if from_proxy {
            None
        } else {
            let Some(slot) = shared.addresses.take(peer.ip()) else {
                continue;
            };
            Some(slot)
        };
        let router = router.clone();
        let shared = shared.clone();
        let places = Places(Arc::new(Mutex::new(Some((place, slot)))));
        // Off for HTTP; a WebSocket turns it on until its login.
        let meter = Arc::new(read_limit::ReadMeter::default());
        let socket =
            read_limit::ReadLimit::new(write_deadline::WriteDeadline::new(stream), meter.clone());
        tokio::spawn(async move {
            let held = places.clone();
            let service = hyper::service::service_fn(move |mut request| {
                let router = router.clone();
                let shared = shared.clone();
                request.extensions_mut().insert(held.clone());
                request.extensions_mut().insert(meter.clone());
                async move { admit(&shared, router, request, peer, from_proxy).await }
            });
            let mut http = hyper::server::conn::http1::Builder::new();
            http.timer(TokioTimer::new())
                .header_read_timeout(HEADER_TIMEOUT);
            // A connection that fails or times out just ends.
            let _ = http
                .serve_connection(TokioIo::new(socket), service)
                .with_upgrades()
                .await;
            // Unless a WebSocket took them, the connection's places are given back here.
            drop(places);
        });
    }
}

/// Finds who `request` is from and counts it against its address's rate, then hands it to
/// `router`.
async fn admit(
    shared: &Shared,
    mut router: Router,
    mut request: Request<hyper::body::Incoming>,
    peer: SocketAddr,
    from_proxy: bool,
) -> Result<Response, Infallible> {
    let Some(address) = client_address(shared, request.headers(), peer, from_proxy) else {
        return Ok(refusal(ErrorCode::Malformed));
    };
    // The app's server asks for all its users from one address, so its requests do not count.
    let is_app_server = accounts::is_app_server(shared, &request);
    if !is_app_server && let Err(wait) = shared.rates.count(address, Instant::now()) {
        return Ok(refusal_with(ErrorCode::RateLimited, Value::Uint(wait)));
    }
    request.extensions_mut().insert(Client {
        address,
        proxied: from_proxy && shared.client_address_header.is_some(),
    });
    let origin = cors::origin(
        &shared.allowed_origins,
        shared.own_origin.as_deref(),
        request.headers(),
    );
    if cors::is_preflight(request.method()) && origin != cors::Origin::Unchecked {
        return Ok(cors::preflight(&origin));
    }
    // A page on an origin that is not listed: no blob request and no WebSocket.
    if origin == cors::Origin::Refused {
        return Ok(StatusCode::FORBIDDEN.into_response());
    }
    let mut response = router.call(request).await?;
    cors::allow(&origin, &mut response);
    Ok(response)
}

/// Whether `peer` is a proxy whose client address header is read.
fn is_trusted(shared: &Shared, peer: SocketAddr) -> bool {
    shared.client_address_header.is_some()
        && shared.trusted_proxies.iter().any(|n| n.contains(peer.ip()))
}

/// `GET /v1/health`: `ok` while the relay's thread answers, 503 otherwise.
async fn health(State(shared): State<Arc<Shared>>) -> Response {
    let (reply, answer) = oneshot::channel();
    let asked = shared.commands.send(Command::Health { reply }).is_ok();
    if asked && answer.await.is_ok() {
        "ok".into_response()
    } else {
        StatusCode::SERVICE_UNAVAILABLE.into_response()
    }
}

/// `POST /v1/sync` (4.3) is not served yet: devices use the WebSocket.
async fn plain_request() -> StatusCode {
    StatusCode::NOT_IMPLEMENTED
}

/// The client's address: the last value of the client address header on a connection from a
/// trusted proxy, the one that proxy added; otherwise, or when a trusted proxy sent none (as
/// its own health checks do), the connection's own. `None` when the value is not an address,
/// with or without a port.
fn client_address(
    shared: &Shared,
    headers: &HeaderMap,
    peer: SocketAddr,
    from_proxy: bool,
) -> Option<IpAddr> {
    let Some(name) = &shared.client_address_header else {
        return Some(peer.ip());
    };
    let values = headers.get_all(name.as_str());
    let Some(last) = values.iter().next_back() else {
        return Some(peer.ip());
    };
    if !from_proxy {
        if !shared.warned_untrusted.swap(true, Ordering::Relaxed) {
            // No address is written to the logs (spec/sync.md 10.1).
            eprintln!(
                "cairndb-relay: warning: a connection from an address not in \
                 CAIRNDB_RELAY_TRUSTED_PROXIES sent {name}: its own address counts (told once)"
            );
        }
        return Some(peer.ip());
    }
    let value = last.to_str().ok()?.rsplit(',').next()?.trim();
    value
        .parse()
        .ok()
        .or_else(|| value.parse::<SocketAddr>().ok().map(|a| a.ip()))
}

/// The largest app token read from a request.
const MAX_APP_TOKEN: usize = 8 << 10;

/// The header that carries the app's token.
const APP_TOKEN_HEADER: &str = "cairndb-app-token";

/// The app's token in `headers`, for the app's access hook: the `cairndb-app-token` header's
/// value as it came, or else the value of the app token cookie, as a browser's WebSocket sends
/// it; `None` without either. `malformed` when the header or the cookie comes more than once or
/// its value is over 8 KiB, so that a hook never sees a token cut short or one of two chosen
/// for it.
fn app_token(shared: &Shared, headers: &HeaderMap) -> Result<Option<Vec<u8>>, ErrorCode> {
    let mut values = headers.get_all(APP_TOKEN_HEADER).iter();
    if let Some(value) = values.next() {
        if values.next().is_some() || value.len() > MAX_APP_TOKEN {
            return Err(ErrorCode::Malformed);
        }
        return Ok(Some(value.as_bytes().to_vec()));
    }
    let mut found: Option<&[u8]> = None;
    for line in headers.get_all(header::COOKIE) {
        for pair in line.as_bytes().split(|&b| b == b';') {
            let pair = pair.trim_ascii();
            let Some(at) = pair.iter().position(|&b| b == b'=') else {
                continue;
            };
            if pair[..at] != *shared.app_token_cookie.as_bytes() {
                continue;
            }
            let value = &pair[at + 1..];
            if found.is_some() || value.len() > MAX_APP_TOKEN {
                return Err(ErrorCode::Malformed);
            }
            found = Some(value);
        }
    }
    Ok(found.map(<[u8]>::to_vec))
}

/// Sends `command` to the relay's thread and waits for its answer.
async fn ask<T>(
    shared: &Shared,
    command: Command,
    answer: oneshot::Receiver<Result<T, ErrorCode>>,
) -> Result<T, ErrorCode> {
    shared
        .commands
        .send(command)
        .map_err(|_| ErrorCode::Internal)?;
    answer.await.map_err(|_| ErrorCode::Internal)?
}

/// A refused request: the HTTP status for `code`, and the `error` message (section 13) as the
/// body, in CBOR.
fn refusal(code: ErrorCode) -> Response {
    refusal_with(code, Value::Null)
}

/// As [`refusal`], with the error's value (section 13), such as the limit of `tooLarge`.
fn refusal_with(code: ErrorCode, value: Value) -> Response {
    let status = match code {
        ErrorCode::Malformed => StatusCode::BAD_REQUEST,
        ErrorCode::Unauthenticated => StatusCode::UNAUTHORIZED,
        ErrorCode::DeviceRemoved | ErrorCode::NotDevice => StatusCode::FORBIDDEN,
        ErrorCode::BlobNotFound | ErrorCode::UnknownDatabase => StatusCode::NOT_FOUND,
        ErrorCode::Conflict => StatusCode::CONFLICT,
        ErrorCode::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
        ErrorCode::AddressMismatch => StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::QuotaExceeded => StatusCode::INSUFFICIENT_STORAGE,
        ErrorCode::RateLimited => StatusCode::TOO_MANY_REQUESTS,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    refused(status, code, value)
}

/// `status`, with the `error` message for `code` and `value` as the body.
fn refused(status: StatusCode, code: ErrorCode, value: Value) -> Response {
    let body = MessageBody::Error {
        code: code.code(),
        value,
    };
    let content_type = HeaderValue::from_static("application/cbor");
    (
        status,
        [(header::CONTENT_TYPE, content_type)],
        Message::new(0, body).encode(),
    )
        .into_response()
}
