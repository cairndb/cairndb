//! The devices: each a task with the device's own state machine (`cairndb-sync`) and WebSocket,
//! so the relay gets the logins, keepalives, batches, fetches and reconnections that real
//! devices send, and each write is signed, sealed, fetched, checked and opened. In place of the
//! core, a device keeps only its version vector, and a write holds the time it was made.

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use cairndb_crypto::{Key, OsRandom, PrivateKeys, Seeds, make_grant};
use cairndb_sync::device_list::{Body, DeviceId, Entry, KeyBytes, Kind, SyncId, device_id};
use cairndb_sync::protocol::{
    Action, Connection, DatabaseSync, Event, Joining, NewDatabase, State, SyncOptions,
};
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use super::common::{now, origin};
use super::socket::Socket;

/// The clock that writes are stamped with.
static STARTED: LazyLock<Instant> = LazyLock::new(Instant::now);
/// The start of a write's bytes: an array of six and a 16-byte string, the device id.
const WRITE_START: [u8; 2] = [0x86, 0x50];

/// What the devices saw, all of them together.
#[derive(Default)]
pub struct Seen {
    /// Each login's time, from the start of connecting to the relay's answer.
    logins: Mutex<Vec<Duration>>,
    /// Each write's time to each other device, from when it was made to when that device had
    /// checked and opened it.
    arrivals: Mutex<Vec<Duration>>,
    /// The devices logged in now.
    pub online: AtomicUsize,
    /// The connections that closed.
    pub closed: AtomicUsize,
    /// The connections that did not open.
    pub not_opened: AtomicUsize,
    /// Why one did not, the last time.
    pub why_not: Mutex<String>,
}

impl Seen {
    pub fn logins(&self) -> usize {
        self.logins.lock().unwrap().len()
    }

    pub fn arrivals(&self) -> usize {
        self.arrivals.lock().unwrap().len()
    }

    pub fn take_logins(&self) -> Vec<Duration> {
        std::mem::take(&mut self.logins.lock().unwrap())
    }

    pub fn take_arrivals(&self) -> Vec<Duration> {
        std::mem::take(&mut self.arrivals.lock().unwrap())
    }
}

enum Order {
    /// Sync; the permit is given back once the device has first caught up.
    Start(OwnedSemaphorePermit),
    /// Make one write.
    Write,
}

/// A device's task, as the scenarios see it. The task ends when this is dropped.
pub struct Device {
    orders: UnboundedSender<Order>,
}

impl Device {
    pub fn start(&self, turn: OwnedSemaphorePermit) {
        self.orders.send(Order::Start(turn)).unwrap();
    }

    pub fn write(&self) {
        self.orders.send(Order::Write).unwrap();
    }
}

/// A new database for `size` devices, the first of which creates it on the relay and adds the
/// others. `number` is the first device's, over all databases: each has an address of its own.
pub fn database(size: usize, number: u32, port: u16, seen: &Arc<Seen>) -> Vec<Device> {
    let mut sync_id = [0; 16];
    sync_id[..4].copy_from_slice(&number.to_be_bytes());
    let seeds: Vec<Seeds> = (0..size)
        .map(|_| Seeds::generate(&OsRandom).unwrap())
        .collect();
    let keys: Vec<PrivateKeys> = seeds.iter().map(PrivateKeys::from_seeds).collect();
    let identity = PrivateKeys::from_seeds(&Seeds::generate(&OsRandom).unwrap());
    let id = |at: usize| device_id(&sync_id, &keys[at].public_keys().fingerprint());
    let epoch_key = Key::from_bytes([1; 32]);

    let created = DatabaseSync::create(
        NewDatabase {
            sync_id,
            identity: &identity,
            device: PrivateKeys::from_seeds(&seeds[0]),
            device_ids: vec![id(0)],
            epoch_key: epoch_key.clone(),
            admission: None,
        },
        &OsRandom,
    )
    .unwrap();
    let mut parent = *created.device_list().state().heads().first().unwrap();
    let (mut entries, mut grants) = (Vec::new(), Vec::new());
    for (entry_number, added) in (2..).zip(&keys[1..]) {
        let body = Body {
            sync_id,
            number: entry_number,
            parents: vec![parent],
            signer: keys[0].public_keys().fingerprint(),
            kind: Kind::AddDevice {
                device_keys: KeyBytes::of(added.public_keys()),
            },
        };
        let entry = Entry::sign(body, &keys[0], &OsRandom).unwrap();
        parent = entry.hash();
        entries.push(entry.encode());
        let to = added.public_keys();
        grants.push(make_grant(&sync_id, 1, &epoch_key, to, &keys[0], &OsRandom).unwrap());
    }

    let mut syncs = vec![created];
    syncs.extend(seeds[1..].iter().map(|seeds| {
        DatabaseSync::join(Joining {
            sync_id,
            identity: identity.public_keys().fingerprint(),
            device: PrivateKeys::from_seeds(seeds),
            target: BTreeMap::new(),
            added_by: None,
            added_before: None,
        })
    }));
    let mut devices = Vec::new();
    for (at, sync) in syncs.into_iter().enumerate() {
        let mut machine = Connection::new(&origin(port), SyncOptions::default()).unwrap();
        machine.add(sync);
        let [_, b, c, d] = (number + u32::try_from(at).unwrap()).to_be_bytes();
        let mut task = Task {
            sync_id,
            id: id(at),
            machine,
            link: Link::None,
            port,
            address: format!("10.{b}.{c}.{d}"),
            vector: BTreeMap::new(),
            turn: None,
            connecting: Instant::now(),
            online: false,
            seen: seen.clone(),
        };
        task.tell_core_state();
        if at == 0 {
            task.handle(Event::AppendEntries {
                sync_id,
                entries: std::mem::take(&mut entries),
                grants: std::mem::take(&mut grants),
            });
        }
        let (orders, inbox) = unbounded_channel();
        tokio::spawn(task.run(inbox));
        devices.push(Device { orders });
    }
    devices
}

