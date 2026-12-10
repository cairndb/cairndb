//! Property test of the device's state machine (`spec/sync.md` sections 7 and 12.1) over real
//! databases and an in-memory relay written here (the relay server is another program).
//!
//! Device A creates a database and adds devices B and C; B and C join with empty databases.
//! All three write at random while connections open, fail and close, the relay and the devices
//! take turns at random, and time moves on. Each connection keeps its messages in order, as a
//! WebSocket does; what is reordered is how the devices' and the relay's turns interleave. Once
//! the network heals and everything is delivered, every device holds the same records.
//!
//! Devices also restart at random: the machine is built again from what the device stored of
//! its actions (`DatabaseSync::resume`). The relay pings with ids that may equal the device's
//! own, and refuses some requests for a while (`rateLimited`).
//!
//! `CAIRNDB_PROTOCOL_CASES` (default 3) and `CAIRNDB_PROTOCOL_SEED` (default a fixed seed) set
//! the number of cases and the seed; a failing case prints its seed.

#![cfg(not(target_family = "wasm"))]

mod relay;

use std::cell::Cell;
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::Mutex;

use cairndb_core::{Database, Entry as CoreEntry, Location, Platform, Schema, TestPlatform, Value};
use cairndb_crypto::{Key, PrivateKeys, RandomSource, Seeds, make_grant};
use cairndb_sync::batch::{Link, OwnChain};
use cairndb_sync::device_list::{Body, DeviceId, Entry, Fingerprint, KeyBytes, Kind, device_id};
use cairndb_sync::protocol::{
    Action, Body as MessageBody, Connection, DatabaseSync, Event, Joining, Message, NewDatabase,
    State, Stored, SyncOptions, Unacknowledged,
};

use relay::{ORIGIN, Relay};

const SYNC_ID: [u8; 16] = [9; 16];
const KEYS: [&str; 5] = ["k1", "k2", "k3", "k4", "k5"];

/// `SplitMix64`, seeded: the same cases on every platform.
pub struct Random(Cell<u64>);

impl Random {
    /// The next number.
    pub fn next(&self) -> u64 {
        self.0.set(self.0.get().wrapping_add(0x9e37_79b9_7f4a_7c15));
        let mut z = self.0.get();
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A number below `n`.
    pub fn below(&self, n: u64) -> u64 {
        self.next() % n
    }
}

impl RandomSource for Random {
    type Error = std::convert::Infallible;

    fn fill_random(&self, bytes: &mut [u8]) -> Result<(), Self::Error> {
        for chunk in bytes.chunks_mut(8) {
            chunk.copy_from_slice(&self.next().to_le_bytes()[..chunk.len()]);
        }
        Ok(())
    }
}

/// A test platform that gives a new database the device id the device's keys derive
/// (`spec/storage.md` section 4.5): the core has no other way to take one yet.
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

    fn remove_file(&self, path: &Path) -> cairndb_core::Result<()> {
        self.inner.remove_file(path)
    }

    fn file_exists(&self, path: &Path) -> cairndb_core::Result<bool> {
        self.inner.file_exists(path)
    }
}

fn schema() -> Schema {
    Schema::from_json(&serde_json::json!({
        "version": 1,
        "collections": { "items": {
            "primaryKey": "id",
            "fields": {
                "id": { "type": "string" },
                "name": { "type": "string" },
                "price": { "type": "number", "conflicts": "lastWins" },
                "stock": { "type": "counter" }
            }
        } }
    }))
    .expect("the schema is valid")
}

fn open(seed: u64, id: Option<DeviceId>) -> Database {
    let platform = WithDeviceId {
        inner: TestPlatform::new(1_000, seed),
        id: Mutex::new(id),
    };
    let db =
        Database::open(Location::Memory, "test", &[schema()], Box::new(platform)).expect("opens");
    if let Some(id) = id {
        assert_eq!(
            db.device_id(),
            id,
            "the database took the derived device id"
        );
    }
    db
}

