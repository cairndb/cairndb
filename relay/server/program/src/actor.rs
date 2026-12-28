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
use cairndb_relay::{
    Access, Account, BlobBytes, BlobMove, BlobUpload, ConnectionId, Deleted, Output, Relay,
    RelayStore,
};
use cairndb_sync::device_list::{Hash, SyncId};
use cairndb_sync::protocol::{Body, ErrorCode, MAX_MESSAGE_BYTES, Message, Value};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use tokio::sync::{Notify, OwnedSemaphorePermit, mpsc::UnboundedSender, oneshot};

use crate::reply_memory::{ReplyMemory, ReplyShare};

/// The longest the relay goes without a tick.
const MOST_BETWEEN_TICKS: u64 = 60_000;
/// The largest reply not counted in the memory for replies, so never refused for it: the pong of
/// a `ping`, and every `loginResult` (256 databases take about 5 KiB). A connection has at most
/// 32 such replies waiting (its places), 256 KiB, from requests of its own. Larger ones are
/// counted; a request with one may be sent again, as it only reads, or, for `putBatches`, finds
/// its batches stored.
const UNCOUNTED_MESSAGE: usize = 8 << 10;
/// The most bytes that may wait to be written to a connection when a push for it comes. Its
/// replies stay within 6 MiB (`http::socket`); pushes come without its asking, and one this far
/// behind in reading them is closed, so that they do not grow without end.
const PUSH_BACKLOG: usize = 2 * MAX_MESSAGE_BYTES;
/// The wait told with `rateLimited` when there is no memory for a reply, for which the connection
/// is not read either: making a reply costs the relay's thread its work, refused or not.
pub(crate) const NO_MEMORY_WAIT: u64 = 1_000;
/// The least wait told with `goodbye` `unavailable` when the relay stops: about as long as a
/// restart takes. With many connections, some are told more ([`Relay::stop`]).
const STOP_RETRY: u64 = 5_000;

/// What a connection's task gets from the relay.
pub(crate) enum ToConnection {
    /// A binary message to send; with the place of the request it answers, given back once it
    /// is written, so that a client that does not read its replies cannot send more requests;
    /// and, for a message over [`UNCOUNTED_MESSAGE`], its share of the memory for replies,
    /// given back once it is written too.
    Send {
        message: Vec<u8>,
        place: Option<OwnedSemaphorePermit>,
        budget: Option<ReplyShare>,
        /// For a reply refused for want of memory: the connection's turn, to be given back
        /// [`NO_MEMORY_WAIT`] milliseconds after it is written.
        rest: Option<OwnedSemaphorePermit>,
    },
    /// Close with this code, after the messages sent before.
    Close(u16),
}

/// Where a WebSocket's messages from the relay go, and what its task reads of them.
#[derive(Clone)]
pub(crate) struct Outbox {
    pub(crate) to: UnboundedSender<ToConnection>,
    pub(crate) state: Arc<Outgoing>,
    /// The client's address, which the memory for replies counts by.
    pub(crate) address: IpAddr,
}