/// A device's connection.
enum Link {
    None,
    Opening(Pin<Box<dyn Future<Output = Result<Socket, String>> + Send>>),
    Open(Box<Socket>),
}

enum LinkEvent {
    Opened(Box<Socket>),
    Failed(String),
    Received(Vec<u8>),
    Closed,
}

impl Link {
    /// What happens next on it: never anything without one.
    async fn next(&mut self) -> LinkEvent {
        match self {
            Self::None => std::future::pending().await,
            Self::Opening(opening) => match opening.await {
                Ok(socket) => LinkEvent::Opened(Box::new(socket)),
                Err(why) => LinkEvent::Failed(why),
            },
            Self::Open(socket) => match socket.next().await {
                Some(bytes) => LinkEvent::Received(bytes),
                None => LinkEvent::Closed,
            },
        }
    }
}

struct Task {
    sync_id: SyncId,
    id: DeviceId,
    machine: Connection,
    link: Link,
    port: u16,
    /// The address that the relay counts it by.
    address: String,
    /// The last write it has of each device.
    vector: BTreeMap<DeviceId, u64>,
    /// Its turn among those that start at once.
    turn: Option<OwnedSemaphorePermit>,
    /// When it last began to connect.
    connecting: Instant,
    /// Whether it is logged in.
    online: bool,
    seen: Arc<Seen>,
}

impl Task {
    async fn run(mut self, mut inbox: UnboundedReceiver<Order>) {
        loop {
            let wait = self
                .machine
                .wakes_at()
                .map(|at| Duration::from_millis(at.saturating_sub(now())));
            tokio::select! {
                order = inbox.recv() => match order {
                    Some(Order::Start(turn)) => {
                        self.turn = Some(turn);
                        self.handle(Event::Start);
                    }
                    Some(Order::Write) => self.write(),
                    None => break,
                },
                event = self.link.next() => self.take(event),
                () = tokio::time::sleep(wait.unwrap_or_default()), if wait.is_some() => {
                    self.handle(Event::Timer);
                }
            }
        }
        self.set_online(false);
    }

    fn take(&mut self, event: LinkEvent) {
        match event {
            LinkEvent::Opened(socket) => {
                self.link = Link::Open(socket);
                self.handle(Event::Connected);
            }
            LinkEvent::Failed(why) => {
                self.link = Link::None;
                self.seen.not_opened.fetch_add(1, Ordering::Relaxed);
                *self
                    .seen
                    .why_not
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = why;
                self.handle(Event::Closed);
            }
            LinkEvent::Received(bytes) => self.handle(Event::Received(&bytes)),
            LinkEvent::Closed => self.lost(),
        }
    }

    /// The connection closed, and the machine did not ask for it.
    fn lost(&mut self) {
        self.link = Link::None;
        self.seen.closed.fetch_add(1, Ordering::Relaxed);
        self.set_online(false);
        self.handle(Event::Closed);
    }

