//! The WebSocket at `/v1/sync` (section 4.2): its messages go to the relay's thread, and the
//! relay's messages come back to it.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use cairndb_sync::protocol::{Body as MessageBody, ErrorCode, MAX_MESSAGE_BYTES, Message, Value};
use tokio::sync::{
    AcquireError, OwnedSemaphorePermit, Semaphore, mpsc::unbounded_channel, oneshot,
};

use super::limits::{ADDRESS_FULL_WAIT, AddressSlot};
use super::read_limit::ReadMeter;
use super::{Client, Held, Places, Shared, app_token, refusal, refusal_with};
use crate::actor::{Command, Outbox, Outgoing, ToConnection};

/// Requests on one WebSocket that may wait for their replies (section 14).
const WAITING_REQUESTS: usize = 32;
/// How long sending to a client may take before the connection is dropped.
const SEND_TIMEOUT: Duration = Duration::from_secs(30);

/// A wait for a message's share of the memory for bytes in flight.
type MemoryWait = dyn Future<Output = Result<OwnedSemaphorePermit, AcquireError>> + Send;
/// What the WebSocket reads from the network at once. A message is still read whole, up to its
/// limit, but a connection that sends little holds little.
const READ_BUFFER: usize = 16 << 10;
/// The most bytes of messages to a WebSocket that may wait to be written before it is read no
/// more: two of the largest replies.
const REPLY_BACKLOG: usize = 8 << 20;
/// The largest message read before a login: the largest request sent before one,
/// `createDatabase`, holds an entry of at most 64 KiB and grants of a few hundred bytes each;
/// the mailbox (16 KiB) and `login` are smaller.
const BEFORE_LOGIN: usize = 256 << 10;
/// The most bytes read from the network for one message before a login: [`BEFORE_LOGIN`], and
/// room for its frame headers and a few control frames. The WebSocket may have read up to
/// [`READ_BUFFER`] of the next message with the last, which this does not count, so a message
/// of at most `BEFORE_LOGIN` always fits.
const READ_BEFORE_LOGIN: usize = BEFORE_LOGIN + (4 << 10);

