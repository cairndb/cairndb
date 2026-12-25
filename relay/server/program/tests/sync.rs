//! Two devices whose state machines (`cairndb-sync`) sync real databases through the relay
//! program over WebSocket. Device A creates the database and adds B; each writes, and both end
//! with the same records. Then the relay is stopped in the middle of a sync and started again
//! on the same store: the devices reconnect and finish.

mod common;

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::net::TcpStream;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cairndb_core::{Database, Entry as CoreEntry, Location, Platform, Schema, TestPlatform, Value};
use cairndb_crypto::{Key, OsRandom, PrivateKeys, Seeds, make_grant};
use cairndb_sync::device_list::{Body, DeviceId, Entry, KeyBytes, Kind, device_id};
use cairndb_sync::protocol::{
    Action, Connection, DatabaseSync, Event, Joining, NewDatabase, State, SyncOptions,
};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

use common::*;

fn now() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

/// A test platform that gives a new database the device id the device's keys derive.
struct WithDeviceId {
    inner: TestPlatform,
    id: Mutex<Option<DeviceId>>,
}

impl Platform for WithDeviceId {
    fn now(&self) -> i64 {
        self.inner.now()
    }

    fn fill_random(&self, bytes: &mut [u8]) -> cairndb_core::Result<()> {
        if bytes.len() == 16
            && let Some(id) = self.id.lock().unwrap().take()
        {
            bytes.copy_from_slice(&id);
            return Ok(());
        }
        self.inner.fill_random(bytes)
    }

    fn load_write_number(&self, device: &DeviceId) -> cairndb_core::Result<Option<u64>> {
        self.inner.load_write_number(device)
    }

    fn store_write_number(&self, device: &DeviceId, number: u64) -> cairndb_core::Result<()> {
        self.inner.store_write_number(device, number)
    }

    fn compare_and_set_write_number(
        &self,
        device: &DeviceId,
        expected: u64,
        number: u64,
    ) -> cairndb_core::Result<bool> {
        self.inner
            .compare_and_set_write_number(device, expected, number)
    }

    fn create_write_number(&self, device: &DeviceId, number: u64) -> cairndb_core::Result<bool> {
        self.inner.create_write_number(device, number)
    }

    fn remove_file(&self, path: &Path) -> cairndb_core::Result<()> {
        self.inner.remove_file(path)
    }

    fn file_exists(&self, path: &Path) -> cairndb_core::Result<bool> {
        self.inner.file_exists(path)
    }
}

fn open(seed: u64, id: Option<DeviceId>) -> Database {
    let schema = Schema::from_json(&serde_json::json!({
        "version": 1,
        "collections": { "items": {
            "primaryKey": "id",
            "fields": { "id": { "type": "string" }, "n": { "type": "number" } }
        } }
    }))
    .unwrap();
    let platform = WithDeviceId {
        inner: TestPlatform::new(1_000, seed),
        id: Mutex::new(id),
    };
    Database::open(Location::Memory, "test", &[schema], Box::new(platform)).unwrap()
}

/// A device: its database, its sync machine, and its WebSocket to the relay, if open.
struct Device {
    db: Database,
    machine: Connection,
    socket: Option<WebSocket<MaybeTlsStream<TcpStream>>>,
    wants_socket: bool,
    handed_to: u64,
}

impl Device {
    fn handle(&mut self, port: u16, event: Event<'_>) {
        let actions = self.machine.handle(event, now(), &OsRandom).unwrap();
        self.carry(port, actions);
    }

    fn carry(&mut self, port: u16, actions: Vec<Action>) {
        let mut queue = std::collections::VecDeque::from(actions);
        while let Some(action) = queue.pop_front() {
            match action {
                Action::Connect => self.wants_socket = true,
                Action::Close => {
                    self.socket = None;
                    self.wants_socket = false;
                }
                Action::Send(bytes) => {
                    if let Some(socket) = &mut self.socket
                        && send(socket, bytes).is_err()
                    {
                        self.socket = None;
                        queue.extend(
                            self.machine
                                .handle(Event::Closed, now(), &OsRandom)
                                .unwrap(),
                        );
                    }
                }
                Action::Apply {
                    sync_id,
                    transactions,
                } => {
                    let entries: Vec<CoreEntry> = transactions
                        .into_iter()
                        .map(CoreEntry::from_bytes)
                        .collect();
                    let report = self.db.apply(&entries).unwrap();
                    assert_eq!(report.refused, []);
                    let event = Event::Applied {
                        sync_id,
                        version_vector: self.db.version_vector().unwrap(),
                        refused: Vec::new(),
                    };
                    queue.extend(self.machine.handle(event, now(), &OsRandom).unwrap());
                }
                _ => {}
            }
        }
        let _ = port;
    }

