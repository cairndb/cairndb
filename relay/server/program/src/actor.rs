//! The relay's own thread: it owns the [`Relay`] and its store, takes the server's
//! [`Command`]s one at a time in the order they come, ticks the relay at
//! [`Relay::wakes_at`] and at least once a minute, and hands each [`Output`] to the connection
//! it is for. Requests are therefore handled one after another, as the relay's logic expects,
//! and the async tasks never wait on SQLite.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cairndb_crypto::OsRandom;
use cairndb_relay::{Access, BlobUpload, ConnectionId, Deleted, Output, Relay, RelayStore};
use cairndb_sync::device_list::{Hash, SyncId};
use cairndb_sync::protocol::{Body, ErrorCode, Message, Value};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc::UnboundedSender, oneshot};

/// The longest the relay goes without a tick.
const MOST_BETWEEN_TICKS: u64 = 60_000;
/// The largest message to a connection not counted in the memory for bytes in flight: a
/// connection has at most 32 such replies waiting (its places), 128 KiB, from requests of its
/// own. Larger ones (`fetchBatches`, `fetchEntries` and the like, read-only) are counted.
pub(crate) const UNCOUNTED_MESSAGE: usize = 4 << 10;
/// The wait told with `rateLimited` when there is no memory for a reply.
const NO_MEMORY_WAIT: u64 = 1_000;
/// The least wait told with `goodbye` `unavailable` when the relay stops: about as long as a
/// restart takes.
const STOP_RETRY: u64 = 5_000;

/// What a connection's task gets from the relay.
#[derive(Debug)]
pub(crate) enum ToConnection {
    /// A binary message to send; with the place of the request it answers, given back once it
    /// is written, so that a client that does not read its replies cannot send more requests;
    /// and, for a message over [`UNCOUNTED_MESSAGE`], its share of the memory for bytes in
    /// flight, given back once it is written too.
    Send {
        message: Vec<u8>,
        place: Option<OwnedSemaphorePermit>,
        budget: Option<OwnedSemaphorePermit>,
    },
    /// Close with this code, after the messages sent before.
    Close(u16),
}

/// Where a WebSocket's messages from the relay go, and what its task reads of them.
#[derive(Clone)]
pub(crate) struct Outbox {
    pub(crate) to: UnboundedSender<ToConnection>,
    pub(crate) state: Arc<Outgoing>,
}

/// What the relay's thread tells a WebSocket's task, besides its messages.
#[derive(Default)]
pub(crate) struct Outgoing {
    /// The bytes of messages handed to the connection and not yet written: while they are
    /// many, the connection reads no more requests.
    pub(crate) queued: AtomicUsize,
    /// Whether a login opened a database on it: before, its messages are kept small.
    pub(crate) logged_in: AtomicBool,
}

/// A blob request's token, the app's token if it carried one, and the blob it names.
#[derive(Clone)]
pub(crate) struct BlobKey {
    pub(crate) token: [u8; 32],
    pub(crate) app_token: Option<Arc<[u8]>>,
    pub(crate) sync_id: SyncId,
    pub(crate) address: Hash,
}

impl BlobKey {
    /// The app's token, if the request carried one.
    fn app(&self) -> Option<&[u8]> {
        self.app_token.as_deref()
    }
}

/// What the server asks of the relay.
pub(crate) enum Command {
    /// A WebSocket opened: where its messages go. The reply says whether it may stay open.
    Connect {
        id: ConnectionId,
        address: IpAddr,
        app_token: Option<Vec<u8>>,
        to: Outbox,
        reply: oneshot::Sender<Result<(), ErrorCode>>,
    },
    /// A binary message from a connection, with one of the connection's places for a request
    /// waiting for its reply, which goes with the reply, and its bytes' share of the memory
    /// for bytes in flight, given back once the relay has handled it.
    Message {
        id: ConnectionId,
        bytes: Vec<u8>,
        place: OwnedSemaphorePermit,
        budget: OwnedSemaphorePermit,
    },
    /// Whether the relay's thread is running: it answers at once.
    Health { reply: oneshot::Sender<()> },
    /// A connection closed by the device or the network.
    Closed { id: ConnectionId },
    /// The checks of an upload of a blob of `size` bytes from `offset`, before any of its
    /// bytes are read: the blob's size when it is already whole, `None` when the bytes are to
    /// be read.
    StartUpload {
        key: BlobKey,
        offset: u64,
        size: u64,
        reply: oneshot::Sender<Result<Option<u64>, ErrorCode>>,
    },
    /// A part of a blob's upload, with its share of the memory for bytes in flight; the reply
    /// is the bytes stored so far.
    PutBlob {
        key: BlobKey,
        offset: u64,
        size: u64,
        bytes: Vec<u8>,
        budget: OwnedSemaphorePermit,
        snapshot: bool,
        reply: oneshot::Sender<Result<u64, ErrorCode>>,
    },
    /// The bytes stored of a blob and its size.
    BlobLength {
        key: BlobKey,
        reply: oneshot::Sender<Result<Option<(u64, u64)>, ErrorCode>>,
    },
    /// Up to 4 MiB of a whole blob from `start`, and its size.
    GetBlob {
        key: BlobKey,
        start: u64,
        end: Option<u64>,
        reply: oneshot::Sender<Result<(Vec<u8>, u64), ErrorCode>>,
    },
    /// Deletes snapshot content.
    DeleteBlob {
        key: BlobKey,
        reply: oneshot::Sender<Result<Deleted, ErrorCode>>,
    },
    /// The program is stopping: `goodbye` to every WebSocket, then the relay and its store are
    /// closed and the thread ends. The reply comes once the store is closed.
    Stop { reply: oneshot::Sender<()> },
}

