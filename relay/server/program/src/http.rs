//! The relay's HTTP endpoints (`spec/sync.md` section 4.1): the WebSocket at `/v1/sync`, the
//! blob requests, and `/v1/health`. Each request becomes a [`Command`] to the relay's thread.
//!
//! HTTP is plain: TLS is ended in front of the relay, by a proxy or the host's load balancer
//! (the crate's README). A connection that has not sent its request's headers
//! within 10 seconds is dropped, and an upload that sends nothing for 30 seconds ends.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::ws::{CloseFrame, Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Extension, Path, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use cairndb_sync::protocol::{Body as MessageBody, ErrorCode, MAX_MESSAGE_BYTES, Message, Value};
use http_body_util::BodyExt;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, mpsc::unbounded_channel, oneshot};
use tower_service::Service;

use crate::actor::{BlobKey, Command, ToConnection};

/// How long a client has to send a request's headers.
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);
/// How long an upload may send nothing before it ends.
const BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// The bytes of an upload stored at once: each is one transaction of the store.
const UPLOAD_PART: usize = 4 << 20;
/// Requests on one WebSocket that may wait for their replies (section 14).
const WAITING_REQUESTS: usize = 32;
/// How long sending to a client may take before the connection is dropped.
const SEND_TIMEOUT: Duration = Duration::from_secs(30);

/// What every request handler shares.
struct Shared {
    commands: mpsc::Sender<Command>,
    next_connection: AtomicU64,
    client_address_header: Option<String>,
}

/// The address a connection comes from.
#[derive(Clone, Copy)]
struct Peer(SocketAddr);

/// How long to wait after a failed accept before the next.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