/// What the relay's thread tells a WebSocket's task, besides its messages.
#[derive(Default)]
pub(crate) struct Outgoing {
    /// The bytes of messages handed to the connection and not yet written: while they are
    /// many, the connection reads no more requests.
    pub(crate) queued: AtomicUsize,
    /// Whether a login opened a database on it: before, its messages are kept small.
    pub(crate) logged_in: AtomicBool,
    /// Whether it is too far behind in reading its pushes: it gets what was sent to it before
    /// and is closed, and is read no more.
    pub(crate) behind: AtomicBool,
    /// Told when `behind` becomes true, which limits the time for what is left.
    pub(crate) drain: Notify,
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

/// What the app's server asks about an account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AccountRequest {
    /// What it stores and may store.
    Read,
    /// Its limit in bytes from now on, or none of its own.
    Limit(Option<u64>),
    /// To delete it, with its databases.
    Delete,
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
    /// waiting for its reply, which goes with the reply; the connection's turn, given back once
    /// the reply is handed over and counted in [`Outgoing::queued`]; and its bytes' share of the
    /// memory for messages, given back once the relay has handled it.
    Message {
        id: ConnectionId,
        bytes: Vec<u8>,
        place: OwnedSemaphorePermit,
        turn: OwnedSemaphorePermit,
        budget: OwnedSemaphorePermit,
    },
    /// Whether the relay's thread is running: it answers at once.
    Health { reply: oneshot::Sender<()> },
    /// The client of a connection still reads or sends a message, which takes long: it is not
    /// silent.
    Reading { id: ConnectionId },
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
    /// Up to 4 MiB of a whole blob from `start`, or where to read them, and its size.
    GetBlob {
        key: BlobKey,
        start: u64,
        end: Option<u64>,
        reply: oneshot::Sender<Result<(BlobBytes, u64), ErrorCode>>,
    },
    /// Deletes snapshot content.
    DeleteBlob {
        key: BlobKey,
        reply: oneshot::Sender<Result<Deleted, ErrorCode>>,
    },
    /// A request of the app's server about the account `account`; the reply is what it stores
    /// and may store then.
    Account {
        account: Vec<u8>,
        request: AccountRequest,
        reply: oneshot::Sender<Result<Account, ErrorCode>>,
    },
    /// A step of moving content to the object storage, or of deleting an object there.
    Object(ObjectRequest),
    /// The program is stopping: `goodbye` to every WebSocket, then the relay and its store are
    /// closed and the thread ends. The reply comes once the store is closed.
    Stop { reply: oneshot::Sender<()> },
}

/// What the thread of the object storage asks (`object_mover`).
pub(crate) enum ObjectRequest {
    /// To begin the move of the next blob after `after`, to an object named with `id`.
    StartMove {
        after: Option<BlobMove>,
        id: [u8; 8],
        reply: oneshot::Sender<Result<Option<BlobMove>, ErrorCode>>,
    },
    /// Up to 4 MiB of the blob from `start`; none once it is deleted.
    ReadMove {
        blob: BlobMove,
        start: u64,
        reply: oneshot::Sender<Result<Vec<u8>, ErrorCode>>,
    },
    /// The storage holds the object: whether the blob is still there and now moved.
    FinishMove {
        blob: BlobMove,
        reply: oneshot::Sender<Result<bool, ErrorCode>>,
    },
    /// To remove a part of the bytes that moved blobs still have in the store: whether any may be
    /// left.
    RemoveMoved {
        reply: oneshot::Sender<Result<bool, ErrorCode>>,
    },
    /// The next object to delete after `after`.
    NextDeletion {
        after: String,
        reply: oneshot::Sender<Result<Option<String>, ErrorCode>>,
    },
    /// The storage no longer holds the object.
    Deleted {
        object: String,
        reply: oneshot::Sender<Result<(), ErrorCode>>,
    },
}

/// What goes with the reply to a connection's request: its place, and its turn, given back when
/// the reply has been handed over.
struct Asked {
    by: ConnectionId,
    place: OwnedSemaphorePermit,
    turn: OwnedSemaphorePermit,
}

