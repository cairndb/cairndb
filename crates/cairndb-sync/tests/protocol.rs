//! Property test of the device's state machine (`spec/sync.md` sections 7 and 12.1) over real
//! databases, through the relay's own logic (`cairndb-relay`) over a store in memory.
//!
//! Device A creates a database and adds devices B and C; B and C join with empty databases.
//! All three write at random while connections open, fail and close, the relay and the devices
//! take turns at random, and time moves on. Each connection keeps its messages in order, as a
//! WebSocket does; what is reordered is how the devices' and the relay's turns interleave. Once
//! the network heals and everything is delivered, every device holds the same records.
//!
//! Devices also restart at random: the machine is built again from what the device stored of
//! its actions (`DatabaseSync::resume`). The relay pings with ids that may equal the device's
//! own, and refuses some requests for a while (`rateLimited`); it closes connections as the relay
//! does (a refused login, a removed device, a session expired, 90 seconds of silence).
//!
//! Further tests start from such a world and go on with a device's lifetime: a device removed
//! while its late work is on the relay (others set it aside), a removal and a leave that wait, a reset
//! with the recovery words, and a database copied to another machine that makes new
//! keys, and new devices that join by pairing (section 9). Reports go between the devices
//! throughout (8.1).
//!
//! `CAIRNDB_PROTOCOL_CASES` (default 3) and `CAIRNDB_PROTOCOL_SEED` (default a fixed seed) set
//! the number of cases and the seed; a failing case prints its seed.

#![cfg(not(target_family = "wasm"))]

mod relay_server;
mod slow_link;

use std::cell::Cell;
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::Mutex;

use cairndb_core::{Database, Entry as CoreEntry, Location, Platform, Schema, TestPlatform, Value};
use cairndb_crypto::{Key, PrivateKeys, RandomSource, Seeds, make_grant};
use cairndb_sync::batch::{Link, OwnChain};
use cairndb_sync::device_list::{Body, DeviceId, Entry, Fingerprint, KeyBytes, Kind, device_id};
use cairndb_sync::protocol::{
    Action, AskedChange, Body as MessageBody, ChangeKind, ChangeWait, CodeInput, CodeKind,
    Connection, DatabaseSync, Event, Joining, Message, NewDatabase, NewKeysReason, Notice,
    PairingCode, PairingId, PairingUpdate, SealingHeld, State, Stored, SyncOptions, SyncState,
    Unacknowledged,
};
use cairndb_sync::report::ReportHeader;