/// What a device stored of the machine's actions, to resume after a restart.
#[derive(Default)]
struct Record {
    entries: Vec<Vec<u8>>,
    grants: Vec<Vec<u8>>,
    batches: BTreeMap<(DeviceId, u64), Link>,
    chains: BTreeMap<DeviceId, OwnChain>,
    unacknowledged: BTreeMap<(DeviceId, u64), Unacknowledged>,
    created: bool,
    outbox: (Vec<Vec<u8>>, Vec<Vec<u8>>),
}

impl Record {
    fn keep(&mut self, action: &Action) {
        match action {
            Action::StoreEntry { entry, .. } => self.entries.push(entry.clone()),
            Action::StoreGrant { grant, .. } => self.grants.push(grant.clone()),
            Action::StoreBatch {
                device_id,
                number,
                link,
                ..
            } => {
                self.batches.insert((*device_id, *number), *link);
            }
            Action::RecordOwnBatch {
                chain,
                object,
                transactions,
                ..
            } => {
                self.chains.insert(chain.device_id, *chain);
                let batch = Unacknowledged {
                    object: object.clone(),
                    transactions: *transactions,
                };
                self.unacknowledged
                    .insert((chain.device_id, chain.number), batch);
            }
            Action::Acknowledged {
                device_id, number, ..
            } => {
                self.unacknowledged.remove(&(*device_id, *number));
            }
            Action::Created { .. } => self.created = true,
            Action::Outbox {
                entries, grants, ..
            } => self.outbox = (entries.clone(), grants.clone()),
            _ => {}
        }
    }
}

/// One device: its database, its state machine, and its side of the connection.
struct Device {
    name: char,
    seeds: Seeds,
    identity: Fingerprint,
    options: SyncOptions,
    record: Record,
    db: Database,
    machine: Connection,
    /// The last own write number handed to the machine.
    handed_to: u64,
    /// The connection: `None` closed, `Some(false)` being opened, `Some(true)` open.
    link: Option<bool>,
    /// Messages on their way to the relay, and from it, in order.
    up: VecDeque<Vec<u8>>,
    down: VecDeque<Vec<u8>>,
    /// Whether the device may write: it joined, or created the database.
    writes: bool,
    quarantined: usize,
}

struct World<'a> {
    random: &'a Random,
    devices: Vec<Device>,
    relay: Relay,
    now: u64,
    healed: bool,
}