    fn handle(&mut self, event: Event<'_>) {
        let actions = self.machine.handle(event, now(), &OsRandom).unwrap();
        self.carry_out(actions);
        if !self.online && self.machine.session_token(&self.sync_id).is_some() {
            self.set_online(true);
            let took = self.connecting.elapsed();
            self.seen.logins.lock().unwrap().push(took);
        }
        if self.turn.is_some() && self.is_up_to_date() {
            self.turn = None;
        }
    }

    fn carry_out(&mut self, actions: Vec<Action>) {
        for action in actions {
            match action {
                Action::Connect => {
                    self.connecting = Instant::now();
                    let opening = Socket::open(self.port, self.address.clone());
                    self.link = Link::Opening(Box::pin(opening));
                }
                Action::Close => {
                    self.link = Link::None;
                    self.seen.closed.fetch_add(1, Ordering::Relaxed);
                    self.set_online(false);
                }
                Action::Send(bytes) => {
                    if let Link::Open(socket) = &mut self.link
                        && socket.send(bytes).is_err()
                    {
                        return self.lost();
                    }
                }
                Action::Apply { transactions, .. } => self.apply(&transactions),
                Action::JoinFailed { error, .. } => panic!("not added: {error:?}"),
                _ => {}
            }
        }
    }

    /// Takes writes in as the core would, and notes how long each took to get here.
    fn apply(&mut self, writes: &[Vec<u8>]) {
        for write in writes {
            let (id, number, made) = read_write(write);
            let took = STARTED.elapsed().saturating_sub(made);
            self.seen.arrivals.lock().unwrap().push(took);
            self.vector.insert(id, number);
        }
        self.handle(Event::Applied {
            sync_id: self.sync_id,
            version_vector: self.vector.clone(),
            refused: Vec::new(),
        });
    }

    fn write(&mut self) {
        let number = self.vector.entry(self.id).or_default();
        *number += 1;
        let write = make_write(&self.id, *number, STARTED.elapsed());
        self.handle(Event::Transactions {
            sync_id: self.sync_id,
            transactions: vec![write],
        });
    }

    fn tell_core_state(&mut self) {
        self.handle(Event::CoreState {
            sync_id: self.sync_id,
            version_vector: BTreeMap::new(),
            schema: 1,
            quarantined: 0,
            refused: Vec::new(),
            set_aside: BTreeMap::new(),
            copied: Vec::new(),
            brought: BTreeMap::new(),
        });
    }

    fn is_up_to_date(&self) -> bool {
        self.online
            && self
                .machine
                .status(&self.sync_id)
                .is_some_and(|status| status.state == State::UpToDate)
    }

    fn set_online(&mut self, online: bool) {
        if self.online != online {
            self.online = online;
            if online {
                self.seen.online.fetch_add(1, Ordering::Relaxed);
            } else {
                self.seen.online.fetch_sub(1, Ordering::Relaxed);
            }
        }
    }
}

/// A transaction with one write (`spec/storage.md` section 5.6), as far as sync reads it:
/// `[device, first, saw, schema, hash, writes]`. In the write's place are the microseconds from
/// [`STARTED`] to `made`.
fn make_write(id: &DeviceId, number: u64, made: Duration) -> Vec<u8> {
    let micros = u64::try_from(made.as_micros()).unwrap();
    let mut bytes = WRITE_START.to_vec();
    bytes.extend_from_slice(id);
    // Its head has the number in it only up to 23: a device makes fewer writes in one part.
    bytes.push(u8::try_from(number).unwrap());
    assert!(number < 24, "too many writes for one device");
    // It saw nothing, under schema 1, with a hash of 32 bytes.
    bytes.extend_from_slice(&[0xa0, 0x01, 0x58, 0x20]);
    bytes.extend_from_slice(&[3; 32]);
    bytes.extend_from_slice(&[0x81, 0x48]);
    bytes.extend_from_slice(&micros.to_be_bytes());
    bytes
}

/// The device id and number of a write of [`make_write`], and when it was made.
fn read_write(bytes: &[u8]) -> (DeviceId, u64, Duration) {
    let (id, rest) = bytes[WRITE_START.len()..].split_first_chunk().unwrap();
    let made = u64::from_be_bytes(*bytes.last_chunk().unwrap());
    (*id, u64::from(rest[0]), Duration::from_micros(made))
}