/// Serves the relay on `listener` until the process ends.
pub async fn serve(
    listener: TcpListener,
    commands: mpsc::Sender<Command>,
    client_address_header: Option<String>,
) {
    let shared = Arc::new(Shared {
        commands,
        next_connection: AtomicU64::new(1),
        client_address_header,
    });
    let router = Router::new()
        .route("/v1/health", get(health))
        .route("/v1/sync", get(sync_socket).post(plain_request))
        .route(
            "/v1/blobs/{sync_id}/{address}",
            get(blob).head(blob).put(blob).delete(blob),
        )
        .with_state(shared);
    loop {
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
        let router = router.clone();
        tokio::spawn(async move {
            let service = hyper::service::service_fn(move |mut request| {
                request.extensions_mut().insert(Peer(peer));
                let mut router = router.clone();
                async move { router.call(request).await }
            });
            let mut http = hyper::server::conn::http1::Builder::new();
            http.timer(TokioTimer::new())
                .header_read_timeout(HEADER_TIMEOUT);
            // A connection that fails or times out just ends.
            let _ = http
                .serve_connection(TokioIo::new(stream), service)
                .with_upgrades()
                .await;
        });
    }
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

/// `GET /v1/sync`: a WebSocket to the relay (4.2).
async fn sync_socket(
    State(shared): State<Arc<Shared>>,
    Extension(Peer(peer)): Extension<Peer>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let Some(address) = client_address(&shared, &headers, peer) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let id = shared.next_connection.fetch_add(1, Ordering::Relaxed);
    let (to, from_relay) = unbounded_channel();
    let (reply, answer) = oneshot::channel();
    let connect = Command::Connect {
        id,
        address,
        to,
        reply,
    };
    if shared.commands.send(connect).is_err() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    match answer.await {
        Ok(Ok(())) => {}
        Ok(Err(code)) => return refusal(code),
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
    let failed = shared.commands.clone();
    upgrade
        .max_message_size(MAX_MESSAGE_BYTES)
        .max_frame_size(MAX_MESSAGE_BYTES)
        .on_failed_upgrade(move |_| {
            let _ = failed.send(Command::Closed { id });
        })
        .on_upgrade(move |socket| connection(socket, id, from_relay, shared))
}

/// One WebSocket: its messages to the relay, and the relay's to it, until either side closes.
async fn connection(
    mut socket: WebSocket,
    id: u64,
    mut from_relay: tokio::sync::mpsc::UnboundedReceiver<ToConnection>,
    shared: Arc<Shared>,
) {
    // At most 32 requests wait for their replies (section 14): past that, the connection is
    // not read until the relay answers one, so a client cannot queue more in memory.
    let places = Arc::new(Semaphore::new(WAITING_REQUESTS));
    loop {
        tokio::select! {
            incoming = socket.recv(), if places.available_permits() > 0 => match incoming {
                Some(Ok(WsMessage::Binary(bytes))) => {
                    let Ok(place) = places.clone().try_acquire_owned() else {
                        break;
                    };
                    let message = Command::Message { id, bytes: bytes.to_vec(), place };
                    if shared.commands.send(message).is_err() {
                        break;
                    }
                }
                // A text message is not valid (4.2).
                Some(Ok(WsMessage::Text(_))) => {
                    refuse(&mut socket, ErrorCode::Malformed, Value::Null, 1002).await;
                    break;
                }
                Some(Ok(WsMessage::Ping(_) | WsMessage::Pong(_))) => {}
                Some(Ok(WsMessage::Close(_))) | None => break,
                Some(Err(error)) => {
                    if is_too_large(error) {
                        let limit = Value::Uint(MAX_MESSAGE_BYTES as u64);
                        refuse(&mut socket, ErrorCode::TooLarge, limit, 1009).await;
                    }
                    break;
                }
            },
            out = from_relay.recv() => match out {
                Some(ToConnection::Send(message)) => {
                    // A client that does not read for 30 seconds is closed.
                    let sent = socket.send(WsMessage::Binary(message.into()));
                    if !matches!(tokio::time::timeout(SEND_TIMEOUT, sent).await, Ok(Ok(()))) {
                        break;
                    }
                }
                Some(ToConnection::Close(code)) => {
                    close(&mut socket, code).await;
                    break;
                }
                None => break,
            },
        }
    }
    // The relay forgets the connection; if it closed it itself, it already has.
    let _ = shared.commands.send(Command::Closed { id });
}

/// Whether a WebSocket error is a message over the size limit.
fn is_too_large(error: axum::Error) -> bool {
    error
        .into_inner()
        .downcast_ref::<tungstenite::Error>()
        .is_some_and(|e| matches!(e, tungstenite::Error::Capacity(_)))
}

/// Sends an `error` message, then closes with `code`.
async fn refuse(socket: &mut WebSocket, error: ErrorCode, value: Value, code: u16) {
    let body = MessageBody::Error {
        code: error.code(),
        value,
    };
    let bytes = Message::new(0, body).encode();
    let _ = tokio::time::timeout(SEND_TIMEOUT, socket.send(WsMessage::Binary(bytes.into()))).await;
    close(socket, code).await;
}

async fn close(socket: &mut WebSocket, code: u16) {
    let frame = CloseFrame {
        code,
        reason: "".into(),
    };
    let _ = tokio::time::timeout(SEND_TIMEOUT, socket.send(WsMessage::Close(Some(frame)))).await;
}

/// `POST /v1/sync` (4.3) is not served yet: devices use the WebSocket.
async fn plain_request() -> StatusCode {
    StatusCode::NOT_IMPLEMENTED
}

/// The client's address: the connection's, or the last value of the header a proxy in front
/// sets, when the operator named one. `None` when that header is missing or not an address.
fn client_address(shared: &Shared, headers: &HeaderMap, peer: SocketAddr) -> Option<IpAddr> {
    let Some(name) = &shared.client_address_header else {
        return Some(peer.ip());
    };
    let value = headers
        .get_all(name.as_str())
        .iter()
        .next_back()?
        .to_str()
        .ok()?;
    value.rsplit(',').next()?.trim().parse().ok()
}

/// Every blob request (4.1), by its method.
async fn blob(
    State(shared): State<Arc<Shared>>,
    Path((sync_id, address)): Path<(String, String)>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let (Some(sync_id), Some(address)) = (hex::<16>(&sync_id), hex::<32>(&address)) else {
        return refusal(ErrorCode::Malformed);
    };
    let Some(token) = bearer(&headers) else {
        return refusal(ErrorCode::Unauthenticated);
    };
    let key = BlobKey {
        token,
        sync_id,
        address,
    };
    let result = match method {
        Method::PUT => put_blob(&shared, key, &uri, &headers, body).await,
        Method::HEAD => blob_length(&shared, key).await,
        Method::GET => get_blob(&shared, key, &headers).await,
        Method::DELETE => delete_blob(&shared, key).await,
        _ => Ok(StatusCode::METHOD_NOT_ALLOWED.into_response()),
    };
    result.unwrap_or_else(refusal)
}

/// `PUT`: the body is stored a part at a time, from the offset `Content-Range` gives (0
/// without it). 200 once the blob is whole, 202 while parts are missing.
async fn put_blob(
    shared: &Shared,
    key: BlobKey,
    uri: &Uri,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, ErrorCode> {
    let snapshot = uri
        .query()
        .is_some_and(|q| q.split('&').any(|pair| pair == "snapshot=1"));
    let (start, length, size) = if let Some(range) = headers.get(header::CONTENT_RANGE) {
        content_range(range).ok_or(ErrorCode::Malformed)?
    } else {
        let length = headers
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()?.parse().ok())
            .ok_or(ErrorCode::Malformed)?;
        (0, length, length)
    };
    // The token and the access hook first, so that a refused client sends no bytes in.
    let (reply, answer) = oneshot::channel();
    ask(shared, Command::BlobLength { key, reply }, answer).await?;
    let mut body = body;
    let mut part = Vec::new();
    let mut received: u64 = 0;
    let mut stored = 0;
    loop {
        let frame = tokio::time::timeout(BODY_IDLE_TIMEOUT, body.frame())
            .await
            .map_err(|_| ErrorCode::Malformed)?;
        let data = match frame {
            Some(Ok(frame)) => frame.into_data().unwrap_or_default(),
            Some(Err(_)) => return Err(ErrorCode::Malformed),
            None => break,
        };
        received += data.len() as u64;
        if received > length {
            return Err(ErrorCode::Malformed);
        }
        part.extend_from_slice(&data);
        if part.len() >= UPLOAD_PART {
            let offset = start + received - part.len() as u64;
            let bytes = std::mem::take(&mut part);
            stored = put_part(shared, &key, offset, size, bytes, snapshot).await?;
        }
    }
    if received != length {
        return Err(ErrorCode::Malformed);
    }
    if !part.is_empty() || length == 0 {
        let offset = start + received - part.len() as u64;
        stored = put_part(shared, &key, offset, size, part, snapshot).await?;
    }
    let status = if stored == size {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    };
    Ok(status.into_response())
}

async fn put_part(
    shared: &Shared,
    key: &BlobKey,
    offset: u64,
    size: u64,
    bytes: Vec<u8>,
    snapshot: bool,
) -> Result<u64, ErrorCode> {
    let (reply, answer) = oneshot::channel();
    let key = *key;
    ask(
        shared,
        Command::PutBlob {
            key,
            offset,
            size,
            bytes,
            snapshot,
            reply,
        },
        answer,
    )
    .await
}

/// `HEAD`: 404 when there is no such blob; otherwise its size as `Content-Length`, and the
/// bytes stored as `Content-Range` (`bytes 0-{last}/{size}`, or `bytes */{size}` for none).
async fn blob_length(shared: &Shared, key: BlobKey) -> Result<Response, ErrorCode> {
    let (reply, answer) = oneshot::channel();
    let length = ask(shared, Command::BlobLength { key, reply }, answer).await?;
    let Some((stored, size)) = length else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let range = if stored == 0 {
        format!("bytes */{size}")
    } else {
        format!("bytes 0-{}/{size}", stored - 1)
    };
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_LENGTH, size.to_string()),
            (header::CONTENT_RANGE, range),
        ],
    )
        .into_response())
}

