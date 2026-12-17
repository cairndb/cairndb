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
use cairndb_relay::{Access, BlobUpload, ConnectionId, Output, Relay, RelayStore};
use cairndb_sync::device_list::{Hash, SyncId};
use cairndb_sync::protocol::ErrorCode;
use tokio::sync::{OwnedSemaphorePermit, mpsc::UnboundedSender, oneshot};

/// The longest the relay goes without a tick.
const MOST_BETWEEN_TICKS: u64 = 60_000;

/// What a connection's task gets from the relay.
#[derive(Debug)]
pub(crate) enum ToConnection {
    /// A binary message to send.
    Send(Vec<u8>),
    /// Close with this code, after the messages sent before.
    Close(u16),
}

/// A blob request's token, and the blob it names.
#[derive(Clone, Copy)]
pub(crate) struct BlobKey {
    pub(crate) token: [u8; 32],
    pub(crate) sync_id: SyncId,
    pub(crate) address: Hash,
}

/// What the server asks of the relay.
pub(crate) enum Command {
    /// A WebSocket opened: where its messages go. The reply says whether it may stay open.
    Connect {
        id: ConnectionId,
        address: IpAddr,
        to: UnboundedSender<ToConnection>,
        reply: oneshot::Sender<Result<(), ErrorCode>>,
    },
    /// A binary message from a connection, with one of the connection's places for a request
    /// waiting for its reply: given back once the relay has answered.
    Message {
        id: ConnectionId,
        bytes: Vec<u8>,
        place: OwnedSemaphorePermit,
    },
    /// Whether the relay's thread is running: it answers at once.
    Health { reply: oneshot::Sender<()> },
    /// A connection closed by the device or the network.
    Closed { id: ConnectionId },
    /// A part of a blob's upload; the reply is the bytes stored so far.
    PutBlob {
        key: BlobKey,
        offset: u64,
        size: u64,
        bytes: Vec<u8>,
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
        reply: oneshot::Sender<Result<(), ErrorCode>>,
    },
}

/// Starts the relay's thread; returns where to send it commands. The thread ends when every
/// sender is dropped.
pub(crate) fn start<S, A>(relay: Relay<S, A>) -> mpsc::Sender<Command>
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
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(relay, &inbox)));
            if ran.is_err() {
                eprintln!("cairndb-relay: the relay's thread panicked; stopping");
                std::process::abort();
            }
        })
        .expect("a thread for the relay");
    commands
}

fn run<S: RelayStore, A: Access>(mut relay: Relay<S, A>, inbox: &mpsc::Receiver<Command>) {
    let mut connections: HashMap<ConnectionId, UnboundedSender<ToConnection>> = HashMap::new();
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
            Ok(command) => {
                let out = handle(&mut relay, &mut connections, command);
                deliver(&mut connections, out);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
        let time = now();
        if last_tick.elapsed() >= most || relay.wakes_at().is_some_and(|at| at <= time) {
            let out = relay.tick(time);
            deliver(&mut connections, out);
            last_tick = Instant::now();
        }
    }
}

fn handle<S: RelayStore, A: Access>(
    relay: &mut Relay<S, A>,
    connections: &mut HashMap<ConnectionId, UnboundedSender<ToConnection>>,
    command: Command,
) -> Vec<Output> {
    let time = now();
    match command {
        Command::Connect {
            id,
            address,
            to,
            reply,
        } => match relay.connect(id, address, None, time, &OsRandom) {
            Ok(out) => {
                connections.insert(id, to);
                let _ = reply.send(Ok(()));
                return out;
            }
            Err(code) => {
                let _ = reply.send(Err(code));
            }
        },
        Command::Message { id, bytes, place } => {
            let out = relay.receive(id, &bytes, time, &OsRandom);
            drop(place);
            return out;
        }
        Command::Health { reply } => {
            let _ = reply.send(());
        }
        Command::Closed { id } => {
            connections.remove(&id);
            relay.close(id, time);
        }
        Command::PutBlob {
            key,
            offset,
            size,
            bytes,
            snapshot,
            reply,
        } => {
            let upload = BlobUpload {
                offset,
                size,
                bytes: &bytes,
                snapshot,
            };
            let result = relay.put_blob(&key.token, None, &key.sync_id, &key.address, upload, time);
            let _ = reply.send(result);
        }
        Command::BlobLength { key, reply } => {
            let result = relay.blob_length(&key.token, None, &key.sync_id, &key.address, time);
            let _ = reply.send(result);
        }
        Command::GetBlob {
            key,
            start,
            end,
            reply,
        } => {
            let range = (start, end);
            let result = relay.get_blob(&key.token, None, &key.sync_id, &key.address, range, time);
            let _ = reply.send(result);
        }
        Command::DeleteBlob { key, reply } => {
            let result = relay.delete_blob(&key.token, None, &key.sync_id, &key.address, time);
            let _ = reply.send(result);
        }
    }
    Vec::new()
}

/// Hands each output to its connection's task; a closed connection is forgotten.
fn deliver(
    connections: &mut HashMap<ConnectionId, UnboundedSender<ToConnection>>,
    out: Vec<Output>,
) {
    for output in out {
        match output {
            Output::Send { to, message } => {
                if let Some(sender) = connections.get(&to) {
                    let _ = sender.send(ToConnection::Send(message));
                }
            }
            Output::Close { connection, code } => {
                if let Some(sender) = connections.remove(&connection) {
                    let _ = sender.send(ToConnection::Close(code));
                }
            }
        }
    }
}

/// Milliseconds since the Unix epoch.
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}