/// Starts the relay's thread, which takes the memory of large replies from `memory`; returns
/// where to send it commands. The thread ends when every
/// sender is dropped.
pub(crate) fn start<S, A>(relay: Relay<S, A>, memory: Arc<ReplyMemory>) -> mpsc::Sender<Command>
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
    memory: &Arc<ReplyMemory>,
) {
    let mut connections: HashMap<ConnectionId, Outbox> = HashMap::new();
    // Waits are measured with the monotonic clock, so that a step of the wall clock does
    // not hold the ticks back; the relay itself is given wall-clock time.
    let most = Duration::from_millis(MOST_BETWEEN_TICKS);
    // None yet: the first is due at once, since a relay that was stopped may have left content of a
    // deleted account, which nothing else tells it of.
    let mut last_tick: Option<Instant> = None;
    loop {
        let to_next_tick = last_tick.map_or(Duration::ZERO, |at| most.saturating_sub(at.elapsed()));
        let until_wake = relay
            .wakes_at()
            .map_or(most, |at| Duration::from_millis(at.saturating_sub(now())));
        let wait = until_wake.min(to_next_tick);
        match inbox.recv_timeout(wait) {
            Ok(Command::Stop { reply }) => {
                let out = relay.stop(now(), STOP_RETRY);
                deliver(&mut connections, memory, out, None);
                drop(relay);
                let _ = reply.send(());
                return;
            }
            Ok(command) => {
                let (out, asked) = handle(&mut relay, &mut connections, command);
                deliver(&mut connections, memory, out, asked);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
        let time = now();
        if last_tick.is_none_or(|at| at.elapsed() >= most)
            || relay.wakes_at().is_some_and(|at| at <= time)
        {
            let out = relay.tick(time);
            deliver(&mut connections, memory, out, None);
            last_tick = Some(Instant::now());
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
) -> (Vec<Output>, Option<Asked>) {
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
            turn,
            budget,
        } => {
            let out = relay.receive(id, &bytes, time, &OsRandom);
            drop((bytes, budget));
            if let Some(outbox) = connections.get(&id)
                && relay.logged_in(id)
            {
                outbox.state.logged_in.store(true, Ordering::Relaxed);
            }
            let asked = Asked {
                by: id,
                place,
                turn,
            };
            return (out, Some(asked));
        }
        Command::Health { reply } => {
            let _ = reply.send(());
        }
        Command::Reading { id } => relay.still_there(id, time),
        Command::Closed { id } => {
            connections.remove(&id);
            relay.close(id, time);
        }
        blob @ (Command::StartUpload { .. }
        | Command::PutBlob { .. }
        | Command::BlobLength { .. }
        | Command::GetBlob { .. }
        | Command::DeleteBlob { .. }) => handle_blob(relay, blob, time),
        Command::Account {
            account,
            request,
            reply,
        } => {
            let done = match request {
                AccountRequest::Read => Ok(Vec::new()),
                AccountRequest::Limit(limit) => {
                    relay.set_account_limit(&account, limit).map(|_| Vec::new())
                }
                AccountRequest::Delete => relay.delete_account(&account, time),
            };
            let (out, result) = match done {
                Ok(out) => (out, relay.account(&account)),
                Err(code) => (Vec::new(), Err(code)),
            };
            let _ = reply.send(result);
            return (out, None);
        }
        Command::Object(request) => handle_object(relay, request),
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
            let result = relay.find_blob_bytes(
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

/// A step of the object storage's thread, answered on its reply channel.
fn handle_object<S: RelayStore, A: Access>(relay: &mut Relay<S, A>, request: ObjectRequest) {
    match request {
        ObjectRequest::StartMove { after, id, reply } => {
            let _ = reply.send(relay.start_blob_move(after.as_ref(), id));
        }
        ObjectRequest::ReadMove { blob, start, reply } => {
            let _ = reply.send(relay.read_blob_move(&blob, start));
        }
        ObjectRequest::FinishMove { blob, reply } => {
            let _ = reply.send(relay.finish_blob_move(&blob));
        }
        ObjectRequest::RemoveMoved { reply } => {
            let _ = reply.send(relay.remove_moved_bytes());
        }
        ObjectRequest::NextDeletion { after, reply } => {
            let _ = reply.send(relay.object_to_delete(&after));
        }
        ObjectRequest::Deleted { object, reply } => {
            let _ = reply.send(relay.object_deleted(&object));
        }
    }
}

/// Hands each output to its connection's task; a closed connection is forgotten. The place of
/// the request just handled goes with the first message to its connection, the reply; its turn
/// is given back at the end, when the reply's bytes are counted, or, for a reply refused for
/// want of memory, later. A connection that is far behind
/// in reading is forgotten when a push comes: its task writes what it was given, then ends.
fn deliver(
    connections: &mut HashMap<ConnectionId, Outbox>,
    memory: &Arc<ReplyMemory>,
    out: Vec<Output>,
    asked: Option<Asked>,
) {
    let (mut place, mut turn) = asked.map_or((None, None), |asked| {
        (Some((asked.by, asked.place)), Some(asked.turn))
    });
    for output in out {
        match output {
            Output::Send { to, message } => {
                let with = place.take_if(|(id, _)| *id == to).map(|(_, place)| place);
                if let Some(outbox) = connections.get(&to) {
                    let push = with.is_none();
                    if push && outbox.state.queued.load(Ordering::Relaxed) > PUSH_BACKLOG {
                        outbox.state.behind.store(true, Ordering::Relaxed);
                        outbox.state.drain.notify_one();
                        connections.remove(&to);
                        continue;
                    }
                    let (message, budget, refused) = counted(memory, outbox.address, message, push);
                    outbox
                        .state
                        .queued
                        .fetch_add(message.len(), Ordering::Relaxed);
                    let _ = outbox.to.send(ToConnection::Send {
                        message,
                        place: with,
                        budget,
                        rest: if refused { turn.take() } else { None },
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

/// A message to a client at `address` with its share of the memory for replies, when it is over
/// [`UNCOUNTED_MESSAGE`]. A reply for which there is no memory, overall or for the address,
/// becomes `rateLimited` (then the last value is true), and the device asks again; a push goes uncounted, up to
/// [`PUSH_BACKLOG`].
fn counted(
    memory: &Arc<ReplyMemory>,
    address: IpAddr,
    message: Vec<u8>,
    push: bool,
) -> (Vec<u8>, Option<ReplyShare>, bool) {
    if message.len() <= UNCOUNTED_MESSAGE {
        return (message, None, false);
    }
    let share = memory.take(address, message.len());
    if share.is_some() || push {
        return (message, share, false);
    }
    let refusal = Body::Error {
        code: ErrorCode::RateLimited.code(),
        value: Value::Uint(NO_MEMORY_WAIT),
    };
    let refusal = Message::new(request_id(&message), refusal).encode();
    (refusal, None, true)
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
pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use tokio::sync::Semaphore;
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    use super::*;

    const ID: ConnectionId = 1;

    /// One connection, the state its task shares, and what its task would receive.
    fn one_connection() -> (
        HashMap<ConnectionId, Outbox>,
        Arc<Outgoing>,
        UnboundedReceiver<ToConnection>,
    ) {
        let (to, from_relay) = unbounded_channel();
        let state = Arc::new(Outgoing::default());
        let outbox = Outbox {
            to,
            state: state.clone(),
            address: IpAddr::from([192, 0, 2, 1]),
        };
        (HashMap::from([(ID, outbox)]), state, from_relay)
    }

    /// A request of the connection, with a place of `places` and the turn of `turns`.
    fn asked(places: &Arc<Semaphore>, turns: &Arc<Semaphore>) -> Asked {
        Asked {
            by: ID,
            place: places.clone().try_acquire_owned().unwrap(),
            turn: turns.clone().try_acquire_owned().unwrap(),
        }
    }

    /// The bytes handed to a connection are counted until its task has written them, and its
    /// reply carries the request's place; the turn comes back once they are counted.
    #[test]
    fn messages_handed_to_a_connection_are_counted() {
        let (mut connections, state, mut from_relay) = one_connection();
        let memory = Arc::new(ReplyMemory::new(1 << 20));
        let places = Arc::new(Semaphore::new(1));
        let turns = Arc::new(Semaphore::new(1));
        let asked = asked(&places, &turns);
        let out = vec![
            Output::Send {
                to: ID,
                message: vec![0; 100],
            },
            Output::Send {
                to: ID,
                message: vec![0; 20],
            },
            Output::Send {
                to: 2,
                message: vec![0; 7],
            },
        ];
        deliver(&mut connections, &memory, out, Some(asked));
        assert_eq!(state.queued.load(Ordering::Relaxed), 120);
        assert_eq!(places.available_permits(), 0);
        assert_eq!(turns.available_permits(), 1);
        let Ok(ToConnection::Send {
            message,
            place: Some(_),
            budget: None,
            rest: None,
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

    /// 32 replies of 4 MiB to clients of one address that read none hold no more than the
    /// address's quarter of the memory for replies: those past it are answered `rateLimited`,
    /// while a `loginResult` for 256 databases is not. The memory comes back when the replies
    /// are written, or dropped with their connection.
    #[test]
    fn large_replies_take_their_memory_or_are_refused() {
        let (mut connections, _state, mut from_relay) = one_connection();
        let memory = Arc::new(ReplyMemory::new(80 << 20));
        let places = Arc::new(Semaphore::new(34));
        let turns = Arc::new(Semaphore::new(1));
        let large = Body::MailboxBody {
            body: Some(vec![1; 4 << 20]),
        };
        let mut rested = 0;
        for request in 1..=32 {
            let message = Message::new(request, large.clone()).encode();
            let out = vec![Output::Send { to: ID, message }];
            deliver(&mut connections, &memory, out, Some(asked(&places, &turns)));
            // Its turn is kept with a refusal: the test gives it back at once.
            if turns.available_permits() == 0 {
                rested += 1;
                turns.add_permits(1);
            }
        }
        assert_eq!(rested, 28);
        let login = Body::LoginResult {
            token: [0xff; 32],
            expires: u64::MAX,
            results: (0..=255).map(|n| ([n; 16], u64::from(n))).collect(),
        };
        let login = Message::new(33, login).encode();
        let out = vec![Output::Send {
            to: ID,
            message: login.clone(),
        }];
        deliver(&mut connections, &memory, out, Some(asked(&places, &turns)));
        let mut sent = Vec::new();
        while let Ok(ToConnection::Send {
            message, budget, ..
        }) = from_relay.try_recv()
        {
            sent.push((message, budget));
        }
        assert_eq!(sent.len(), 33);
        assert_eq!(sent.pop().unwrap().0, login);
        let counted = sent.iter().filter(|(_, budget)| budget.is_some()).count();
        assert_eq!(counted, 4, "four of 4 MiB and a little fit in 20 MiB");
        for (request, (reply, budget)) in (1..).zip(&sent) {
            assert_eq!(request_id(reply), request);
            if budget.is_none() {
                let refused = Body::Error {
                    code: ErrorCode::RateLimited.code(),
                    value: Value::Uint(1_000),
                };
                assert_eq!(*reply, Message::new(request, refused).encode());
            }
        }
        drop(sent);
        assert_eq!(memory.held(), 0);

        let message = Message::new(34, large).encode();
        let out = vec![Output::Send { to: ID, message }];
        deliver(&mut connections, &memory, out, Some(asked(&places, &turns)));
        assert!(memory.held() > 0);
        drop(from_relay);
        assert_eq!(memory.held(), 0, "the connection's task ended");
    }

    /// Pushes to a client that does not read them end the connection once much waits, and are
    /// not kept without end.
    #[test]
    fn a_connection_far_behind_in_its_pushes_is_closed() {
        let (mut connections, state, mut from_relay) = one_connection();
        let memory = Arc::new(ReplyMemory::new(MAX_MESSAGE_BYTES));
        let push = || {
            vec![Output::Send {
                to: ID,
                message: vec![0; 1 << 20],
            }]
        };
        for _ in 0..100 {
            deliver(&mut connections, &memory, push(), None);
        }
        assert!(connections.is_empty());
        assert!(state.behind.load(Ordering::Relaxed), "read no more");
        let waiting = state.queued.load(Ordering::Relaxed);
        assert_eq!(waiting, PUSH_BACKLOG + (1 << 20));
        let mut written = 0;
        while let Ok(ToConnection::Send { message, .. }) = from_relay.try_recv() {
            written += message.len();
        }
        assert_eq!(written, waiting);
        assert!(from_relay.is_closed(), "its task ends after them");
    }
}