use relay_server::{ORIGIN, Relay};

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
#[derive(Clone, Default)]
struct Record {
    entries: Vec<Vec<u8>>,
    grants: Vec<Vec<u8>>,
    batches: BTreeMap<(DeviceId, u64), Link>,
    chains: BTreeMap<DeviceId, OwnChain>,
    /// Every own batch's chain, kept as `cairn_batches` keeps them, for a snapshot's frontier.
    own_batches: Vec<OwnChain>,
    unacknowledged: BTreeMap<(DeviceId, u64), Unacknowledged>,
    created: bool,
    outbox: (Vec<Vec<u8>>, Vec<Vec<u8>>),
    report_sequence: u64,
    reports: BTreeMap<Fingerprint, Vec<u8>>,
    new_keys_needed: Option<NewKeysReason>,
    earlier_keys: Vec<(Fingerprint, u64)>,
    /// The old keys' seeds while a change of keys waits (`Stored::previous_device`).
    previous: Option<[[u8; 32]; 3]>,
    /// The change of devices asked for (`SyncState::change`).
    change: Option<AskedChange>,
    notices: Vec<Notice>,
    sealing_held: Option<SealingHeld>,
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
                sent,
                ..
            } => {
                self.chains.insert(chain.device_id, *chain);
                self.own_batches.push(*chain);
                let batch = Unacknowledged {
                    object: object.clone(),
                    transactions: *transactions,
                    before: None,
                    sent: *sent,
                };
                self.unacknowledged
                    .insert((chain.device_id, chain.number), batch);
            }
            Action::Acknowledged {
                device_id, number, ..
            } => {
                self.unacknowledged.remove(&(*device_id, *number));
            }
            Action::OwnBatchesSent { batches, sent, .. } => {
                for slot in batches {
                    self.unacknowledged.get_mut(slot).unwrap().sent = *sent;
                }
            }
            Action::Created { .. } => self.created = true,
            Action::Outbox {
                entries, grants, ..
            } => self.outbox = (entries.clone(), grants.clone()),
            Action::ReportSequence { sequence, .. } => self.report_sequence = *sequence,
            Action::StoreReport { report, .. } => {
                let header = ReportHeader::read(report).unwrap();
                self.reports.insert(header.fingerprint, report.clone());
            }
            Action::OwnBatchesDropped {
                device_id,
                from,
                chain,
                ..
            } => {
                self.unacknowledged
                    .retain(|(id, number), _| !(id == device_id && number >= from));
                self.chains.insert(*device_id, *chain);
                self.own_batches
                    .retain(|kept| !(kept.device_id == *device_id && kept.number >= *from));
            }
            Action::ForgetEntries { hashes, .. } => self.entries.retain(|bytes| {
                !hashes.contains(
                    &cairndb_sync::device_list::Entry::decode(bytes)
                        .unwrap()
                        .hash(),
                )
            }),
            Action::NewKeysNeeded { reason, .. } => self.new_keys_needed = Some(*reason),
            Action::SealingHeld { held, .. } => self.sealing_held.clone_from(held),
            Action::Change { change, .. } => self.change.clone_from(change),
            Action::KeepNotices { notices, .. } => self.notices.clone_from(notices),
            Action::ForgetPreviousKeys {
                fingerprint,
                sequence,
                ..
            } => {
                self.new_keys_needed = None;
                self.previous = None;
                self.earlier_keys.push((*fingerprint, *sequence));
            }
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
    /// Kept off the network by the test.
    offline: bool,
    /// The pairing updates the machine gave, in order.
    pairings: Vec<(PairingId, PairingUpdate)>,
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
        if matches!(event, Event::Start) {
            // What the core holds, as a binding says it once the database is open.
            let core = Event::CoreState {
                sync_id: SYNC_ID,
                version_vector: self.devices[at].db.version_vector().unwrap(),
                schema: 1,
                quarantined: u64::try_from(self.devices[at].quarantined).unwrap(),
                refused: Vec::new(),
                set_aside: BTreeMap::new(),
                copied: Vec::new(),
                brought: BTreeMap::new(),
            };
            let actions = self.devices[at]
                .machine
                .handle(core, self.now, self.random)
                .unwrap();
            self.carry(at, actions);
        }
        let actions = self.devices[at]
            .machine
            .handle(event, self.now, self.random)
            .unwrap();
        self.carry(at, actions);
    }

    /// Carries out device `at`'s actions, and those of the events they lead to.
    fn carry(&mut self, at: usize, actions: Vec<Action>) {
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
                    self.relay.disconnect(at, self.now);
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
                Action::Pairing { pairing, update } => device.pairings.push((pairing, update)),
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
        // A part at a time, as for a large first catch-up: never the whole log in memory. One
        // entry a part, so that every hand of more than one transaction takes several parts.
        // What was handed is recorded once the last part is.
        let handed_to = device.db.version_vector().unwrap().get(&own).copied();
        let max_bytes = 1;
        let mut after = None;
        let mut handed = false;
        loop {
            let page = self.devices[at]
                .db
                .entries_page(&vector, after, max_bytes)
                .unwrap();
            if !page.entries.is_empty() {
                handed = true;
                let transactions = page
                    .entries
                    .into_iter()
                    .map(CoreEntry::into_bytes)
                    .collect();
                self.handle(
                    at,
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
        if handed && let Some(handed_to) = handed_to {
            self.devices[at].handed_to = handed_to;
        }
    }

    /// Device `at` restarts: the connection drops, and the machine is built again from what
    /// the device stored; own transactions not sealed are handed again.
    fn restart(&mut self, at: usize) {
        let device = &mut self.devices[at];
        device.link = None;
        device.up.clear();
        device.down.clear();
        self.relay.disconnect(at, self.now);
        let own = device.db.device_id();
        let stored = stored(device);
        let record = std::mem::take(&mut device.record);
        let sync = DatabaseSync::resume(stored).unwrap();
        device.handed_to = record.chains.get(&own).map_or(0, |chain| chain.last_write);
        device.record = record;
        device.machine = Connection::new(ORIGIN, device.options).unwrap();
        device.machine.add(sync);
        self.handle(at, Event::Start);
        self.hand_own(at);
    }

    /// A message from the relay to device `at`; an empty one says the relay closed the
    /// connection.
    fn deliver(&mut self, at: usize, bytes: &[u8]) {
        if bytes.is_empty() {
            let device = &mut self.devices[at];
            device.link = None;
            device.up.clear();
            device.down.clear();
            self.handle(at, Event::Closed);
        } else {
            self.handle(at, Event::Received(bytes));
        }
    }

    /// Device `at` goes off the network, and stays off until `go_online`.
    fn go_offline(&mut self, at: usize) {
        let device = &mut self.devices[at];
        device.offline = true;
        if device.link.is_some() {
            device.link = None;
            device.up.clear();
            device.down.clear();
            self.relay.disconnect(at, self.now);
            self.handle(at, Event::Closed);
        }
    }

    fn go_online(&mut self, at: usize) {
        self.devices[at].offline = false;
        self.handle(at, Event::SyncNow);
    }

    /// One random step.
    fn step(&mut self) {
        let count = self.devices.len() as u64;
        let at = usize::try_from(self.random.below(count)).unwrap();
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
                    for (to, reply) in self.relay.receive(at, &bytes, self.now, self.random) {
                        self.devices[to].down.push_back(reply);
                    }
                }
            }
            6..=8 => {
                if let Some(bytes) = self.devices[at].down.pop_front() {
                    self.deliver(at, &bytes);
                }
            }
            9 => {
                self.now += self.random.below(5_000);
                self.timers();
            }
            10 => {
                if self.devices[at].link == Some(false) {
                    if !self.devices[at].offline && (self.healed || self.random.below(4) > 0) {
                        self.devices[at].link = Some(true);
                        for (to, message) in self.relay.connect(at, self.now, self.random) {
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
                    self.relay.disconnect(at, self.now);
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
        for (to, message) in self.relay.tick(self.now) {
            self.devices[to].down.push_back(message);
        }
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
        for at in 0..self.devices.len() {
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
            // Each device has a turn about once in as many steps as there are devices: with
            // more devices, the push to exchange again comes less often.
            if rounds % (50 * self.devices.len() / 3).max(50) == 0 {
                self.now += 1_000;
                self.timers();
                for at in 0..self.devices.len() {
                    self.handle(at, Event::SyncNow);
                    self.handle(at, Event::Flush { sync_id: SYNC_ID });
                }
            }
        }
    }

    /// Whether nothing is left to deliver, send or take in. Devices kept offline are left out,
    /// and a stopped device only needs its messages delivered.
    fn settled(&self) -> bool {
        self.devices.iter().filter(|d| !d.offline).all(|d| {
            let status = d.machine.status(&SYNC_ID).unwrap();
            let delivered = d.up.is_empty() && d.down.is_empty();
            let stopped = status.state == State::Stopped;
            delivered
                && (stopped
                    || d.link == Some(true)
                        && status.state == State::UpToDate
                        && status.pending_up == 0
                        && status.pending_down == 0
                        && status.waiting_for.transactions == 0)
        })
    }

    /// Lets a report interval pass and settles again, so every device that took in or sent
    /// batches reports, and the others read the reports.
    fn report(&mut self) {
        for _ in 0..2 {
            self.now += 61_000;
            self.timers();
            self.settle();
        }
    }

    /// Device `at` writes `n` times and hands the transactions to its machine.
    fn write(&mut self, at: usize, n: usize) {
        for _ in 0..n {
            random_write(self.random, &mut self.devices[at].db);
        }
        self.hand_own(at);
    }

    fn fingerprint(&self, at: usize) -> Fingerprint {
        keys(&self.devices[at].seeds).public_keys().fingerprint()
    }

    /// A new device named `name`, with keys of its own and an empty database, that syncs no
    /// database yet: it joins by pairing. Returns its place.
    fn new_device(&mut self, name: char, seed: u64) -> usize {
        let seeds = Seeds::generate(self.random).unwrap();
        let fingerprint = keys(&seeds).public_keys().fingerprint();
        let options = self.devices[0].options;
        let at = self.relay.add_device();
        assert_eq!(at, self.devices.len());
        self.devices.push(Device {
            name,
            seeds,
            identity: self.devices[0].identity,
            options,
            record: Record::default(),
            db: open(seed, Some(device_id(&SYNC_ID, &fingerprint))),
            machine: Connection::new(ORIGIN, options).unwrap(),
            handed_to: 0,
            link: None,
            up: VecDeque::new(),
            down: VecDeque::new(),
            writes: false,
            quarantined: 0,
            offline: false,
            pairings: Vec::new(),
        });
        at
    }

    /// Turns of the network in order until `done`: connections asked for open, every message
    /// is delivered, then a second passes.
    fn run_until(&mut self, done: impl Fn(&Self) -> bool) {
        for _ in 0..2_000 {
            if done(self) {
                return;
            }
            for at in 0..self.devices.len() {
                if self.devices[at].link == Some(false) && !self.devices[at].offline {
                    self.devices[at].link = Some(true);
                    for (to, message) in self.relay.connect(at, self.now, self.random) {
                        self.devices[to].down.push_back(message);
                    }
                    self.handle(at, Event::Connected);
                }
            }
            let mut moved = true;
            while moved {
                moved = false;
                for at in 0..self.devices.len() {
                    if let Some(bytes) = self.devices[at].up.pop_front() {
                        moved = true;
                        for (to, reply) in self.relay.receive(at, &bytes, self.now, self.random) {
                            self.devices[to].down.push_back(reply);
                        }
                    }
                    if let Some(bytes) = self.devices[at].down.pop_front() {
                        moved = true;
                        self.deliver(at, &bytes);
                    }
                }
            }
            self.now += 1_000;
            self.timers();
        }
        panic!("the network never reached what the test waits for");
    }

    /// Device `existing` makes a code of `kind`, and device `new` reads it; both apps show what
    /// the person compares, and confirm. The new device joins.
    fn pair(&mut self, existing: usize, new: usize, kind: CodeKind) {
        let random = self.random;
        let (on_existing, code, actions) = self.devices[existing]
            .machine
            .start_pairing(&SYNC_ID, kind, self.now, random)
            .unwrap();
        self.carry(existing, actions);
        let input = match &code {
            PairingCode::Scanned(bytes) => CodeInput::Scanned(bytes),
            PairingCode::Typed(text) => CodeInput::Typed(text),
        };
        let device = keys(&self.devices[new].seeds);
        let (on_new, fingerprint, actions) = self.devices[new]
            .machine
            .pair_with_code(input, device, self.now, random)
            .unwrap();
        self.carry(new, actions);
        assert_eq!(fingerprint, self.fingerprint(new));
        self.handle(new, Event::Start);

        let asked = |world: &Self| update(world, existing, on_existing).cloned();
        self.run_until(|world| asked(world).is_some());
        let Some(PairingUpdate::AsksToJoin {
            fingerprint: shown,
            comparison,
        }) = asked(self)
        else {
            panic!("a device asks to join");
        };
        // The person sees the same fingerprint on both screens.
        assert_eq!(shown, fingerprint);
        if kind == CodeKind::Typed {
            let compare = |world: &Self| update(world, new, on_new).cloned();
            self.run_until(|world| compare(world).is_some());
            let Some(PairingUpdate::Compare { comparison: on_n }) = compare(self) else {
                panic!("the new device shows the comparison code");
            };
            assert_eq!(comparison, Some(on_n));
        } else {
            assert_eq!(comparison, None);
        }
        let actions = self.devices[existing]
            .machine
            .confirm_pairing(on_existing, self.now, random)
            .unwrap();
        self.carry(existing, actions);
        if kind == CodeKind::Typed {
            let actions = self.devices[new]
                .machine
                .confirm_pairing(on_new, self.now, random)
                .unwrap();
            self.carry(new, actions);
        }
        self.run_until(|world| {
            matches!(
                update(world, existing, on_existing),
                Some(PairingUpdate::Added { .. })
            ) && matches!(
                update(world, new, on_new),
                Some(PairingUpdate::Joining { .. })
            )
        });
        let Some(PairingUpdate::Joining {
            sync_id, identity, ..
        }) = update(self, new, on_new)
        else {
            unreachable!("waited for above");
        };
        assert_eq!(
            (*sync_id, *identity),
            (SYNC_ID, self.devices[existing].identity)
        );
        let held = Event::CoreState {
            sync_id: SYNC_ID,
            version_vector: self.devices[new].db.version_vector().unwrap(),
            schema: 1,
            quarantined: 0,
            refused: Vec::new(),
            set_aside: BTreeMap::new(),
            copied: Vec::new(),
            brought: BTreeMap::new(),
        };
        self.handle(new, held);
    }
}

/// The last update of pairing `pairing` on device `at`.
fn update<'w>(world: &'w World<'_>, at: usize, pairing: PairingId) -> Option<&'w PairingUpdate> {
    world.devices[at]
        .pairings
        .iter()
        .rev()
        .find(|(id, _)| *id == pairing)
        .map(|(_, update)| update)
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

/// What `device` stored, as [`DatabaseSync::resume`] takes it.
fn stored(device: &Device) -> Stored {
    let record = &device.record;
    Stored {
        sync_id: SYNC_ID,
        identity: device.identity,
        device: keys(&device.seeds),
        device_ids: vec![device.db.device_id()],
        entries: record.entries.clone(),
        grants: record.grants.clone(),
        batches: record
            .batches
            .iter()
            .map(|(&(id, number), &link)| (id, number, link))
            .collect(),
        version_vector: device.db.version_vector().unwrap(),
        chains: record
            .own_batches
            .iter()
            .chain(record.chains.values())
            .copied()
            .collect(),
        unacknowledged: record.unacknowledged.values().cloned().collect(),
        // Kept as the `syncState` row of `spec/storage.md` section 15.1, and read back.
        state: kept(&SyncState {
            created: record.created || device.name != 'A',
            target: (!device.writes).then(BTreeMap::new),
            outbox_entries: record.outbox.0.clone(),
            outbox_grants: record.outbox.1.clone(),
            change: record.change.clone(),
            notices: record.notices.clone(),
            new_keys_needed: record.new_keys_needed,
            earlier_keys: record.earlier_keys.clone(),
            sealing_held: record.sealing_held.clone(),
            ..SyncState::default()
        }),
        report_sequence: record.report_sequence,
        reports: record.reports.values().cloned().collect(),
        previous_device: record.previous.as_ref().map(|bytes| keys(&seeds_of(bytes))),
        excluded: std::collections::BTreeSet::new(),
        snapshots: Vec::new(),
    }
}

/// `state` as the caller keeps it and reads it back: its encoding.
fn kept(state: &SyncState) -> SyncState {
    SyncState::decode(&state.encode()).unwrap()
}

fn records(db: &Database) -> Vec<Option<cairndb_core::Record>> {
    KEYS.iter()
        .map(|key| db.get("items", key).unwrap())
        .collect()
}

fn keys(seeds: &Seeds) -> PrivateKeys {
    PrivateKeys::from_seeds(seeds)
}

/// The bytes of `seeds`, to keep them in a record.
fn seed_bytes(seeds: &Seeds) -> [[u8; 32]; 3] {
    [
        *seeds.ed25519.as_bytes(),
        *seeds.mldsa65.as_bytes(),
        *seeds.xwing.as_bytes(),
    ]
}

fn seeds_of(bytes: &[[u8; 32]; 3]) -> Seeds {
    Seeds {
        ed25519: Key::from_bytes(bytes[0]),
        mldsa65: Key::from_bytes(bytes[1]),
        xwing: Key::from_bytes(bytes[2]),
    }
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
/// The devices, the entries adding B and C with their grants, and the identity's keys.
struct Setup {
    devices: Vec<Device>,
    entries: Vec<Vec<u8>>,
    grants: Vec<Vec<u8>>,
    identity: Seeds,
}

fn setup(seed: u64, random: &Random) -> Setup {
    let mut options = SyncOptions::default();
    options.batch_window = random.below(3) * 1_000;
    options.report_interval = 60_000;
    let identity_seeds = Seeds::generate(random).unwrap();
    let identity = keys(&identity_seeds);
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
                added_by: None,
                added_before: None,
            };
            machine.add(DatabaseSync::join(joining));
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
            offline: false,
            pairings: Vec::new(),
        });
    }
    Setup {
        devices,
        entries: vec![add_b, add_c],
        grants: vec![grant_b, grant_c],
        identity: identity_seeds,
    }
}

/// A world where A created the database and B and C joined, after random steps and settling.
fn world(seed: u64, random: &Random) -> (World<'_>, Seeds) {
    world_on(seed, random, Relay::new(3))
}

/// As [`world`], on `relay`.
fn world_on(seed: u64, random: &Random, relay: Relay) -> (World<'_>, Seeds) {
    let Setup {
        devices,
        entries,
        grants,
        identity,
    } = setup(seed, random);
    let mut world = World {
        random,
        devices,
        relay,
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
    (world, identity)
}

/// Every device but those in `except` holds the same records as device `like`.
fn assert_same_records(world: &World<'_>, like: usize, except: &[usize]) {
    let expected = records(&world.devices[like].db);
    for (at, device) in world.devices.iter().enumerate() {
        if !except.contains(&at) {
            assert_eq!(records(&device.db), expected, "device {}", device.name);
        }
    }
}

fn run(seed: u64) {
    let random = Random(Cell::new(seed));
    let (mut world, _) = world(seed, &random);
    // Each device writes once more, so each has reports to make.
    for at in 0..3 {
        world.write(at, 1);
    }
    world.settle();
    world.report();
    assert_same_records(&world, 0, &[]);
    for (at, device) in world.devices.iter().enumerate() {
        assert_eq!(device.quarantined, 0);
        let status = device.machine.status(&SYNC_ID).unwrap();
        assert_eq!(status.notices, [], "device {}", device.name);
        assert_eq!(status.error, None, "device {}", device.name);
        assert_eq!(status.devices.len(), 3);
        for other in &status.devices {
            assert!(other.current);
            assert_eq!(
                other.report_time.is_some(),
                !other.this_device,
                "device {} read the others' reports",
                world.devices[at].name
            );
        }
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

/// Runs `case` for `CAIRNDB_PROTOCOL_CASES` seeds (default 2 here).
fn cases(case: fn(u64)) {
    let cases: u64 = std::env::var("CAIRNDB_PROTOCOL_CASES")
        .map_or(2, |cases| cases.parse().expect("a number of cases"));
    let seed: u64 = std::env::var("CAIRNDB_PROTOCOL_SEED")
        .map_or(0x11fe_c7c1, |seed| seed.parse().expect("a seed"));
    for n in 0..cases {
        let case_seed = seed.wrapping_add(n);
        let outcome = std::panic::catch_unwind(|| case(case_seed));
        assert!(
            outcome.is_ok(),
            "case with CAIRNDB_PROTOCOL_SEED={case_seed} and CAIRNDB_PROTOCOL_CASES=1 failed"
        );
    }
}

const A: usize = 0;
const B: usize = 1;
const C: usize = 2;

/// C's late work reaches the relay while A and B are away; A, still away, removes C and does not
/// wait for its batches (`anyway`, 7.7). A sends the removal, then B comes back. A and B set C's late work
/// aside and end with the same records; C, back online, learns it was removed and stops.
#[test]
fn a_removed_devices_late_work_is_set_aside() {
    cases(|seed| {
        let random = Random(Cell::new(seed));
        let (mut world, _) = world(seed, &random);
        world.go_offline(A);
        world.go_offline(B);
        world.write(C, 3);
        world.settle();

        let c = world.fingerprint(C);
        let actions = world.devices[A]
            .machine
            .remove_devices(&SYNC_ID, &[c], true, world.now, &random)
            .unwrap();
        world.carry(A, actions);
        // A's removal reaches the relay before B comes back. (Had B taken C's late work in
        // first and written on top of it, B would have to set its own writes aside: the core
        // does not yet carry out `Action::Cutoff`, which takes held work in again.)
        world.go_offline(C);
        world.go_online(A);
        world.settle();
        world.go_online(B);
        world.settle();
        world.write(A, 2);
        world.write(B, 2);
        world.settle();
        world.report();

        assert_same_records(&world, A, &[C]);
        for at in [A, B] {
            let device = &world.devices[at];
            assert!(
                device.quarantined > 0,
                "device {} set C's work aside",
                device.name
            );
            let status = device.machine.status(&SYNC_ID).unwrap();
            let removed: Vec<_> = status.devices.iter().filter(|d| !d.current).collect();
            assert_eq!(removed.len(), 1);
            assert_eq!(removed[0].fingerprint, c);
            assert!(
                removed[0].removed_at.is_some(),
                "device {} has A's report of the removal",
                device.name
            );
            assert_eq!(status.error, None, "device {}", device.name);
        }

        world.go_online(C);
        world.settle();
        let status = world.devices[C].machine.status(&SYNC_ID).unwrap();
        assert_eq!(status.state, State::Stopped);
        assert!(status.notices.contains(&Notice::DeviceRemoved));
    });
}

/// The state of device `at`'s change of devices, as its app is shown it.
fn change(world: &World<'_>, at: usize) -> Option<(ChangeKind, ChangeWait)> {
    let status = world.devices[at].machine.status(&SYNC_ID).unwrap();
    status.change.map(|change| (change.kind, change.waits_for))
}

/// A, away, removes C, which goes on writing: until A is back and holds what the relay had of C
/// then, C stays current and the app is shown that the removal waits (7.7). A restart keeps it.
/// Nothing C wrote before is set aside.
#[test]
fn a_removal_waits_for_a_connection_and_the_devices_batches() {
    cases(|seed| {
        let random = Random(Cell::new(seed));
        let (mut world, _) = world(seed, &random);
        world.go_offline(A);
        let c = world.fingerprint(C);
        let actions = world.devices[A]
            .machine
            .remove_devices(&SYNC_ID, &[c], false, world.now, &random)
            .unwrap();
        world.carry(A, actions);
        world.write(C, 3);
        world.write(A, 1);
        world.settle();
        let waiting = Some((ChangeKind::Remove, ChangeWait::Connection));
        assert_eq!(change(&world, A), waiting);
        if seed % 2 == 1 {
            world.restart(A);
            assert_eq!(change(&world, A), waiting);
        }
        let status = world.devices[A].machine.status(&SYNC_ID).unwrap();
        assert!(status.devices.iter().all(|d| d.current));
        assert_eq!(status.pending_up, 1, "nothing is sealed meanwhile");
        assert_eq!(world.devices[A].record.outbox.0.len(), 0);

        world.go_online(A);
        world.settle();
        world.write(B, 1);
        world.settle();
        assert_eq!(change(&world, A), None);
        for at in [A, B] {
            assert_eq!(world.devices[at].quarantined, 0);
        }
        let status = world.devices[C].machine.status(&SYNC_ID).unwrap();
        assert_eq!(status.state, State::Stopped);
        assert_same_records(&world, A, &[C]);
    });
}

/// B resets with the recovery words and keeps A (7.8): C is removed, and A and B go on writing
/// to the same records. A restart before the reset is made keeps it asked for, and asks for the
/// words again; B goes on syncing meanwhile.
#[test]
fn a_reset_removes_the_devices_it_does_not_keep() {
    cases(|seed| {
        let random = Random(Cell::new(seed));
        let (mut world, identity) = world_on(seed, &random, Relay::new(3));
        let (a, b) = (world.fingerprint(A), world.fingerprint(B));
        let restarts = seed % 2 == 1;
        world.go_offline(B);
        let actions = world.devices[B]
            .machine
            .reset(&SYNC_ID, keys(&identity), &[a], false, world.now, &random)
            .unwrap();
        world.carry(B, actions);
        assert_eq!(world.devices[B].record.outbox.0.len(), 0);
        if restarts {
            world.restart(B);
            let words = Some((ChangeKind::Reset, ChangeWait::Words));
            assert_eq!(change(&world, B), words);
            world.go_online(B);
            for _ in 0..300 {
                world.step();
            }
            assert_eq!(change(&world, B), words);
            assert_eq!(world.devices[B].record.outbox.0.len(), 0);
            let actions = world.devices[B]
                .machine
                .send_reset(&SYNC_ID, keys(&identity), world.now, &random)
                .unwrap();
            world.carry(B, actions);
        } else {
            world.go_online(B);
        }
        world.settle();
        world.write(A, 2);
        world.write(B, 2);
        world.settle();
        world.report();

        assert_same_records(&world, A, &[C]);
        for at in [A, B] {
            let status = world.devices[at].machine.status(&SYNC_ID).unwrap();
            let current: Vec<_> = status
                .devices
                .iter()
                .filter(|d| d.current)
                .map(|d| d.fingerprint)
                .collect();
            let mut expected = vec![a, b];
            expected.sort_unstable();
            assert_eq!(current, expected, "device {}", world.devices[at].name);
            assert_eq!((status.pending_up, status.change), (0, None));
        }
        let status = world.devices[C].machine.status(&SYNC_ID).unwrap();
        assert_eq!(status.state, State::Stopped);
    });
}

/// A removes B while B removes A: the relay takes one, and the other device learns it was
/// removed. Nothing is left pending, and a device is left to go on.
#[test]
fn of_two_devices_that_remove_each_other_one_stays() {
    cases(|seed| {
        let random = Random(Cell::new(seed));
        let (mut world, _) = world(seed, &random);
        for (at, other) in [(A, B), (B, A)] {
            let other = world.fingerprint(other);
            let actions = world.devices[at]
                .machine
                .remove_devices(&SYNC_ID, &[other], false, world.now, &random)
                .unwrap();
            world.carry(at, actions);
        }
        world.settle();
        world.write(C, 1);
        world.settle();
        let stopped: Vec<usize> = [A, B, C]
            .into_iter()
            .filter(|&at| {
                assert_eq!(change(&world, at), None);
                world.devices[at].machine.status(&SYNC_ID).unwrap().state == State::Stopped
            })
            .collect();
        assert_eq!(stopped.len(), 1, "{stopped:?}");
        assert_ne!(stopped, [C]);
        assert_same_records(&world, C, &stopped);
    });
}

/// C's database is copied to another machine, D, which starts from what C stored and makes new
/// keys (7.9): it adds itself with C's old keys, which C goes on using. All four write and end
/// with the same records.
#[test]
fn a_copied_database_makes_new_keys() {
    cases(|seed| {
        let random = Random(Cell::new(seed));
        let (mut world, _) = world(seed, &random);
        let seeds = Seeds::generate(&random).unwrap();
        let new_id = device_id(&SYNC_ID, &keys(&seeds).public_keys().fingerprint());
        let mut db = open(seed ^ 0xd, Some(new_id));
        let log = world.devices[C].db.entries_since(&BTreeMap::new()).unwrap();
        db.apply(&log).unwrap();
        let options = world.devices[C].options;
        let mut machine = Connection::new(ORIGIN, options).unwrap();
        machine.add(DatabaseSync::resume(stored(&world.devices[C])).unwrap());
        let d = world.relay.add_device();
        world.devices.push(Device {
            name: 'D',
            identity: world.devices[C].identity,
            options,
            record: world.devices[C].record.clone(),
            db,
            machine,
            handed_to: 0,
            link: None,
            up: VecDeque::new(),
            down: VecDeque::new(),
            writes: true,
            quarantined: 0,
            offline: false,
            seeds,
            pairings: Vec::new(),
        });
        let new_keys = keys(&world.devices[d].seeds);
        let actions = world.devices[d]
            .machine
            .replace_keys(&SYNC_ID, new_keys, world.now, &random)
            .unwrap_or_else(|failed| panic!("{:?}", failed.error));
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, Action::Outbox { entries, .. } if entries.len() == 1)),
            "the entry adding the new keys waits to go"
        );
        world.carry(d, actions);
        // The caller keeps the old keys until `ForgetPreviousKeys`.
        world.devices[d].record.previous = Some(seed_bytes(&world.devices[C].seeds));
        world.handle(d, Event::Start);
        // In one case of two D restarts before it learns whether the relay stored the entry
        // adding its new keys.
        if seed % 2 == 1 {
            for _ in 0..random.below(200) {
                world.step();
            }
            world.restart(d);
        }
        world.settle();
        assert_eq!(world.devices[d].record.previous, None, "the old keys went");
        for at in [A, C, d] {
            world.write(at, 2);
        }
        world.settle();
        world.report();

        assert_same_records(&world, A, &[]);
        for device in &world.devices {
            let status = device.machine.status(&SYNC_ID).unwrap();
            assert_eq!(status.devices.len(), 4, "device {}", device.name);
            assert!(status.devices.iter().all(|d| d.current));
            assert_eq!(status.notices, [], "device {}", device.name);
            assert_eq!(status.error, None, "device {}", device.name);
        }
    });
}

/// The relay refuses entries that would leave the list with too many heads (6.7). A pairing and
/// the rotation after a device left make their entries again on the newest list and end well.
#[test]
fn a_pairing_and_a_rotation_go_on_when_the_list_has_many_heads() {
    cases(|seed| {
        let random = Random(Cell::new(seed));
        let (mut world, _) = world(seed, &random);
        let d = world.new_device('D', seed.wrapping_mul(7).wrapping_add(3));
        world.relay.many_heads = 2;
        world.pair(A, d, CodeKind::Scanned);
        world.settle();
        assert_eq!(world.relay.many_heads, 0);
        world.relay.many_heads = 2;
        let actions = world.devices[C]
            .machine
            .leave(&SYNC_ID, false, world.now, &random)
            .unwrap();
        world.carry(C, actions);
        world.settle();
        assert_eq!(world.relay.many_heads, 0);
        for at in [A, B, d] {
            world.write(at, 1);
        }
        world.settle();
        assert_same_records(&world, A, &[C]);
        for at in [A, B, d] {
            let status = world.devices[at].machine.status(&SYNC_ID).unwrap();
            assert_eq!(status.notices, [], "{at}");
            assert_eq!((status.error, status.pending_up), (None, 0), "{at}");
            assert_eq!(status.devices.iter().filter(|d| d.current).count(), 3);
        }
    });
}

/// C leaves by itself (7.7): its removal names no epoch, so the list needs a rotation, which
/// A or B adds (6.5). C stops once its entry is sent; A and B go on writing to the same records.
#[test]
fn a_device_that_leaves_by_itself_is_rotated_away() {
    cases(|seed| {
        let random = Random(Cell::new(seed));
        let (mut world, _) = world(seed, &random);
        let c = world.fingerprint(C);
        let actions = world.devices[C]
            .machine
            .leave(&SYNC_ID, false, world.now, &random)
            .unwrap();
        world.carry(C, actions);
        world.settle();
        world.write(A, 2);
        world.write(B, 2);
        world.settle();
        world.report();

        assert_same_records(&world, A, &[C]);
        for at in [A, B] {
            let device = &world.devices[at];
            let status = device.machine.status(&SYNC_ID).unwrap();
            assert_eq!(
                status.pending_up, 0,
                "device {} sealed after the rotation",
                device.name
            );
            assert!(
                status
                    .devices
                    .iter()
                    .any(|d| d.fingerprint == c && !d.current)
            );
            let list = device.machine.database(&SYNC_ID).unwrap().device_list();
            assert!(!list.state().needs_rotation());
            assert!(list.state().epoch().unwrap().number >= 2);
        }
        let status = world.devices[C].machine.status(&SYNC_ID).unwrap();
        assert_eq!(status.state, State::Stopped);
    });
}

/// C asks to leave while its own writes still wait to be sent, then restarts: the leave is kept
/// and made once they are acknowledged (7.7).
#[test]
fn a_leave_asked_before_a_restart_still_happens() {
    cases(|seed| {
        let random = Random(Cell::new(seed));
        let (mut world, _) = world(seed, &random);
        let c = world.fingerprint(C);
        world.go_offline(C);
        world.write(C, 2);
        let actions = world.devices[C]
            .machine
            .leave(&SYNC_ID, false, world.now, &random)
            .unwrap();
        world.carry(C, actions);
        let status = world.devices[C].machine.status(&SYNC_ID).unwrap();
        assert!(status.change.is_some() && status.pending_up > 0);
        world.restart(C);
        let waits = Some((ChangeKind::Leave, ChangeWait::Connection));
        assert_eq!(change(&world, C), waits);
        world.go_online(C);
        world.settle();
        world.write(A, 2);
        world.settle();
        world.report();

        let status = world.devices[C].machine.status(&SYNC_ID).unwrap();
        assert_eq!(status.state, State::Stopped);
        assert_eq!(status.change, None);
        assert_eq!(status.pending_up, 0, "its writes went before it left");
        assert_same_records(&world, A, &[C]);
        for at in [A, B] {
            let status = world.devices[at].machine.status(&SYNC_ID).unwrap();
            assert!(
                status
                    .devices
                    .iter()
                    .any(|d| d.fingerprint == c && !d.current)
            );
        }
    });
}

/// A removes B and C in one request (7.7): A goes on alone, under an epoch neither holds.
#[test]
fn several_devices_removed_at_once() {
    cases(|seed| {
        let random = Random(Cell::new(seed));
        let (mut world, _) = world(seed, &random);
        let (b, c) = (world.fingerprint(B), world.fingerprint(C));
        let actions = world.devices[A]
            .machine
            .remove_devices(&SYNC_ID, &[b, c], false, world.now, &random)
            .unwrap();
        world.carry(A, actions);
        world.settle();
        world.write(A, 2);
        world.settle();
        world.report();

        let status = world.devices[A].machine.status(&SYNC_ID).unwrap();
        let current: Vec<_> = status.devices.iter().filter(|d| d.current).collect();
        assert_eq!(current.len(), 1);
        assert!(current[0].this_device);
        assert_eq!(status.error, None);
        assert_eq!(status.pending_up, 0);
        assert_eq!(status.pending_entries, 0);
        let list = world.devices[A]
            .machine
            .database(&SYNC_ID)
            .unwrap()
            .device_list();
        assert!(list.state().epoch().unwrap().number >= 3);
        for at in [B, C] {
            let status = world.devices[at].machine.status(&SYNC_ID).unwrap();
            assert_eq!(status.state, State::Stopped);
            assert!(status.notices.contains(&Notice::DeviceRemoved));
        }
    });
}

/// B and C leave, one after the other, then A, the last device: with no other device to report,
/// A's leave waits until the app says to leave anyway (7.7).
#[test]
fn the_last_device_leaves_only_when_told_to() {
    cases(|seed| {
        let random = Random(Cell::new(seed));
        let (mut world, _) = world(seed, &random);
        let leave = |world: &mut World<'_>, at: usize, anyway| {
            let actions = world.devices[at]
                .machine
                .leave(&SYNC_ID, anyway, world.now, &random)
                .unwrap();
            world.carry(at, actions);
        };
        for at in [B, C] {
            leave(&mut world, at, false);
            world.settle();
        }
        leave(&mut world, A, false);
        for _ in 0..3_000 {
            world.step();
        }
        world.run_until(|world| {
            change(world, A) == Some((ChangeKind::Leave, ChangeWait::OtherDevice))
        });
        leave(&mut world, A, true);
        world.settle();
        for at in [A, B, C] {
            let status = world.devices[at].machine.status(&SYNC_ID).unwrap();
            assert_eq!((status.state, status.change), (State::Stopped, None));
        }
    });
}

/// D joins by pairing with A through a scanned code, and E with B through a typed one (section
/// 9). Both catch up with empty databases; then all five write and end with the same records,
/// each holding the others as current devices.
#[test]
fn new_devices_join_by_pairing() {
    cases(|seed| {
        let random = Random(Cell::new(seed));
        let (mut world, _) = world(seed, &random);
        let d = world.new_device('D', seed.wrapping_mul(7).wrapping_add(3));
        let e = world.new_device('E', seed.wrapping_mul(7).wrapping_add(4));
        world.pair(A, d, CodeKind::Scanned);
        world.pair(B, e, CodeKind::Typed);
        world.settle();
        assert_same_records(&world, A, &[]);
        for at in 0..world.devices.len() {
            world.write(at, 1);
        }
        world.settle();
        world.report();
        assert_same_records(&world, A, &[]);
        for device in &world.devices {
            let status = device.machine.status(&SYNC_ID).unwrap();
            assert_eq!(status.state, State::UpToDate, "device {}", device.name);
            assert_eq!(status.error, None, "device {}", device.name);
            assert_eq!(status.notices, [], "device {}", device.name);
            assert_eq!(status.devices.len(), 5, "device {}", device.name);
            assert!(status.devices.iter().all(|other| other.current));
        }
    });
}