    /// One turn: open the socket the machine asked for, take in what arrived, fire timers.
    fn turn(&mut self, port: u16) {
        if self.wants_socket && self.socket.is_none() {
            self.wants_socket = false;
            match connect(port) {
                Some(socket) => {
                    self.socket = Some(socket);
                    self.handle(port, Event::Connected);
                }
                None => self.handle(port, Event::Closed),
            }
        }
        while let Some(socket) = &mut self.socket {
            match socket.read() {
                Ok(Message::Binary(bytes)) => self.handle(port, Event::Received(&bytes)),
                Ok(_) => {}
                Err(tungstenite::Error::Io(e)) if e.kind() == ErrorKind::WouldBlock => {
                    let _ = socket.flush();
                    break;
                }
                Err(_) => {
                    self.socket = None;
                    self.handle(port, Event::Closed);
                }
            }
        }
        if self.machine.wakes_at().is_some_and(|t| t <= now()) {
            self.handle(port, Event::Timer);
        }
    }

    /// Hands the machine the device's own transactions not handed yet.
    fn hand_own(&mut self, port: u16) {
        let own = self.db.device_id();
        let vector: BTreeMap<DeviceId, u64> = self
            .db
            .version_vector()
            .unwrap()
            .into_keys()
            .map(|id| (id, if id == own { self.handed_to } else { u64::MAX }))
            .chain([(own, self.handed_to)])
            .collect();
        let latest = self.db.version_vector().unwrap().get(&own).copied();
        let mut after = None;
        loop {
            let page = self.db.entries_page(&vector, after, 1 << 20).unwrap();
            if !page.entries.is_empty() {
                let transactions = page
                    .entries
                    .into_iter()
                    .map(CoreEntry::into_bytes)
                    .collect();
                self.handle(
                    port,
                    Event::Transactions {
                        sync_id: SYNC_ID,
                        transactions,
                    },
                );
            }
            match page.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        if let Some(latest) = latest {
            self.handed_to = latest;
        }
    }

    fn write(&mut self, port: u16, key: &str, n: i64) {
        self.db
            .write(|tx| {
                let record = BTreeMap::from([
                    ("id".to_owned(), Value::from(key)),
                    ("n".to_owned(), Value::Integer(n)),
                ]);
                tx.insert("items", &record)?;
                Ok(())
            })
            .unwrap();
        self.hand_own(port);
    }

    fn up_to_date(&self) -> bool {
        let status = self.machine.status(&SYNC_ID).unwrap();
        self.socket.is_some()
            && status.state == State::UpToDate
            && status.pending_up == 0
            && status.pending_down == 0
    }

    fn records(&self) -> Vec<cairndb_core::Record> {
        (1..=21)
            .map(|i| format!("a{i}"))
            .chain(["b1".to_owned()])
            .filter_map(|key| self.db.get("items", &key).unwrap())
            .collect()
    }
}

fn send(
    socket: &mut WebSocket<MaybeTlsStream<TcpStream>>,
    bytes: Vec<u8>,
) -> tungstenite::Result<()> {
    match socket.send(Message::Binary(bytes.into())) {
        Err(tungstenite::Error::Io(e)) if e.kind() == ErrorKind::WouldBlock => Ok(()),
        other => other,
    }
}

/// Device A creates the database and adds B; B joins with an empty database.
fn devices(port: u16) -> [Device; 2] {
    let identity = PrivateKeys::from_seeds(&Seeds::generate(&OsRandom).unwrap());
    let a_seeds = Seeds::generate(&OsRandom).unwrap();
    let a_device_keys = PrivateKeys::from_seeds(&a_seeds);
    let b_seeds = Seeds::generate(&OsRandom).unwrap();
    let b_keys = PrivateKeys::from_seeds(&b_seeds);
    let epoch_key = Key::from_bytes([1; 32]);
    let a_db = open(1, None);
    let a_sync = DatabaseSync::create(
        NewDatabase {
            sync_id: SYNC_ID,
            identity: &identity,
            device: PrivateKeys::from_seeds(&a_seeds),
            device_ids: vec![a_db.device_id()],
            epoch_key: Key::from_bytes([1; 32]),
            admission: None,
        },
        &OsRandom,
    )
    .unwrap();
    let create = *a_sync.device_list().state().heads().first().unwrap();
    let body = Body {
        sync_id: SYNC_ID,
        number: 2,
        parents: vec![create],
        signer: a_device_keys.public_keys().fingerprint(),
        kind: Kind::AddDevice {
            device_keys: KeyBytes::of(b_keys.public_keys()),
        },
    };
    let add_b = Entry::sign(body, &a_device_keys, &OsRandom)
        .unwrap()
        .encode();
    let grant_b = make_grant(
        &SYNC_ID,
        1,
        &epoch_key,
        b_keys.public_keys(),
        &a_device_keys,
        &OsRandom,
    )
    .unwrap();
    let options = SyncOptions::default();
    let mut a_machine = Connection::new(&origin(port), options).unwrap();
    a_machine.add(a_sync);
    let mut b_machine = Connection::new(&origin(port), options).unwrap();
    b_machine.add(DatabaseSync::join(Joining {
        sync_id: SYNC_ID,
        identity: identity.public_keys().fingerprint(),
        device: PrivateKeys::from_seeds(&b_seeds),
        target: BTreeMap::new(),
        added_by: None,
        added_before: None,
    }));
    let b_fingerprint = b_keys.public_keys().fingerprint();
    let mut devices = [a_db, open(2, Some(device_id(&SYNC_ID, &b_fingerprint)))]
        .into_iter()
        .zip([a_machine, b_machine])
        .map(|(db, machine)| Device {
            db,
            machine,
            socket: None,
            wants_socket: false,
            handed_to: 0,
        })
        .collect::<Vec<_>>();
    devices[0].handle(
        port,
        Event::AppendEntries {
            sync_id: SYNC_ID,
            entries: vec![add_b],
            grants: vec![grant_b],
        },
    );
    for device in &mut devices {
        let core = Event::CoreState {
            sync_id: SYNC_ID,
            version_vector: device.db.version_vector().unwrap(),
            schema: 1,
            quarantined: 0,
            refused: Vec::new(),
            set_aside: BTreeMap::new(),
            copied: Vec::new(),
            brought: std::collections::BTreeMap::new(),
        };
        device.handle(port, core);
        device.handle(port, Event::Start);
    }
    devices.try_into().ok().unwrap()
}

/// Turns of both devices until `done`, for at most `seconds`.
fn run_until(
    devices: &mut [Device; 2],
    port: u16,
    seconds: u64,
    done: impl Fn(&[Device; 2]) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut turns: u64 = 0;
    while !done(devices) {
        turns += 1;
        if Instant::now() >= deadline {
            for device in devices.iter() {
                eprintln!(
                    "socket {}, {} records, {:?}, {:?}",
                    device.socket.is_some(),
                    device.records().len(),
                    device.machine.state(),
                    device.machine.status(&SYNC_ID)
                );
            }
            panic!("the devices did not get there in time");
        }
        for device in devices.iter_mut() {
            device.turn(port);
            // Now and then the app asks for an exchange, as after a push it missed.
            if device.socket.is_some() && turns.is_multiple_of(200) {
                device.handle(port, Event::SyncNow);
                device.handle(port, Event::Flush { sync_id: SYNC_ID });
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn in_sync(devices: &[Device; 2], records: usize) -> bool {
    devices.iter().all(Device::up_to_date)
        && devices[0].records().len() == records
        && devices[0].records() == devices[1].records()
}

#[test]
fn two_devices_sync_through_the_relay_across_a_restart() {
    let folder = Folder::new("sync");
    let store = folder.0.join("relay.sqlite3");
    let port = free_port();
    let relay = RelayProcess::start(port, &store);
    let mut devices = devices(port);
    devices[0].write(port, "a1", 1);
    run_until(&mut devices, port, 60, |d| in_sync(d, 1));
    devices[1].write(port, "b1", 2);
    run_until(&mut devices, port, 60, |d| in_sync(d, 2));

    // A writes, and the relay stops while the batches are on their way.
    for i in 0..20 {
        devices[0].write(port, &format!("a{}", i + 2), i);
    }
    for device in &mut devices {
        device.handle(port, Event::Flush { sync_id: SYNC_ID });
        device.turn(port);
    }
    drop(relay);
    let _relay = RelayProcess::start(port, &store);
    run_until(&mut devices, port, 120, |d| in_sync(d, 22));
}