/// `GET /v1/sync`: a WebSocket to the relay (4.2).
pub(super) async fn sync_socket(
    State(shared): State<Arc<Shared>>,
    Extension(client): Extension<Client>,
    Extension(places): Extension<Places>,
    Extension(meter): Extension<Arc<ReadMeter>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let address = client.address;
    let app_token = match app_token(&shared, &headers) {
        Ok(app_token) => app_token,
        Err(code) => return refusal(code),
    };
    // Through a proxy, the WebSocket counts against the client's address; a direct connection
    // already counts from when it was accepted.
    let slot = if client.proxied {
        let Some(slot) = shared.addresses.take(address) else {
            return refusal_with(ErrorCode::RateLimited, Value::Uint(ADDRESS_FULL_WAIT));
        };
        Some(slot)
    } else {
        None
    };
    let id = shared.next_connection.fetch_add(1, Ordering::Relaxed);
    let (sender, from_relay) = unbounded_channel();
    let outgoing = Arc::new(Outgoing::default());
    let to = Outbox {
        to: sender,
        state: outgoing.clone(),
    };
    let (reply, answer) = oneshot::channel();
    let connect = Command::Connect {
        id,
        address,
        app_token,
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
    // The connection's places go with the WebSocket, which outlives the HTTP connection.
    let connection_places = places.take();
    upgrade
        .max_message_size(MAX_MESSAGE_BYTES)
        .max_frame_size(MAX_MESSAGE_BYTES)
        .read_buffer_size(READ_BUFFER)
        .on_failed_upgrade(move |_| {
            let _ = failed.send(Command::Closed { id });
        })
        .on_upgrade(move |socket| {
            let places = (slot, connection_places);
            connection(socket, id, from_relay, outgoing, shared, meter, places)
        })
}

/// One WebSocket: its messages to the relay, and the relay's to it, until either side closes.
async fn connection(
    mut socket: WebSocket,
    id: u64,
    mut from_relay: tokio::sync::mpsc::UnboundedReceiver<ToConnection>,
    outgoing: Arc<Outgoing>,
    shared: Arc<Shared>,
    meter: Arc<ReadMeter>,
    _places: (Option<AddressSlot>, Option<Held>),
) {
    // Before a login, the socket reads at most a little over 256 KiB for each message, so a
    // client with no login cannot make the relay hold a large one (it would otherwise read up
    // to 6 MiB before the size is checked below). The count starts again after each data
    // message; the limit ends with the login, also when it comes while a message is read.
    let logged_in = outgoing.clone();
    meter.on(READ_BEFORE_LOGIN, move || {
        logged_in.logged_in.load(Ordering::Relaxed)
    });
    // At most 32 requests wait for their replies (section 14): a place is taken before a
    // message is read, and given back once its reply is written, so a client that sends
    // requests and does not read the replies is not read either. Each message's bytes also
    // take their share of the memory for bytes in flight until the relay has handled them.
    // Both waits are branches of the loop, so replies keep going out meanwhile. And while more
    // than 8 MiB of replies wait to be written, no request is read.
    let backlog = || outgoing.queued.load(Ordering::Relaxed) > REPLY_BACKLOG;
    let places = Arc::new(Semaphore::new(WAITING_REQUESTS));
    let mut place: Option<OwnedSemaphorePermit> = None;
    // A message read, waiting for its share of the memory, and the wait, kept across turns of
    // the loop so that it keeps its place in the queue for memory. The message itself is not
    // counted while it waits: at most one per connection.
    let mut waiting: Option<Vec<u8>> = None;
    let mut memory: Option<Pin<Box<MemoryWait>>> = None;
    loop {
        tokio::select! {
            taken = places.clone().acquire_owned(), if place.is_none() => {
                place = taken.ok();
            }
            budget = async { memory.as_mut().expect("waiting").await }, if memory.is_some() => {
                memory = None;
                let (Ok(budget), Some(bytes), Some(place)) = (budget, waiting.take(), place.take())
                else {
                    break;
                };
                let message = Command::Message { id, bytes, place, budget };
                if shared.commands.send(message).is_err() {
                    break;
                }
            }
            incoming = socket.recv(), if place.is_some() && waiting.is_none() && !backlog() => match incoming {
                // Before a login, a message is at most 256 KiB (section 14 allows lower limits).
                Some(Ok(WsMessage::Binary(bytes)))
                    if bytes.len() > BEFORE_LOGIN && !outgoing.logged_in.load(Ordering::Relaxed) =>
                {
                    let limit = Value::Uint(BEFORE_LOGIN as u64);
                    refuse(&mut socket, ErrorCode::TooLarge, limit, 1009).await;
                    break;
                }
                Some(Ok(WsMessage::Binary(bytes))) => {
                    // Only a whole data message starts the count again: a ping or pong may
                    // come between the frames of one, which must not reset its count.
                    if outgoing.logged_in.load(Ordering::Relaxed) {
                        meter.off();
                    } else {
                        meter.restart();
                    }
                    // At most 6 MiB, so the count fits.
                    let need = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
                    memory = Some(Box::pin(shared.budget.clone().acquire_many_owned(need)));
                    waiting = Some(Vec::from(bytes));
                }
                // A text message is not valid (4.2).
                Some(Ok(WsMessage::Text(_))) => {
                    refuse(&mut socket, ErrorCode::Malformed, Value::Null, 1002).await;
                    break;
                }
                Some(Ok(WsMessage::Ping(_) | WsMessage::Pong(_))) => {}
                Some(Ok(WsMessage::Close(_))) | None => break,
                Some(Err(_)) if meter.passed() => {
                    let limit = Value::Uint(BEFORE_LOGIN as u64);
                    refuse(&mut socket, ErrorCode::TooLarge, limit, 1009).await;
                    break;
                }
                Some(Err(error)) => {
                    if is_too_large(error) {
                        let limit = Value::Uint(MAX_MESSAGE_BYTES as u64);
                        refuse(&mut socket, ErrorCode::TooLarge, limit, 1009).await;
                    }
                    break;
                }
            },
            out = from_relay.recv() => match out {
                Some(ToConnection::Send { message, place, budget }) => {
                    // A client that does not read for 30 seconds is closed.
                    let length = message.len();
                    let sent = socket.send(WsMessage::Binary(message.into()));
                    if !matches!(tokio::time::timeout(SEND_TIMEOUT, sent).await, Ok(Ok(()))) {
                        break;
                    }
                    outgoing.queued.fetch_sub(length, Ordering::Relaxed);
                    drop((place, budget));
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