impl World<'_> {
    /// Gives `event` to device `at` and carries out every action it returns, and those of
    /// the events they lead to.
    fn handle(&mut self, at: usize, event: Event<'_>) {
        let actions = self.devices[at]
            .machine
            .handle(event, self.now, self.random)
            .unwrap();
        let mut queue: VecDeque<Action> = actions.into();
        while let Some(action) = queue.pop_front() {
            let device = &mut self.devices[at];
            device.record.keep(&action);
            match action {
                Action::Connect => device.link = Some(false),
                Action::Close => {
                    device.link = None;
                    device.up.clear();
                    device.down.clear();
                    self.relay.disconnect(at);
                }
                Action::Send(bytes) => {
                    if device.link == Some(true) {
                        device.up.push_back(bytes);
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
                    let report = device.db.apply(&entries).unwrap();
                    assert_eq!(report.refused, [], "device {}", device.name);
                    let event = Event::Applied {
                        sync_id,
                        version_vector: device.db.version_vector().unwrap(),
                        refused: Vec::new(),
                    };
                    let more = device.machine.handle(event, self.now, self.random).unwrap();
                    queue.extend(more);
                }
                Action::Quarantine { transactions, .. } => {
                    device.quarantined += transactions.len();
                }
                _ => {}
            }
        }
    }

    /// Hands device `at`'s new own transactions to its machine.
    fn hand_own(&mut self, at: usize) {
        let device = &mut self.devices[at];
        let own = device.db.device_id();
        let vector: BTreeMap<DeviceId, u64> = device
            .db
            .version_vector()
            .unwrap()
            .into_keys()
            .map(|id| {
                (
                    id,
                    if id == own {
                        device.handed_to
                    } else {
                        u64::MAX
                    },
                )
            })
            .chain([(own, device.handed_to)])
            .collect();
        let transactions: Vec<Vec<u8>> = device
            .db
            .entries_since(&vector)
            .unwrap()
            .into_iter()
            .map(CoreEntry::into_bytes)
            .collect();
        if transactions.is_empty() {
            return;
        }
        device.handed_to = device.db.version_vector().unwrap()[&own];
        self.handle(
            at,
            Event::Transactions {
                sync_id: SYNC_ID,
                transactions,
            },
        );
    }

    /// Device `at` restarts: the connection drops, and the machine is built again from what
    /// the device stored; own transactions not sealed are handed again.
    fn restart(&mut self, at: usize) {
        let device = &mut self.devices[at];
        device.link = None;
        device.up.clear();
        device.down.clear();
        self.relay.disconnect(at);
        let own = device.db.device_id();
        let record = std::mem::take(&mut device.record);
        let stored = Stored {
            sync_id: SYNC_ID,
            identity: device.identity,
            device: keys(&device.seeds),
            device_ids: vec![own],
            entries: record.entries.clone(),
            grants: record.grants.clone(),
            batches: record
                .batches
                .iter()
                .map(|(&(id, number), &link)| (id, number, link))
                .collect(),
            version_vector: device.db.version_vector().unwrap(),
            chains: record.chains.values().copied().collect(),
            unacknowledged: record.unacknowledged.values().cloned().collect(),
            created: record.created || device.name != 'A',
            admission: None,
            target: (!device.writes).then(BTreeMap::new),
            outbox_entries: record.outbox.0.clone(),
            outbox_grants: record.outbox.1.clone(),
        };
        let sync = DatabaseSync::resume(stored, device.options).unwrap();
        device.handed_to = record.chains.get(&own).map_or(0, |chain| chain.last_write);
        device.record = record;
        device.machine = Connection::new(ORIGIN, device.options).unwrap();
        device.machine.add(sync);
        self.handle(at, Event::Start);
        self.hand_own(at);
    }

    /// One random step.
    fn step(&mut self) {
        let at = usize::try_from(self.random.below(3)).unwrap();
        match self.random.below(13) {
            12 if !self.healed => {
                if self.random.below(3) == 0 {
                    self.restart(at);
                } else if self.devices[at].link == Some(true) {
                    // The relay's ids start at 1 too: they may be the device's.
                    let id = u32::try_from(1 + self.random.below(4)).unwrap();
                    let ping = Message::new(id, MessageBody::Ping).encode();
                    self.devices[at].down.push_back(ping);
                }
            }
            0..=2 => {
                if self.devices[at].writes && !self.healed {
                    random_write(self.random, &mut self.devices[at].db);
                    self.hand_own(at);
                }
            }
            3..=5 => {
                if let Some(bytes) = self.devices[at].up.pop_front() {
                    for (to, reply) in self.relay.receive(at, &bytes, self.random) {
                        self.devices[to].down.push_back(reply);
                    }
                }
            }
            6..=8 => {
                if let Some(bytes) = self.devices[at].down.pop_front() {
                    self.handle(at, Event::Received(&bytes));
                }
            }
            9 => {
                self.now += self.random.below(5_000);
                self.timers();
            }
            10 => {
                if self.devices[at].link == Some(false) {
                    if self.healed || self.random.below(4) > 0 {
                        self.devices[at].link = Some(true);
                        for (to, message) in self.relay.connect(at, self.random) {
                            self.devices[to].down.push_back(message);
                        }
                        self.handle(at, Event::Connected);
                    } else {
                        self.devices[at].link = None;
                        self.handle(at, Event::Closed);
                    }
                }
            }
            _ => {
                if !self.healed && self.devices[at].link == Some(true) && self.random.below(3) == 0
                {
                    let device = &mut self.devices[at];
                    device.link = None;
                    device.up.clear();
                    device.down.clear();
                    self.relay.disconnect(at);
                    self.handle(at, Event::Closed);
                }
            }
        }
        for at in 0..self.devices.len() {
            let joined = self.devices[at]
                .machine
                .status(&SYNC_ID)
                .is_some_and(|s| !matches!(s.state, State::Joining | State::Stopped | State::Off));
            self.devices[at].writes |= joined;
        }
    }

    fn timers(&mut self) {
        for at in 0..self.devices.len() {
            if self.devices[at]
                .machine
                .wakes_at()
                .is_some_and(|t| t <= self.now)
            {
                self.handle(at, Event::Timer);
            }
        }
    }

    /// The network heals: every device ends its window and everything is delivered, until
    /// nothing is left to do.
    fn settle(&mut self) {
        // The network heals: every device ends its window and everything is delivered.
        self.healed = true;
        for at in 0..3 {
            self.handle(at, Event::Flush { sync_id: SYNC_ID });
        }
        let mut rounds = 0;
        while !self.settled() {
            rounds += 1;
            if rounds >= 4_000 {
                for d in &self.devices {
                    eprintln!(
                        "{}: link {:?}, {} up, {} down, {:?}, {:?}",
                        d.name,
                        d.link,
                        d.up.len(),
                        d.down.len(),
                        d.machine.state(),
                        d.machine.status(&SYNC_ID)
                    );
                }
                panic!("does not settle");
            }
            self.step();
            if rounds % 50 == 0 {
                self.now += 1_000;
                self.timers();
                for at in 0..3 {
                    self.handle(at, Event::SyncNow);
                    self.handle(at, Event::Flush { sync_id: SYNC_ID });
                }
            }
        }
    }

    /// Whether nothing is left to deliver, send or take in.
    fn settled(&self) -> bool {
        self.devices.iter().all(|d| {
            d.up.is_empty()
                && d.down.is_empty()
                && d.link == Some(true)
                && d.machine.status(&SYNC_ID).is_some_and(|s| {
                    s.state == State::UpToDate
                        && s.pending_up == 0
                        && s.pending_down == 0
                        && s.waiting_for.transactions == 0
                })
        })
    }
}