/// `GET`, with an optional `Range` of one span: at most 4 MiB of it come back, with
/// `Content-Range` saying which (206); the client asks again for the rest.
async fn get_blob(
    shared: &Shared,
    key: BlobKey,
    headers: &HeaderMap,
) -> Result<Response, ErrorCode> {
    let (start, end) = match headers.get(header::RANGE) {
        Some(range) => byte_range(range).ok_or(ErrorCode::Malformed)?,
        None => (0, None),
    };
    let (reply, answer) = oneshot::channel();
    let command = Command::GetBlob {
        key,
        start,
        end,
        reply,
    };
    let (bytes, size) = match ask(shared, command, answer).await {
        Err(ErrorCode::Malformed) => {
            return Ok(refused(
                StatusCode::RANGE_NOT_SATISFIABLE,
                ErrorCode::Malformed,
            ));
        }
        other => other?,
    };
    if size == 0 {
        return Ok(StatusCode::OK.into_response());
    }
    let whole = start == 0 && bytes.len() as u64 == size;
    if whole && headers.get(header::RANGE).is_none() {
        return Ok((StatusCode::OK, bytes).into_response());
    }
    let last = (start + bytes.len() as u64).saturating_sub(1);
    let range = format!("bytes {start}-{last}/{size}");
    Ok((
        StatusCode::PARTIAL_CONTENT,
        [(header::CONTENT_RANGE, range)],
        bytes,
    )
        .into_response())
}

