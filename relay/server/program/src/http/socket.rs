//! The WebSocket at `/v1/sync` (section 4.2): its messages go to the relay's thread, and the
//! relay's messages come back to it.

use std::future::Future;
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use cairndb_relay::ConnectionId;
use cairndb_sync::protocol::{Body as MessageBody, ErrorCode, MAX_MESSAGE_BYTES, Message, Value};
use tokio::sync::{
    OwnedSemaphorePermit, Semaphore,
    mpsc::{UnboundedReceiver, unbounded_channel},
    oneshot,
};
use tokio::time::MissedTickBehavior;

use super::limits::{ADDRESS_FULL_WAIT, AddressSlot};
use super::read_limit::ReadMeter;
use super::write_deadline::least_rate_time;
use super::{Client, Held, Places, Shared, app_token, refusal, refusal_with};
use crate::actor::{Command, NO_MEMORY_WAIT, Outbox, Outgoing, ToConnection};

/// Requests on one WebSocket that may wait for their replies (section 14).
const WAITING_REQUESTS: usize = 32;
/// How long sending a message to a client may take, at least, before the connection is dropped
/// ([`send_time`]).
const SEND_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a connection closed for its unread pushes has to read what was sent to it before.
const DRAIN_TIME: Duration = Duration::from_mins(5);
/// How often the relay is told that a client is still reading or sending a message.
const STILL_READING: Duration = Duration::from_secs(30);
/// The bytes a client sends in [`STILL_READING`] at 16 KiB a second, the least rate for a long
/// message, as for uploads.
const LEAST_SENT: usize = (16 << 10) * 30;
/// The bytes in [`STILL_READING`] that count as life: three quarters of [`LEAST_SENT`], as a
/// steady link is not even. A client that sends less is silent until its message is whole.
const STILL_SENDING: usize = LEAST_SENT / 4 * 3;
/// How many times in a row they count, with no whole message: the time the largest message takes
/// at the least rate. So half a message cannot be held for ever.
const MOST_SIGNS: usize = MAX_MESSAGE_BYTES.div_ceil(LEAST_SENT);

/// What a WebSocket needs to read a request: a place among those waiting for their replies, and
/// the turn to hand the relay a request, given back once the reply to the last one is made.
type Ready = (OwnedSemaphorePermit, OwnedSemaphorePermit);

/// What the WebSocket reads from the network at once. A message is still read whole, up to its
/// limit, but a connection that sends little holds little.
const READ_BUFFER: usize = 16 << 10;
/// The most bytes of messages to a WebSocket that may wait to be written while the relay takes
/// another request from it: with the largest reply (a batch of 5 MiB) made then, one WebSocket's
/// replies stay within 6 MiB, which every client address may hold. A little under 1 MiB, for the
/// framing of both.
const REPLY_BACKLOG: usize = (1 << 20) - (64 << 10);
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
        address,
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
            let relay = ToRelay {
                id,
                commands: shared.commands.clone(),
                budget: shared.budget.clone(),
            };
            let places = (slot, connection_places);
            connection(socket, relay, from_relay, outgoing, meter, places)
        })
}

/// What [`connection`] does with its WebSocket; its tests have one of their own.
trait Socket: Send {
    /// The next message; `None` once it is closed.
    fn recv(&mut self) -> impl Future<Output = Option<Result<WsMessage, axum::Error>>> + Send;
    /// Sends `message`; ready once it is written.
    fn send(&mut self, message: WsMessage) -> impl Future<Output = Result<(), axum::Error>> + Send;
}

impl Socket for WebSocket {
    async fn recv(&mut self) -> Option<Result<WsMessage, axum::Error>> {
        WebSocket::recv(self).await
    }

    async fn send(&mut self, message: WsMessage) -> Result<(), axum::Error> {
        WebSocket::send(self, message).await
    }
}

/// How a WebSocket's messages reach the relay.
struct ToRelay {
    id: ConnectionId,
    commands: mpsc::Sender<Command>,
    /// The memory for messages read and not yet handled, all connections'.
    budget: Arc<Semaphore>,
}