fn random_write(random: &Random, db: &mut Database) {
    let key = KEYS[usize::try_from(random.below(5)).unwrap()];
    let n = i64::try_from(random.below(100)).unwrap();
    let exists = db.get("items", key).unwrap().is_some();
    let choice = random.below(3);
    db.write(|tx| {
        if !exists {
            tx.insert(
                "items",
                &BTreeMap::from([
                    ("id".to_owned(), Value::from(key)),
                    ("name".to_owned(), Value::from(format!("n{n}"))),
                    ("price".to_owned(), Value::Integer(n)),
                ]),
            )?;
        } else if choice == 0 {
            let name = BTreeMap::from([("name".to_owned(), Value::from(format!("n{n}")))]);
            tx.update("items", key, &name)?;
        } else if choice == 1 {
            let price = BTreeMap::from([("price".to_owned(), Value::Integer(n))]);
            tx.update("items", key, &price)?;
        } else {
            tx.delete("items", key)?;
        }
        Ok(())
    })
    .expect("writes");
}

fn records(db: &Database) -> Vec<Option<cairndb_core::Record>> {
    KEYS.iter()
        .map(|key| db.get("items", key).unwrap())
        .collect()
}

fn keys(seeds: &Seeds) -> PrivateKeys {
    PrivateKeys::from_seeds(seeds)
}

/// `signer` adds `device` after `parent`, as pairing does, and grants it epoch 1's key.
fn add(
    random: &Random,
    signer: &PrivateKeys,
    device: &PrivateKeys,
    number: u64,
    parent: [u8; 32],
    key: &Key,
) -> (Vec<u8>, Vec<u8>) {
    let body = Body {
        sync_id: SYNC_ID,
        number,
        parents: vec![parent],
        signer: signer.public_keys().fingerprint(),
        kind: Kind::AddDevice {
            device_keys: KeyBytes::of(device.public_keys()),
        },
    };
    let entry = Entry::sign(body, signer, random).unwrap();
    let grant = make_grant(&SYNC_ID, 1, key, device.public_keys(), signer, random).unwrap();
    (entry.encode(), grant)
}