/// Starts the relay's thread; returns where to send it commands. The thread ends when every
/// sender is dropped.
pub(crate) fn start<S, A>(relay: Relay<S, A>, memory: Arc<Semaphore>) -> mpsc::Sender<Command>
where
    S: RelayStore + Send + 'static,
    A: Access + Send + 'static,
{
    let (commands, inbox) = mpsc::channel();
    std::thread::Builder::new()
        .name("relay".into())
        .spawn(move || {
            // A panic here would leave a process that answers nothing: end it, so that the
            // supervisor starts it again. The store is left as its last commit.
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run(relay, &inbox, &memory);
            }));
            if ran.is_err() {
                eprintln!("cairndb-relay: the relay's thread panicked; stopping");
                std::process::abort();
            }
        })
        .expect("a thread for the relay");
    commands
}

fn run<S: RelayStore, A: Access>(
    mut relay: Relay<S, A>,
    inbox: &mpsc::Receiver<Command>,
    memory: &Arc<Semaphore>,
) {
    let mut connections: HashMap<ConnectionId, Outbox> = HashMap::new();
    // Waits are measured with the monotonic clock, so that a step of the wall clock does
    // not hold the ticks back; the relay itself is given wall-clock time.
    let most = Duration::from_millis(MOST_BETWEEN_TICKS);
    let mut last_tick = Instant::now();
    loop {
        let until_wake = relay
            .wakes_at()
            .map_or(most, |at| Duration::from_millis(at.saturating_sub(now())));
        let wait = until_wake.min(most.saturating_sub(last_tick.elapsed()));
        match inbox.recv_timeout(wait) {
            Ok(Command::Stop { reply }) => {
                let out = relay.stop(now(), STOP_RETRY);
                deliver(&mut connections, memory, out, None);
                drop(relay);
                let _ = reply.send(());
                return;
            }
            Ok(command) => {
                let (out, place) = handle(&mut relay, &mut connections, command);
                deliver(&mut connections, memory, out, place);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
        let time = now();
        if last_tick.elapsed() >= most || relay.wakes_at().is_some_and(|at| at <= time) {
            let out = relay.tick(time);
            deliver(&mut connections, memory, out, None);
            last_tick = Instant::now();
            if let Some(ahead) = relay.take_held_deletions() {
                eprintln!(
                    "cairndb-relay: warning: the clock is {} hours past the last deletion pass, \
                     so nothing is deleted (asked again every hour). Check the clock. If it is \
                     right, or the relay was stopped that long, start the relay once with \
                     CAIRNDB_RELAY_ACCEPT_CLOCK=1",
                    ahead / 3_600_000
                );
            }
        }
    }
}

fn handle<S: RelayStore, A: Access>(
    relay: &mut Relay<S, A>,
    connections: &mut HashMap<ConnectionId, Outbox>,
    command: Command,
) -> (Vec<Output>, Option<(ConnectionId, OwnedSemaphorePermit)>) {
    let time = now();
    match command {
        Command::Connect {
            id,
            address,
            app_token,
            to,
            reply,
        } => match relay.connect(id, address, app_token.as_deref(), time, &OsRandom) {
            Ok(out) => {
                connections.insert(id, to);
                let _ = reply.send(Ok(()));
                return (out, None);
            }
            Err(code) => {
                let _ = reply.send(Err(code));
            }
        },
        Command::Message {
            id,
            bytes,
            place,
            budget,
        } => {
            let out = relay.receive(id, &bytes, time, &OsRandom);
            drop((bytes, budget));
            if let Some(outbox) = connections.get(&id)
                && relay.logged_in(id)
            {
                outbox.state.logged_in.store(true, Ordering::Relaxed);
            }
            return (out, Some((id, place)));
        }
        Command::Health { reply } => {
            let _ = reply.send(());
        }
        Command::Closed { id } => {
            connections.remove(&id);
            relay.close(id, time);
        }
        blob @ (Command::StartUpload { .. }
        | Command::PutBlob { .. }
        | Command::BlobLength { .. }
        | Command::GetBlob { .. }
        | Command::DeleteBlob { .. }) => handle_blob(relay, blob, time),
        Command::Stop { .. } => unreachable!("handled by the loop"),
    }
    (Vec::new(), None)
}

/// A blob request (`spec/sync.md` section 4.1), answered on its reply channel.
fn handle_blob<S: RelayStore, A: Access>(relay: &mut Relay<S, A>, command: Command, time: u64) {
    match command {
        Command::PutBlob {
            key,
            offset,
            size,
            bytes,
            budget,
            snapshot,
            reply,
        } => {
            let upload = BlobUpload {
                offset,
                size,
                bytes: &bytes,
                snapshot,
            };
            let result = relay.put_blob(
                &key.token,
                key.app(),
                &key.sync_id,
                &key.address,
                upload,
                time,
            );
            drop((bytes, budget));
            let _ = reply.send(result);
        }
        Command::StartUpload {
            key,
            offset,
            size,
            reply,
        } => {
            let result = relay.start_blob_upload(
                &key.token,
                key.app(),
                &key.sync_id,
                &key.address,
                (offset, size),
                time,
            );
            let _ = reply.send(result);
        }
        Command::BlobLength { key, reply } => {
            let result = relay.blob_length(&key.token, key.app(), &key.sync_id, &key.address, time);
            let _ = reply.send(result);
        }
        Command::GetBlob {
            key,
            start,
            end,
            reply,
        } => {
            let range = (start, end);
            let result = relay.get_blob(
                &key.token,
                key.app(),
                &key.sync_id,
                &key.address,
                range,
                time,
            );
            let _ = reply.send(result);
        }
        Command::DeleteBlob { key, reply } => {
            let result = relay.delete_blob(&key.token, key.app(), &key.sync_id, &key.address, time);
            let _ = reply.send(result);
        }
        _ => unreachable!("only blob requests come here"),
    }
}

/// Hands each output to its connection's task; a closed connection is forgotten. The place of
/// the request just handled goes with the first message to its connection, the reply.
fn deliver(
    connections: &mut HashMap<ConnectionId, Outbox>,
    memory: &Arc<Semaphore>,
    out: Vec<Output>,
    mut place: Option<(ConnectionId, OwnedSemaphorePermit)>,
) {
    for output in out {
        match output {
            Output::Send { to, message } => {
                let with = place.take_if(|(id, _)| *id == to).map(|(_, place)| place);
                if let Some(outbox) = connections.get(&to) {
                    let (message, budget) = counted(memory, message, with.is_some());
                    outbox
                        .state
                        .queued
                        .fetch_add(message.len(), Ordering::Relaxed);
                    let _ = outbox.to.send(ToConnection::Send {
                        message,
                        place: with,
                        budget,
                    });
                }
            }
            Output::Close { connection, code } => {
                if let Some(outbox) = connections.remove(&connection) {
                    let _ = outbox.to.send(ToConnection::Close(code));
                }
            }
        }
    }
}

/// A message with its share of the memory for bytes in flight, when it is over
/// [`UNCOUNTED_MESSAGE`]. A reply for which there is no memory left becomes `rateLimited` (the
/// replies that large are to read-only requests, which the device asks again); another message
/// (a push) goes uncounted.
fn counted(
    memory: &Arc<Semaphore>,
    message: Vec<u8>,
    reply: bool,
) -> (Vec<u8>, Option<OwnedSemaphorePermit>) {
    if message.len() <= UNCOUNTED_MESSAGE {
        return (message, None);
    }
    let share = u32::try_from(message.len())
        .ok()
        .and_then(|bytes| memory.clone().try_acquire_many_owned(bytes).ok());
    if share.is_some() || !reply {
        return (message, share);
    }
    let refusal = Body::Error {
        code: ErrorCode::RateLimited.code(),
        value: Value::Uint(NO_MEMORY_WAIT),
    };
    (Message::new(request_id(&message), refusal).encode(), None)
}

/// The request id of a message the relay encoded, read without decoding the rest: the CBOR
/// array `[type, requestId, ...]`.
fn request_id(message: &[u8]) -> u32 {
    // A CBOR head: its argument, and the bytes it takes.
    let head = |at: usize| -> Option<(u64, usize)> {
        let info = message.get(at)? & 0x1f;
        let size = match info {
            0..=23 => return Some((u64::from(info), 1)),
            24 => 1,
            25 => 2,
            26 => 4,
            27 => 8,
            _ => return None,
        };
        let bytes = message.get(at + 1..at + 1 + size)?;
        let value = bytes.iter().fold(0, |n, b| (n << 8) | u64::from(*b));
        Some((value, 1 + size))
    };
    let read = || {
        let (_, array) = head(0)?;
        let (_, kind) = head(array)?;
        let (id, _) = head(array + kind)?;
        u32::try_from(id).ok()
    };
    // Every message the relay sends is its own encoding, so this does not fail.
    read().unwrap_or(0)
}

/// Milliseconds since the Unix epoch.
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bytes handed to a connection are counted until its task has written them, and its
    /// reply carries the request's place.
    #[test]
    fn messages_handed_to_a_connection_are_counted() {
        let (to, mut from_relay) = tokio::sync::mpsc::unbounded_channel();
        let state = Arc::new(Outgoing::default());
        let id: ConnectionId = 1;
        let mut connections = HashMap::from([(
            id,
            Outbox {
                to,
                state: state.clone(),
            },
        )]);
        let memory = Arc::new(Semaphore::new(1 << 20));
        let places = Arc::new(Semaphore::new(1));
        let place = places.clone().try_acquire_owned().unwrap();
        let out = vec![
            Output::Send {
                to: id,
                message: vec![0; 100],
            },
            Output::Send {
                to: id,
                message: vec![0; 20],
            },
            Output::Send {
                to: 2,
                message: vec![0; 7],
            },
        ];
        deliver(&mut connections, &memory, out, Some((id, place)));
        assert_eq!(state.queued.load(Ordering::Relaxed), 120);
        let Ok(ToConnection::Send {
            message,
            place: Some(_),
            budget: None,
        }) = from_relay.try_recv()
        else {
            panic!("the reply, with its place");
        };
        assert_eq!(message.len(), 100);
        assert!(matches!(
            from_relay.try_recv(),
            Ok(ToConnection::Send { place: None, .. })
        ));
    }

    /// 32 replies of 4 MiB to a connection that reads none hold no more than the memory for
    /// bytes in flight: those past it are answered `rateLimited`, and the memory comes back as
    /// the replies are written.
    #[test]
    fn large_replies_take_their_memory_or_are_refused() {
        let (to, mut from_relay) = tokio::sync::mpsc::unbounded_channel();
        let state = Arc::new(Outgoing::default());
        let id: ConnectionId = 1;
        let mut connections = HashMap::from([(id, Outbox { to, state })]);
        let memory = Arc::new(Semaphore::new(20 << 20));
        let places = Arc::new(Semaphore::new(32));
        let large = Body::MailboxBody {
            body: Some(vec![1; 4 << 20]),
        };
        for request in 1..=32 {
            let place = places.clone().try_acquire_owned().unwrap();
            let message = Message::new(request, large.clone()).encode();
            let out = vec![Output::Send { to: id, message }];
            deliver(&mut connections, &memory, out, Some((id, place)));
        }
        let mut sent = Vec::new();
        while let Ok(ToConnection::Send {
            message, budget, ..
        }) = from_relay.try_recv()
        {
            sent.push((message, budget));
        }
        assert_eq!(sent.len(), 32);
        let counted = sent.iter().filter(|(_, budget)| budget.is_some()).count();
        assert_eq!(counted, 4, "four of 4 MiB and a little fit in 20 MiB");
        for (request, (reply, budget)) in (1..).zip(&sent) {
            assert_eq!(request_id(reply), request);
            if budget.is_none() {
                let refused = Body::Error {
                    code: ErrorCode::RateLimited.code(),
                    value: Value::Uint(NO_MEMORY_WAIT),
                };
                assert_eq!(*reply, Message::new(request, refused).encode());
            }
        }
        drop(sent);
        assert_eq!(memory.available_permits(), 20 << 20);
    }
}