/// One WebSocket, until either side closes, or [`DRAIN_TIME`] after it is too far behind in
/// reading its pushes.
async fn connection(
    socket: impl Socket,
    relay: ToRelay,
    from_relay: UnboundedReceiver<ToConnection>,
    outgoing: Arc<Outgoing>,
    meter: Arc<ReadMeter>,
    _places: (Option<AddressSlot>, Option<Held>),
) {
    let drained = async {
        outgoing.drain.notified().await;
        tokio::time::sleep(DRAIN_TIME).await;
    };
    tokio::select! {
        () = exchange(socket, &relay, from_relay, &outgoing, &meter) => {}
        () = tell_while_sending(&relay, &meter) => {}
        () = drained => {}
    }
    // The relay forgets the connection; if it closed it itself, it already has.
    let _ = relay.commands.send(Command::Closed { id: relay.id });
}

/// Tells the relay that a client is there while a long message of its arrives steadily: the
/// relay has a message only once it is whole. It does so [`MOST_SIGNS`] times for one message.
/// Never ends.
async fn tell_while_sending(relay: &ToRelay, meter: &ReadMeter) {
    let mut check = tokio::time::interval(STILL_READING);
    check.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut seen = meter.total();
    loop {
        check.tick().await;
        let total = meter.total();
        if total.wrapping_sub(seen) >= STILL_SENDING && meter.sign_of_life(MOST_SIGNS) {
            let _ = relay.commands.send(Command::Reading { id: relay.id });
        }
        seen = total;
    }
}