/// Device A creates the database and adds B and C, which join with empty databases.
fn setup(seed: u64, random: &Random) -> (Vec<Device>, Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let mut options = SyncOptions::default();
    options.batch_window = random.below(3) * 1_000;
    let identity = keys(&Seeds::generate(random).unwrap());
    let seeds = [(); 3].map(|()| Seeds::generate(random).unwrap());
    let device_keys = seeds.each_ref().map(keys);
    let epoch_key = Key::from_bytes([1; 32]);

    // A creates the database, then adds B and C and grants them epoch 1's key.
    let a_db = open(seed.wrapping_mul(7), None);
    let a_sync = DatabaseSync::create(
        NewDatabase {
            sync_id: SYNC_ID,
            identity: &identity,
            device: keys(&seeds[0]),
            device_ids: vec![a_db.device_id()],
            epoch_key: Key::from_bytes([1; 32]),
            admission: None,
        },
        options,
        random,
    )
    .unwrap();
    let create = *a_sync.device_list().state().heads().first().unwrap();
    let (add_b, grant_b) = add(
        random,
        &device_keys[0],
        &device_keys[1],
        2,
        create,
        &epoch_key,
    );
    let add_b_hash = Entry::decode(&add_b).unwrap().hash();
    let (add_c, grant_c) = add(
        random,
        &device_keys[0],
        &device_keys[2],
        3,
        add_b_hash,
        &epoch_key,
    );

    let mut a_sync = Some(a_sync);
    let mut a_db = Some(a_db);
    let mut devices = Vec::new();
    let mut seeds = Vec::from(seeds).into_iter();
    for (at, name) in ['A', 'B', 'C'].into_iter().enumerate() {
        let device_seeds = seeds.next().unwrap();
        let mut machine = Connection::new(ORIGIN, options).unwrap();
        let db = if at == 0 {
            machine.add(a_sync.take().unwrap());
            a_db.take().unwrap()
        } else {
            let fingerprint = device_keys[at].public_keys().fingerprint();
            let joining = Joining {
                sync_id: SYNC_ID,
                identity: identity.public_keys().fingerprint(),
                device: keys(&device_seeds),
                target: BTreeMap::new(),
            };
            machine.add(DatabaseSync::join(joining, options).unwrap());
            open(
                seed.wrapping_mul(7).wrapping_add(at as u64),
                Some(device_id(&SYNC_ID, &fingerprint)),
            )
        };
        devices.push(Device {
            name,
            seeds: device_seeds,
            identity: identity.public_keys().fingerprint(),
            options,
            record: Record::default(),
            db,
            machine,
            handed_to: 0,
            link: None,
            up: VecDeque::new(),
            down: VecDeque::new(),
            writes: at == 0,
            quarantined: 0,
        });
    }
    (devices, vec![add_b, add_c], vec![grant_b, grant_c])
}

fn run(seed: u64) {
    let random = Random(Cell::new(seed));
    let (devices, entries, grants) = setup(seed, &random);
    let mut world = World {
        random: &random,
        devices,
        relay: Relay::new(3),
        now: 10_000,
        healed: false,
    };
    world.handle(
        0,
        Event::AppendEntries {
            sync_id: SYNC_ID,
            entries,
            grants,
        },
    );
    for at in 0..3 {
        world.handle(at, Event::Start);
    }
    for _ in 0..300 + random.below(300) {
        world.step();
    }
    world.settle();
    let expected = records(&world.devices[0].db);
    for device in &world.devices {
        assert_eq!(records(&device.db), expected, "device {}", device.name);
        assert_eq!(device.quarantined, 0);
        let status = device.machine.status(&SYNC_ID).unwrap();
        assert_eq!(status.notices, [], "device {}", device.name);
        assert_eq!(status.error, None, "device {}", device.name);
        assert_eq!(status.devices.len(), 3);
    }
}

#[test]
fn devices_reach_the_same_records_through_a_relay() {
    let cases: u64 = std::env::var("CAIRNDB_PROTOCOL_CASES")
        .map_or(3, |cases| cases.parse().expect("a number of cases"));
    let seed: u64 = std::env::var("CAIRNDB_PROTOCOL_SEED")
        .map_or(0x5e55_1013, |seed| seed.parse().expect("a seed"));
    for case in 0..cases {
        let case_seed = seed.wrapping_add(case);
        let outcome = std::panic::catch_unwind(|| run(case_seed));
        assert!(
            outcome.is_ok(),
            "case with CAIRNDB_PROTOCOL_SEED={case_seed} and CAIRNDB_PROTOCOL_CASES=1 failed"
        );
    }
}