async fn delete_blob(shared: &Shared, key: BlobKey) -> Result<Response, ErrorCode> {
    let (reply, answer) = oneshot::channel();
    ask(shared, Command::DeleteBlob { key, reply }, answer).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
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

/// A refused blob request: the HTTP status for `code`, and the `error` message (section 13)
/// as the body, in CBOR.
fn refusal(code: ErrorCode) -> Response {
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
    refused(status, code)
}

/// `status`, with the `error` message for `code` as the body.
fn refused(status: StatusCode, code: ErrorCode) -> Response {
    let body = MessageBody::Error {
        code: code.code(),
        value: Value::Null,
    };
    let content_type = HeaderValue::from_static("application/cbor");
    (
        status,
        [(header::CONTENT_TYPE, content_type)],
        Message::new(0, body).encode(),
    )
        .into_response()
}

/// `N` bytes from lower-case hexadecimal.
fn hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let digits = text.as_bytes();
    if digits.len() != 2 * N {
        return None;
    }
    let value = |digit: u8| match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        _ => None,
    };
    let mut out = [0; N];
    for (byte, [high, low]) in out.iter_mut().zip(digits.as_chunks::<2>().0) {
        *byte = value(*high)? << 4 | value(*low)?;
    }
    Some(out)
}

/// The session token of `Authorization: Bearer`, unpadded base64url.
fn bearer(headers: &HeaderMap) -> Option<[u8; 32]> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    // The scheme's name is case-insensitive (RFC 9110 section 11.1).
    let (scheme, token) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    URL_SAFE_NO_PAD.decode(token).ok()?.try_into().ok()
}

/// `Content-Range: bytes {first}-{last}/{size}`: the part's start, its length and the blob's
/// size.
fn content_range(value: &HeaderValue) -> Option<(u64, u64, u64)> {
    let text = value.to_str().ok()?.strip_prefix("bytes ")?;
    let (span, size) = text.split_once('/')?;
    let (first, last) = span.split_once('-')?;
    let (first, last, size): (u64, u64, u64) =
        (first.parse().ok()?, last.parse().ok()?, size.parse().ok()?);
    if first > last || last >= size {
        return None;
    }
    Some((first, last - first + 1, size))
}

/// `Range: bytes={first}-{last}` or `bytes={first}-`: the start, and the end after the last
/// byte if given. One span only.
fn byte_range(value: &HeaderValue) -> Option<(u64, Option<u64>)> {
    let text = value.to_str().ok()?.strip_prefix("bytes=")?;
    let (first, last) = text.split_once('-')?;
    let first: u64 = first.parse().ok()?;
    if last.is_empty() {
        return Some((first, None));
    }
    let last: u64 = last.parse().ok()?;
    (first <= last).then_some((first, Some(last.checked_add(1)?)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_tokens_and_ranges_are_read_strictly() {
        assert_eq!(hex::<2>("0aff"), Some([0x0a, 0xff]));
        assert_eq!(hex::<2>("0AFF"), None, "lower case only");
        assert_eq!(hex::<2>("0af"), None);
        let mut headers = HeaderMap::new();
        let token = URL_SAFE_NO_PAD.encode([7; 32]);
        headers.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        assert_eq!(bearer(&headers), Some([7; 32]));
        headers.insert(
            header::AUTHORIZATION,
            format!("bEARER {token}").parse().unwrap(),
        );
        assert_eq!(bearer(&headers), Some([7; 32]));
        headers.insert(header::AUTHORIZATION, "Bearer abc".parse().unwrap());
        assert_eq!(bearer(&headers), None);
        let range = |text: &'static str| HeaderValue::from_static(text);
        assert_eq!(
            content_range(&range("bytes 10-19/100")),
            Some((10, 10, 100))
        );
        assert_eq!(content_range(&range("bytes 10-100/100")), None);
        assert_eq!(content_range(&range("bytes 20-10/100")), None);
        assert_eq!(byte_range(&range("bytes=5-9")), Some((5, Some(10))));
        assert_eq!(byte_range(&range("bytes=5-")), Some((5, None)));
        assert_eq!(byte_range(&range("bytes=9-5")), None);
        assert_eq!(byte_range(&range("bytes=0-1,5-6")), None);
        assert_eq!(byte_range(&range("bytes=-5")), None);
    }
}