/// The WebSocket's messages to the relay, and the relay's to it, until either side closes.
async fn exchange(
    mut socket: impl Socket,
    relay: &ToRelay,
    mut from_relay: UnboundedReceiver<ToConnection>,
    outgoing: &Arc<Outgoing>,
    meter: &ReadMeter,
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
    // take their share of the memory for bytes in flight until the relay has handled them:
    // that wait depends only on the relay's thread and on other waits like it, never on a
    // client, and until it is over nothing is sent here.
    //
    // The relay has one request of a WebSocket at a time: the next is read once the reply to
    // the last one is made, so that its size is known, and while about 1 MiB of messages or more
    // wait to be written, none is. So a client that asks for much and reads slowly waits for
    // itself, holding one large reply, and not a reply for each request it sent.
    let backlog = || outgoing.queued.load(Ordering::Relaxed) > REPLY_BACKLOG;
    let places = Arc::new(Semaphore::new(WAITING_REQUESTS));
    let turns = Arc::new(Semaphore::new(1));
    let mut ready: Option<Ready> = None;
    loop {
        tokio::select! {
            taken = async {
                let place = places.clone().acquire_owned().await.ok()?;
                Some((place, turns.clone().acquire_owned().await.ok()?))
            }, if ready.is_none() => {
                ready = taken;
            }
            incoming = socket.recv(), if ready.is_some() && !backlog() && !outgoing.behind.load(Ordering::Relaxed) => match incoming {
                // Before a login, a message is at most 256 KiB (section 14 allows lower limits).
                Some(Ok(WsMessage::Binary(bytes)))
                    if bytes.len() > BEFORE_LOGIN && !outgoing.logged_in.load(Ordering::Relaxed) =>
                {
                    let limit = Value::Uint(BEFORE_LOGIN as u64);
                    refuse(&mut socket, ErrorCode::TooLarge, limit, 1009).await;
                    break;
                }
                Some(Ok(WsMessage::Binary(bytes))) => {
                    meter.message_came();
                    // Only a whole data message starts the count again: a ping or pong may
                    // come between the frames of one, which must not reset its count.
                    if outgoing.logged_in.load(Ordering::Relaxed) {
                        meter.off();
                    } else {
                        meter.restart();
                    }
                    // At most 6 MiB, so the count fits.
                    let need = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
                    // Nothing else is awaited meanwhile: a task that waits in the queue for
                    // memory while it sends to its client would hold what it is given for as
                    // long as the client does not read.
                    let Ok(budget) = relay.budget.clone().acquire_many_owned(need).await else {
                        break;
                    };
                    let Some((place, turn)) = ready.take() else {
                        break;
                    };
                    let message = Command::Message {
                        id: relay.id,
                        bytes: Vec::from(bytes),
                        place,
                        turn,
                        budget,
                    };
                    if relay.commands.send(message).is_err() {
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
                Some(ToConnection::Send { message, place, budget, rest }) => {
                    let length = message.len();
                    if !write(&mut socket, relay, message).await {
                        break;
                    }
                    outgoing.queued.fetch_sub(length, Ordering::Relaxed);
                    drop((place, budget));
                    if let Some(turn) = rest {
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(NO_MEMORY_WAIT)).await;
                            drop(turn);
                        });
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
}

/// How long sending a message of `length` bytes may take: 30 seconds, or longer for a large one,
/// so that a client that reads slowly but steadily gets it.
fn send_time(length: usize) -> Duration {
    SEND_TIMEOUT.max(least_rate_time(length as u64))
}

/// Sends `message`; whether it was written in time ([`send_time`]). While it goes out nothing is
/// read from the client, so the relay is told that the client is there: it would otherwise
/// close the connection for its silence.
async fn write(socket: &mut impl Socket, relay: &ToRelay, message: Vec<u8>) -> bool {
    let time = send_time(message.len());
    let sent = tokio::time::timeout(time, socket.send(WsMessage::Binary(message.into())));
    let mut sent = std::pin::pin!(sent);
    let mut told = false;
    loop {
        let sent = tokio::time::timeout(STILL_READING, sent.as_mut()).await;
        if told || sent.is_err() {
            told = true;
            let _ = relay.commands.send(Command::Reading { id: relay.id });
        }
        if let Ok(sent) = sent {
            return matches!(sent, Ok(Ok(())));
        }
    }
}

/// Whether a WebSocket error is a message over the size limit.
fn is_too_large(error: axum::Error) -> bool {
    error
        .into_inner()
        .downcast_ref::<tungstenite::Error>()
        .is_some_and(|e| matches!(e, tungstenite::Error::Capacity(_)))
}

/// Sends an `error` message, then closes with `code`.
async fn refuse(socket: &mut impl Socket, error: ErrorCode, value: Value, code: u16) {
    let body = MessageBody::Error {
        code: error.code(),
        value,
    };
    let bytes = Message::new(0, body).encode();
    let _ = tokio::time::timeout(SEND_TIMEOUT, socket.send(WsMessage::Binary(bytes.into()))).await;
    close(socket, code).await;
}

async fn close(socket: &mut impl Socket, code: u16) {
    let frame = CloseFrame {
        code,
        reason: "".into(),
    };
    let _ = tokio::time::timeout(SEND_TIMEOUT, socket.send(WsMessage::Close(Some(frame)))).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A WebSocket that gives one message, then none, and whose client reads nothing: a send
    /// never finishes, and `sending` says that one began.
    struct Stalled {
        message: Option<Vec<u8>>,
        sending: Option<oneshot::Sender<()>>,
    }

    impl Socket for Stalled {
        async fn recv(&mut self) -> Option<Result<WsMessage, axum::Error>> {
            match self.message.take() {
                Some(message) => Some(Ok(WsMessage::Binary(message.into()))),
                None => std::future::pending().await,
            }
        }

        async fn send(&mut self, _: WsMessage) -> Result<(), axum::Error> {
            if let Some(sending) = self.sending.take() {
                let _ = sending.send(());
            }
            std::future::pending().await
        }
    }

    /// A WebSocket whose client always has another request, and reads at once.
    struct Busy;

    impl Socket for Busy {
        fn recv(&mut self) -> impl Future<Output = Option<Result<WsMessage, axum::Error>>> {
            std::future::ready(Some(Ok(WsMessage::Binary(vec![0; 10].into()))))
        }

        fn send(&mut self, _: WsMessage) -> impl Future<Output = Result<(), axum::Error>> {
            std::future::ready(Ok(()))
        }
    }

    /// The relay has one request of a connection at a time, and after a reply refused for want
    /// of memory the next only once the wait told has passed: asking again and again costs the
    /// relay's thread no more than that.
    #[tokio::test(start_paused = true)]
    async fn a_refused_connection_rests_for_the_wait_it_was_told() {
        let (commands, inbox) = mpsc::channel();
        let relay = ToRelay {
            id: 1,
            commands,
            budget: Arc::new(Semaphore::new(100)),
        };
        let (to, from_relay) = unbounded_channel();
        let outgoing = Arc::new(Outgoing::default());
        let task = tokio::spawn(connection(
            Busy,
            relay,
            from_relay,
            outgoing.clone(),
            Arc::new(ReadMeter::default()),
            (None, None),
        ));
        settle().await;
        let Ok(Command::Message { place, turn, .. }) = inbox.try_recv() else {
            panic!("a request")
        };
        assert!(inbox.try_recv().is_err(), "one at a time");
        let refusal = ToConnection::Send {
            message: vec![0; 10],
            place: Some(place),
            budget: None,
            rest: Some(turn),
        };
        outgoing.queued.store(10, Ordering::Relaxed);
        assert!(to.send(refusal).is_ok());
        settle().await;
        tokio::time::sleep(Duration::from_millis(NO_MEMORY_WAIT - 10)).await;
        assert!(inbox.try_recv().is_err(), "before the wait is over");
        tokio::time::sleep(Duration::from_millis(20)).await;
        settle().await;
        assert!(matches!(inbox.try_recv(), Ok(Command::Message { .. })));
        task.abort();
    }

    /// A large message has the time a client reading 16 KiB a second needs, and the relay
    /// hears meanwhile that the client is there; a small one has 30 seconds.
    #[tokio::test(start_paused = true)]
    async fn a_large_message_has_longer_to_go_out() {
        let (commands, inbox) = mpsc::channel();
        let relay = ToRelay {
            id: 1,
            commands,
            budget: Arc::new(Semaphore::new(1)),
        };
        let mut told = Vec::new();
        for (length, seconds) in [(100, 30), (5 << 20, 320)] {
            let mut socket = Stalled {
                message: None,
                sending: None,
            };
            let started = tokio::time::Instant::now();
            assert!(!write(&mut socket, &relay, vec![0; length]).await);
            assert_eq!(started.elapsed().as_secs(), seconds);
            told.push(inbox.try_iter().count());
        }
        assert!(told[0] <= 2 && told[1] >= 10, "{told:?}");
    }

    /// A WebSocket whose client's messages the test sends.
    struct Fed(UnboundedReceiver<Vec<u8>>);

    impl Socket for Fed {
        async fn recv(&mut self) -> Option<Result<WsMessage, axum::Error>> {
            let message = self.0.recv().await?;
            Some(Ok(WsMessage::Binary(message.into())))
        }

        fn send(&mut self, _: WsMessage) -> impl Future<Output = Result<(), axum::Error>> {
            std::future::ready(Ok(()))
        }
    }

    /// The relay hears that a client is there while a long message of its arrives at 16 KiB a
    /// second, and not when it comes much slower; for no longer than the largest message takes,
    /// until a message came whole.
    #[tokio::test(start_paused = true)]
    async fn a_client_that_sends_a_long_message_steadily_is_not_silent() {
        for (rate, told) in [(16 << 10, [4, 13, 17]), (11 << 10, [0, 0, 0])] {
            let (commands, inbox) = mpsc::channel();
            let relay = ToRelay {
                id: 1,
                commands,
                budget: Arc::new(Semaphore::new(1)),
            };
            let (feed, messages) = unbounded_channel();
            let (_to, from_relay) = unbounded_channel();
            let meter = Arc::new(ReadMeter::default());
            let task = tokio::spawn(connection(
                Fed(messages),
                relay,
                from_relay,
                Arc::new(Outgoing::default()),
                meter.clone(),
                (None, None),
            ));
            settle().await;
            let mut heard = 0;
            for (seconds, whole, told) in [
                (125, false, told[0]),
                (2_000, false, told[1]),
                (125, true, told[2]),
            ] {
                if whole {
                    feed.send(vec![0]).unwrap();
                }
                for _ in 0..seconds {
                    // The count before a login is not looked at here.
                    meter.off();
                    meter.count(rate).unwrap();
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                heard += inbox
                    .try_iter()
                    .filter(|command| matches!(command, Command::Reading { .. }))
                    .count();
                assert_eq!(heard, told, "{rate} bytes a second");
            }
            task.abort();
        }
    }

    /// A connection closed for its unread pushes ends 5 minutes later, however much time what
    /// waits for it would have.
    #[tokio::test(start_paused = true)]
    async fn a_connection_far_behind_has_five_minutes_in_all() {
        let (commands, inbox) = mpsc::channel();
        let relay = ToRelay {
            id: 1,
            commands,
            budget: Arc::new(Semaphore::new(1)),
        };
        let (to, from_relay) = unbounded_channel();
        let push = ToConnection::Send {
            message: vec![0; MAX_MESSAGE_BYTES],
            place: None,
            budget: None,
            rest: None,
        };
        assert!(to.send(push).is_ok());
        let outgoing = Arc::new(Outgoing::default());
        outgoing.behind.store(true, Ordering::Relaxed);
        outgoing.drain.notify_one();
        let socket = Stalled {
            message: None,
            sending: None,
        };
        let started = tokio::time::Instant::now();
        let meter = Arc::new(ReadMeter::default());
        connection(socket, relay, from_relay, outgoing, meter, (None, None)).await;
        assert_eq!(started.elapsed().as_secs(), 300);
        assert!(matches!(
            inbox.iter().last(),
            Some(Command::Closed { id: 1 })
        ));
    }

    /// Lets every task that can run do so.
    async fn settle() {
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
    }

    /// A client that sends a message and then stops reading holds none of the memory other
    /// clients' messages wait for: its message, which waited for memory when a reply to it came,
    /// goes to the relay as soon as there is some, whether or not the reply can be written.
    #[tokio::test(start_paused = true)]
    async fn a_client_that_stops_reading_holds_no_memory_for_messages() {
        let most = u32::try_from(MAX_MESSAGE_BYTES).unwrap();
        let budget = Arc::new(Semaphore::new(MAX_MESSAGE_BYTES));
        let held = budget.clone().try_acquire_many_owned(most).unwrap();
        let (commands, inbox) = mpsc::channel();
        let relay = ToRelay {
            id: 1,
            commands,
            budget: budget.clone(),
        };
        let (to, from_relay) = unbounded_channel();
        let (sending, sent) = oneshot::channel();
        let socket = Stalled {
            message: Some(vec![0; MAX_MESSAGE_BYTES]),
            sending: Some(sending),
        };
        let outgoing = Arc::new(Outgoing::default());
        outgoing.logged_in.store(true, Ordering::Relaxed);
        let task = tokio::spawn(connection(
            socket,
            relay,
            from_relay,
            outgoing,
            Arc::new(ReadMeter::default()),
            (None, None),
        ));
        // The message is read and waits for memory; then there is something to send.
        settle().await;
        let reply = ToConnection::Send {
            message: vec![0; 100],
            place: None,
            budget: None,
            rest: None,
        };
        assert!(to.send(reply).is_ok());
        settle().await;

        // Another client's small message, behind it.
        let other = tokio::spawn(budget.clone().acquire_many_owned(20));
        settle().await;
        drop(held);
        settle().await;
        // The relay's thread handles the message, if it has come.
        drop(inbox.try_recv());
        settle().await;
        assert!(other.is_finished(), "the other message still waits");
        sent.await.expect("the reply is then being sent");
        task.abort();
    }
}
