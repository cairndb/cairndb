//! The sync host (`cairndb::sync`) on real database files, through the relay's own logic
//! (`cairndb-relay`) over a store in memory: two and three devices create a database, join by
//! pairing, edit, remove a device, reset with the recovery words, and join from a snapshot.
//! Devices restart in the middle of each flow: the database file is closed and opened again,
//! and the host resumes from what it kept in the file and the key store.

#![cfg(not(target_family = "wasm"))]
#![allow(
    clippy::cast_possible_truncation,
    reason = "a handful of devices and steps"
)]

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use cairndb::encryption::{Key, KeyStore};
use cairndb::sync::{
    Blob, BlobAnswer, BlobRequest, CodeInput, CodeKind, HostUpdate, NewSync, Notice, PairingCode,
    PairingId, PairingUpdate, State, SyncHost, SyncMeta, SyncOptions, Transport,
};
use cairndb::{
    Database, Durability, ErrorKind, Location, OpenOptions, Platform, Schema, SystemPlatform, Value,
};
use cairndb_crypto::{OsRandom, PrivateKeys, Seeds};
use cairndb_relay::{
    BlobInfo, BlobMark, BlobUpload, DatabaseRecord, Deleted, MemoryStore, Output, Relay,
    RelayStore, Reports, SessionRecord, Settings, StoredEntry, StoredSnapshot,
};
use cairndb_sync::device_list::{DeviceId, Fingerprint, Hash, SyncId};
use cairndb_sync::protocol::{Body, ErrorCode, Message};
use cairndb_sync::report::ReportHeader;
use cairndb_sync::snapshot::SnapshotHeader;
use serde_json::json;
use std::convert::Infallible;

const ORIGIN: &str = "https://relay.example.org";
const KEYS: [&str; 5] = ["k1", "k2", "k3", "k4", "k5"];

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "cairndb-sync-host-{}-{tag}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A key store in memory, kept across a device's restarts. It can be made to fail.
#[derive(Default)]
struct MemoryKeys(Mutex<BTreeMap<Vec<u8>, [u8; 32]>>, Mutex<Option<usize>>);

impl MemoryKeys {
    /// The `put` after the next `puts` fails, once.
    fn fail_after(&self, puts: usize) {
        *self.1.lock().unwrap() = Some(puts);
    }
}

impl KeyStore for MemoryKeys {
    fn get(&self, identifier: &[u8]) -> cairndb::Result<Option<Key>> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .get(identifier)
            .map(|b| Key::from_bytes(*b)))
    }

    fn put(&self, identifier: &[u8], key: &Key) -> cairndb::Result<()> {
        let mut fail = self.1.lock().unwrap();
        match *fail {
            Some(0) => {
                *fail = None;
                return Err(cairndb::Error::new(
                    ErrorKind::Storage,
                    "the key store failed",
                ));
            }
            Some(n) => *fail = Some(n - 1),
            None => {}
        }
        drop(fail);
        self.0
            .lock()
            .unwrap()
            .insert(identifier.to_vec(), *key.as_bytes());
        Ok(())
    }

    fn remove(&self, identifier: &[u8]) -> cairndb::Result<()> {
        self.0.lock().unwrap().remove(identifier);
        Ok(())
    }
}

/// A key store that fails every call, for a step that must not use one.
struct Untouched;

impl KeyStore for Untouched {
    fn get(&self, _: &[u8]) -> cairndb::Result<Option<Key>> {
        Err(untouched())
    }

    fn put(&self, _: &[u8], _: &Key) -> cairndb::Result<()> {
        Err(untouched())
    }

    fn remove(&self, _: &[u8]) -> cairndb::Result<()> {
        Err(untouched())
    }
}

fn untouched() -> cairndb::Error {
    cairndb::Error::new(ErrorKind::Storage, "the key store was used")
}

/// A device's side of the network, as its transport leaves it.
#[derive(Default)]
struct Wire {
    /// The host asked to connect.
    connect: bool,
    /// The connection is open.
    open: bool,
    /// The host closed the connection.
    closed: bool,
    up: VecDeque<Vec<u8>>,
    blobs: VecDeque<BlobRequest>,
}

struct Pipe(Rc<RefCell<Wire>>);

impl Transport for Pipe {
    fn connect(&mut self) {
        self.0.borrow_mut().connect = true;
    }

    fn close(&mut self) {
        let mut wire = self.0.borrow_mut();
        wire.open = false;
        wire.closed = true;
        wire.up.clear();
    }

    fn send(&mut self, message: Vec<u8>) {
        let mut wire = self.0.borrow_mut();
        if wire.open {
            wire.up.push_back(message);
        }
    }

    fn blob(&mut self, request: BlobRequest) {
        self.0.borrow_mut().blobs.push_back(request);
    }
}

/// The relay's store in memory, which can act as if the relay had deleted the batches a
/// snapshot covers (8.4): the relay's logic answers `snapshotRequired` below them. The program
/// deletes them after a grace period of days; the logic only reads what was deleted.
struct Store {
    inner: MemoryStore,
    pruned: Pruned,
}

/// The highest batch number deleted per device id, once the test deletes some.
type Pruned = Rc<RefCell<Option<BTreeMap<DeviceId, u64>>>>;

macro_rules! pass {
    ($(fn $name:ident(&self $(, $arg:ident: $ty:ty)*) -> $out:ty;)*) => {
        $(fn $name(&self $(, $arg: $ty)*) -> Result<$out, Infallible> {
            self.inner.$name($($arg),*)
        })*
    };
}

macro_rules! pass_mut {
    ($(fn $name:ident(&mut self $(, $arg:ident: $ty:ty)*) -> $out:ty;)*) => {
        $(fn $name(&mut self $(, $arg: $ty)*) -> Result<$out, Infallible> {
            self.inner.$name($($arg),*)
        })*
    };
}

impl RelayStore for Store {
    type Error = Infallible;

    fn rollback(&mut self) {
        self.inner.rollback();
    }

    fn deleted(&self, sync_id: &SyncId) -> Result<BTreeMap<DeviceId, u64>, Infallible> {
        match &*self.pruned.borrow() {
            Some(deleted) => Ok(deleted.clone()),
            None => self.inner.deleted(sync_id),
        }
    }

    pass! {
        fn database(&self, sync_id: &SyncId) -> Option<DatabaseRecord>;
        fn databases_of(&self, identity: &Fingerprint) -> Vec<SyncId>;
        fn admitted(&self, admission: &Hash) -> u64;
        fn entries(&self, sync_id: &SyncId) -> Vec<StoredEntry>;
        fn grants(&self, sync_id: &SyncId, recipient: &Fingerprint) -> Vec<Vec<u8>>;
        fn batch(&self, sync_id: &SyncId, device_id: &DeviceId, number: u64) -> Option<Vec<u8>>;
        fn batches_from(&self, sync_id: &SyncId, device_id: &DeviceId, from: u64, count: usize) -> Vec<Vec<u8>>;
        fn batch_heads(&self, sync_id: &SyncId) -> BTreeMap<DeviceId, u64>;
        fn used(&self, sync_id: &SyncId) -> u64;
        fn reports(&self, sync_id: &SyncId) -> Reports;
        fn report_count(&self, sync_id: &SyncId) -> u64;
        fn snapshot(&self, sync_id: &SyncId) -> Option<Vec<u8>>;
        fn snapshots(&self, sync_id: &SyncId) -> Vec<StoredSnapshot>;
        fn blob(&self, sync_id: &SyncId, address: &Hash) -> Option<BlobInfo>;
        fn read_blob(&self, sync_id: &SyncId, address: &Hash, start: u64, length: usize) -> Vec<u8>;
        fn session(&self, token_hash: &Hash) -> Option<SessionRecord>;
        fn mailbox_created(&self, mailbox: &[u8; 16]) -> Option<u64>;
        fn mailbox_slot(&self, mailbox: &[u8; 16], slot: u64) -> Option<Vec<u8>>;
        fn last_sweep(&self) -> Option<u64>;
        fn sweep_at(&self, sync_id: &SyncId) -> Option<u64>;
        fn sweeps_due(&self, time: u64, count: usize) -> Vec<SyncId>;
        fn blob_marks(&self, sync_id: &SyncId) -> Vec<BlobMark>;
    }

    pass_mut! {
        fn begin(&mut self) -> ();
        fn commit(&mut self) -> ();
        fn put_database(&mut self, record: DatabaseRecord) -> ();
        fn put_entry(&mut self, sync_id: &SyncId, entry: StoredEntry) -> ();
        fn put_grant(&mut self, sync_id: &SyncId, recipient: &Fingerprint, grant: &[u8]) -> bool;
        fn put_batch(&mut self, sync_id: &SyncId, device_id: &DeviceId, number: u64, batch: &[u8]) -> ();
        fn put_report(&mut self, sync_id: &SyncId, device: &Fingerprint, sequence: u64, report: &[u8]) -> ();
        fn set_snapshot(&mut self, sync_id: &SyncId, header: Option<&[u8]>, now: u64) -> ();
        fn create_blob(&mut self, sync_id: &SyncId, address: &Hash, info: BlobInfo) -> ();
        fn append_blob(&mut self, sync_id: &SyncId, address: &Hash, bytes: &[u8], hash_state: &[u8], now: u64) -> ();
        fn delete_blob(&mut self, sync_id: &SyncId, address: &Hash) -> ();
        fn put_session(&mut self, token_hash: &Hash, session: SessionRecord) -> ();
        fn delete_sessions_until(&mut self, time: u64) -> ();
        fn put_mailbox_slot(&mut self, mailbox: &[u8; 16], slot: u64, body: &[u8], now: u64) -> ();
        fn delete_mailboxes_until(&mut self, time: u64) -> ();
        fn delete_batches_through(&mut self, sync_id: &SyncId, device_id: &DeviceId, number: u64, limit: usize) -> usize;
        fn delete_batches_above(&mut self, sync_id: &SyncId, device_id: &DeviceId, number: u64, limit: usize) -> usize;
        fn delete_snapshot(&mut self, sync_id: &SyncId, header: &[u8]) -> ();
        fn delete_unfinished_blobs_until(&mut self, time: u64, limit: usize) -> usize;
        fn set_last_sweep(&mut self, time: u64) -> ();
        fn set_sweep_at(&mut self, sync_id: &SyncId, at: Option<u64>) -> ();
        fn mark_blob(&mut self, sync_id: &SyncId, mark: BlobMark) -> ();
        fn unmark_blob(&mut self, sync_id: &SyncId, address: &Hash) -> ();
        fn unmark_device(&mut self, sync_id: &SyncId, device: &Fingerprint) -> ();
    }
}

fn schema() -> Schema {
    Schema::from_json(&json!({
        "version": 1,
        "collections": { "items": {
            "primaryKey": "id",
            "attachments": true,
            "fields": {
                "id": { "type": "string" },
                "name": { "type": "string" },
                "stock": { "type": "counter" }
            }
        } }
    }))
    .unwrap()
}

/// A platform that gives zeros for random bytes while its flag is set.
struct Zeros<P>(P, Arc<AtomicBool>);

impl<P: Platform> Platform for Zeros<P> {
    fn now(&self) -> i64 {
        self.0.now()
    }
    fn fill_random(&self, bytes: &mut [u8]) -> cairndb::Result<()> {
        if self.1.load(Ordering::Relaxed) {
            bytes.fill(0);
            Ok(())
        } else {
            self.0.fill_random(bytes)
        }
    }
    fn load_write_number(&self, device: &[u8; 16]) -> cairndb::Result<Option<u64>> {
        self.0.load_write_number(device)
    }
    fn store_write_number(&self, device: &[u8; 16], number: u64) -> cairndb::Result<()> {
        self.0.store_write_number(device, number)
    }
    fn compare_and_set_write_number(
        &self,
        device: &[u8; 16],
        expected: u64,
        number: u64,
    ) -> cairndb::Result<bool> {
        self.0
            .compare_and_set_write_number(device, expected, number)
    }
    fn remove_file(&self, path: &std::path::Path) -> cairndb::Result<()> {
        self.0.remove_file(path)
    }
    fn file_exists(&self, path: &std::path::Path) -> cairndb::Result<bool> {
        self.0.file_exists(path)
    }
}

/// The database in `dir`; with `zeros`, on a platform that gives zeros for random bytes once
/// it is open.
/// Opens the database in `dir`, whose platform keeps its records in `record`.
fn open(dir: &TempDir, record: &Path, zeros: bool) -> Database {
    let flag = Arc::new(AtomicBool::new(false));
    let platform = Zeros(SystemPlatform::new(record).unwrap(), flag.clone());
    let db = Database::open(
        Location::File(&dir.0.join("db.cairn")),
        "test",
        &[schema()],
        Box::new(platform),
    )
    .unwrap();
    flag.store(zeros, Ordering::Relaxed);
    db
}

/// One device: its folder, database, host, key store and side of the network.
struct Device {
    name: char,
    dir: TempDir,
    db: Option<Database>,
    host: Option<SyncHost>,
    keys: Arc<MemoryKeys>,
    wire: Rc<RefCell<Wire>>,
    /// Messages from the relay; an empty one says the relay closed the connection.
    down: VecDeque<Vec<u8>>,
    offline: bool,
    updates: Vec<HostUpdate>,
    /// Its platform gives zeros for random bytes.
    zeros: bool,
    /// Where its platform keeps the records outside the file.
    record: PathBuf,
}

impl Device {
    fn new(name: char, zeros: bool) -> Self {
        let dir = TempDir::new(&name.to_string());
        let record = dir.0.join("device");
        let db = open(&dir, &record, zeros);
        Self {
            zeros,
            record,
            name,
            dir,
            db: Some(db),
            host: None,
            keys: Arc::new(MemoryKeys::default()),
            wire: Rc::new(RefCell::new(Wire::default())),
            down: VecDeque::new(),
            offline: false,
            updates: Vec::new(),
        }
    }

    fn new_sync(&self, options: SyncOptions) -> NewSync<'static> {
        NewSync {
            origin: ORIGIN,
            options,
            key_store: self.keys.clone(),
            transport: Box::new(Pipe(self.wire.clone())),
            allow_plain_on_disk: true,
        }
    }

    fn db(&mut self) -> &mut Database {
        self.db.as_mut().unwrap()
    }

    fn status(&self) -> Option<cairndb::sync::Status> {
        self.host.as_ref()?.status()
    }

    fn records(&self) -> Vec<Option<cairndb::Record>> {
        let db = self.db.as_ref().unwrap();
        KEYS.iter()
            .map(|key| db.get("items", key).unwrap())
            .collect()
    }
}

struct World {
    relay: Relay<Store>,
    /// What the relay acts as if it deleted.
    pruned: Pruned,
    devices: Vec<Device>,
    options: SyncOptions,
    now: u64,
    /// The identity's seeds, as the recovery words give them.
    identity: Seeds,
    step: u64,
    /// Logins and reports each device sent, in order.
    signed: Vec<Signed>,
    /// How the relay's blob answers go wrong, for the hostile store tests.
    hostile: Hostile,
    /// Where each attachment upload's part started, in order.
    put_offsets: Vec<u64>,
    /// How many `HEAD`s a [`Hostile::PastEnd`] relay answered, and the size it gives.
    heads: u64,
    past_end_size: u64,
    /// How many parts a [`Hostile::PastEnd`] relay was sent.
    past_end_puts: u64,
    /// The blob a [`Hostile::RefuseOneHead`] relay refuses.
    refused: Option<[u8; 32]>,
    /// The size of the last attachment blob a part was uploaded of.
    last_put_size: u64,
}

/// How the relay's answers to attachment requests go wrong.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Hostile {
    /// They do not.
    #[default]
    No,
    /// A download's bytes have one bit changed.
    WrongBytes,
    /// A download says the blob is one byte longer.
    WrongSize,
    /// A download's second answer skips 1,000 bytes of the blob.
    MissingPart,
    /// A download's answer holds one byte more than asked.
    TooMany,
    /// Every attachment request fails, as a network that is down.
    Down,
    /// A `HEAD` says the relay holds more bytes than the blob's size; a part fails.
    PastEnd,
    /// Every `HEAD` of the first blob asked is refused.
    RefuseOneHead,
    /// Every part put is refused with `tooLarge`.
    TooLarge,
}

/// A login or a report a device sent, with the keys it was under.
#[derive(Debug)]
struct Signed {
    at: usize,
    /// A login's signer, or a report's fingerprint.
    fingerprint: Fingerprint,
    report: bool,
    /// The device's old keys while new ones waited, when it sent it.
    previous_keys: Option<Vec<u8>>,
}

/// Calls `$call` on device `$at`'s host with its database, and takes the host's updates.
macro_rules! host {
    ($world:expr, $at:expr, |$host:ident, $db:ident| $call:expr) => {{
        let device = &mut $world.devices[$at];
        let $host = device.host.as_mut().unwrap();
        let $db = device.db.as_mut().unwrap();
        let result = $call;
        device.updates.extend($host.take_updates());
        result
    }};
}

impl World {
    fn new(options: SyncOptions) -> Self {
        let pruned = Pruned::default();
        Self {
            pruned: pruned.clone(),
            relay: Relay::new(
                Settings::new(ORIGIN),
                Store {
                    inner: MemoryStore::new(),
                    pruned: pruned.clone(),
                },
            ),
            devices: Vec::new(),
            options,
            now: 1_000_000,
            identity: Seeds::generate(&OsRandom).unwrap(),
            step: 0,
            signed: Vec::new(),
            hostile: Hostile::No,
            put_offsets: Vec::new(),
            heads: 0,
            past_end_size: 0,
            past_end_puts: 0,
            refused: None,
            last_put_size: 0,
        }
    }

    /// Notes a login or a report device `at` sends.
    fn note_signed(&mut self, at: usize, bytes: &[u8]) {
        let Ok(message) = Message::decode(bytes) else {
            return;
        };
        let (fingerprint, report) = match message.body {
            Body::Login { signer, .. } => (signer, false),
            Body::PutReport { report, .. } => match ReportHeader::read(&report) {
                Ok(header) => (header.fingerprint, true),
                Err(_) => return,
            },
            _ => return,
        };
        let previous_keys = self.devices[at].db.as_ref().and_then(|db| {
            db.read_sync()
                .unwrap()
                .meta(SyncMeta::PreviousKeys)
                .map(<[u8]>::to_vec)
        });
        self.signed.push(Signed {
            at,
            fingerprint,
            report,
            previous_keys,
        });
    }

    /// A new device with an empty database. Returns its place.
    fn add(&mut self, name: char) -> usize {
        self.devices.push(Device::new(name, false));
        self.devices.len() - 1
    }

    /// A new device whose platform gives zeros for random bytes.
    fn add_zeros(&mut self, name: char) -> usize {
        self.devices.push(Device::new(name, true));
        self.devices.len() - 1
    }

    /// Device `from`'s database file is copied, while it is closed, to a new device `name`
    /// that shares its key store (one machine, one keychain) but not its record of write
    /// numbers. Both open their file and resume their host, not started. Returns the copy.
    fn copy(&mut self, from: usize, name: char) -> usize {
        self.copy_with(from, name, false)
    }

    /// As [`World::copy`], and the copy shares the record outside the file too: two copies on
    /// one machine, under one user.
    fn copy_sharing_record(&mut self, from: usize, name: char) -> usize {
        self.copy_with(from, name, true)
    }

    fn copy_with(&mut self, from: usize, name: char, share_record: bool) -> usize {
        let to = self.add(name);
        if share_record {
            self.devices[to].record = self.devices[from].record.clone();
        }
        self.relay.close(from as u64, self.now);
        for at in [from, to] {
            let device = &mut self.devices[at];
            device.host = None;
            *device.wire.borrow_mut() = Wire::default();
            device.down.clear();
            device.db.take().unwrap().close().unwrap();
        }
        copy_files(&self.devices[from].dir.0, &self.devices[to].dir.0);
        self.devices[to].keys = self.devices[from].keys.clone();
        let options = self.options;
        for at in [from, to] {
            let device = &mut self.devices[at];
            device.db = Some(open(&device.dir, &device.record, device.zeros));
            let transport = Box::new(Pipe(device.wire.clone()));
            let keys = device.keys.clone();
            let host = SyncHost::resume(device.db(), options, keys, transport, true).unwrap();
            device.host = Some(host.expect("the database synced before"));
        }
        to
    }

    /// Device `at` creates the database, with what it wrote before.
    fn create(&mut self, at: usize) {
        let options = self.options;
        let device = &mut self.devices[at];
        let new = device.new_sync(options);
        let identity = PrivateKeys::from_seeds(&self.identity);
        let host = SyncHost::create(device.db.as_mut().unwrap(), new, &identity, None).unwrap();
        device.host = Some(host);
        let now = self.now;
        host!(self, at, |h, db| h.start(db, now)).unwrap();
    }

    fn write(&mut self, at: usize, n: usize) {
        for i in 0..n {
            let _ = i;
            let key = KEYS[self.step as usize % KEYS.len()];
            let name = format!("{}{}", self.devices[at].name, self.step);
            let db = self.devices[at].db();
            let exists = db.get("items", key).unwrap().is_some();
            db.write(|tx| {
                if exists {
                    let change = BTreeMap::from([("name".to_owned(), Value::from(name.as_str()))]);
                    tx.update("items", key, &change)?;
                } else {
                    let record = BTreeMap::from([
                        ("id".to_owned(), Value::from(key)),
                        ("name".to_owned(), Value::from(name.as_str())),
                    ]);
                    tx.insert("items", &record)?;
                }
                Ok(())
            })
            .unwrap();
            self.step += 1;
        }
        let now = self.now;
        if self.devices[at].host.is_some() {
            host!(self, at, |h, db| h.local_writes(db, now)).unwrap();
        }
    }

    /// Device `at` restarts: its connection drops, its database file closes and opens again,
    /// and its host resumes from what it kept.
    fn restart(&mut self, at: usize) {
        let now = self.now;
        let options = self.options;
        self.relay.close(at as u64, now);
        let device = &mut self.devices[at];
        device.host = None;
        *device.wire.borrow_mut() = Wire::default();
        device.down.clear();
        device.db.take().unwrap().close().unwrap();
        device.db = Some(open(&device.dir, &device.record, device.zeros));
        let transport = Box::new(Pipe(device.wire.clone()));
        let keys = device.keys.clone();
        let host = SyncHost::resume(device.db(), options, keys, transport, true).unwrap();
        device.host = Some(host.expect("the database synced before"));
        host!(self, at, |h, db| h.start(db, now)).unwrap();
    }

    /// Device `at`'s database file, copied while it is closed (a backup); the device opens it
    /// again and resumes its host, not started.
    fn backup(&mut self, at: usize) -> TempDir {
        let backup = TempDir::new("backup");
        self.reopen(at, |dir| copy_files(dir, &backup.0));
        backup
    }

    /// As [`World::backup`], for a device whose host the test took: it is given back after.
    fn backup_closed(&mut self, at: usize, host: Option<SyncHost>) -> TempDir {
        self.devices[at].host = host;
        self.backup(at)
    }

    /// Device `at`'s database file is put back as `backup` held it, while it is closed; the
    /// device opens it and resumes its host, not started. The record outside the file stays.
    fn restore(&mut self, at: usize, backup: &TempDir) {
        self.reopen(at, |dir| copy_files(&backup.0, dir));
    }

    /// A new device `name` on device `like`'s machine: `backup` put back in another folder,
    /// with `like`'s key store and record outside the file. Its host resumes, not started.
    fn restore_beside(&mut self, like: usize, backup: &TempDir, name: char) -> usize {
        let to = self.add(name);
        self.devices[to].record = self.devices[like].record.clone();
        self.devices[to].keys = self.devices[like].keys.clone();
        let options = self.options;
        let device = &mut self.devices[to];
        device.db.take().unwrap().close().unwrap();
        copy_files(&backup.0, &device.dir.0);
        device.db = Some(open(&device.dir, &device.record, device.zeros));
        let transport = Box::new(Pipe(device.wire.clone()));
        let keys = device.keys.clone();
        let host = SyncHost::resume(device.db(), options, keys, transport, true).unwrap();
        device.host = Some(host.expect("the database synced before"));
        to
    }

    fn reopen(&mut self, at: usize, between: impl FnOnce(&PathBuf)) {
        let options = self.options;
        self.relay.close(at as u64, self.now);
        let device = &mut self.devices[at];
        device.host = None;
        *device.wire.borrow_mut() = Wire::default();
        device.down.clear();
        device.db.take().unwrap().close().unwrap();
        between(&device.dir.0);
        device.db = Some(open(&device.dir, &device.record, device.zeros));
        let transport = Box::new(Pipe(device.wire.clone()));
        let keys = device.keys.clone();
        let host = SyncHost::resume(device.db(), options, keys, transport, true).unwrap();
        device.host = Some(host.expect("the database synced before"));
    }

    fn deliver(&mut self, messages: Vec<Output>) {
        for output in messages {
            match output {
                Output::Send { to, message } => self.devices[to as usize].down.push_back(message),
                Output::Close { connection, .. } => {
                    self.devices[connection as usize].down.push_back(Vec::new());
                }
            }
        }
    }

    /// One turn of the network: connections asked for open, every message and blob request is
    /// carried, until nothing moves.
    fn turn(&mut self) {
        let now = self.now;
        for at in 0..self.devices.len() {
            let device = &mut self.devices[at];
            if device.host.is_none() {
                continue;
            }
            let mut wire = device.wire.borrow_mut();
            if wire.closed {
                wire.closed = false;
                drop(wire);
                self.relay.close(at as u64, now);
                continue;
            }
            if wire.connect && !device.offline {
                wire.connect = false;
                wire.open = true;
                drop(wire);
                let address = IpAddr::V4(Ipv4Addr::new(10, 0, 0, at as u8));
                let out = self
                    .relay
                    .connect(at as u64, address, None, now, &OsRandom)
                    .unwrap();
                self.deliver(out);
                host!(self, at, |h, db| h.connected(db, now)).unwrap();
            } else if wire.connect {
                wire.connect = false;
                drop(wire);
                host!(self, at, |h, db| h.closed(db, now)).unwrap();
            }
        }
        let mut moved = true;
        while moved {
            moved = false;
            for at in 0..self.devices.len() {
                if self.devices[at].host.is_none() {
                    continue;
                }
                let up = self.devices[at].wire.borrow_mut().up.pop_front();
                if let Some(bytes) = up {
                    moved = true;
                    self.note_signed(at, &bytes);
                    let out = self.relay.receive(at as u64, &bytes, now, &OsRandom);
                    self.deliver(out);
                }
                if let Some(bytes) = self.devices[at].down.pop_front() {
                    moved = true;
                    if bytes.is_empty() {
                        self.devices[at].wire.borrow_mut().open = false;
                        host!(self, at, |h, db| h.closed(db, now)).unwrap();
                    } else if self.devices[at].wire.borrow().open {
                        host!(self, at, |h, db| h.received(db, &bytes, now)).unwrap();
                    }
                }
                let blob = self.devices[at].wire.borrow_mut().blobs.pop_front();
                if let Some(request) = blob {
                    moved = true;
                    let id = request.id;
                    let answer = self.blob(request);
                    host!(self, at, |h, db| h.blob_answer(db, id, answer, now)).unwrap();
                }
            }
        }
    }

    /// A blob request, as the relay's program answers it over HTTP.
    fn blob(&mut self, request: BlobRequest) -> BlobAnswer {
        let BlobRequest {
            token,
            sync_id,
            address,
            blob,
            ..
        } = request;
        let now = self.now;
        match blob {
            Blob::Put { bytes, snapshot } => {
                let upload = BlobUpload {
                    offset: 0,
                    size: bytes.len() as u64,
                    bytes: &bytes,
                    snapshot,
                };
                match self
                    .relay
                    .put_blob(token.as_bytes(), None, &sync_id, &address, upload, now)
                {
                    Ok(_) => BlobAnswer::Done,
                    Err(_) => BlobAnswer::Failed,
                }
            }
            Blob::Get { size } => {
                let mut bytes = Vec::new();
                while (bytes.len() as u64) < size {
                    let range = (bytes.len() as u64, None);
                    match self.relay.get_blob(
                        token.as_bytes(),
                        None,
                        &sync_id,
                        &address,
                        range,
                        now,
                    ) {
                        Ok((part, _)) => bytes.extend(part),
                        Err(_) => return BlobAnswer::Failed,
                    }
                }
                BlobAnswer::Bytes(bytes)
            }
            Blob::Delete => {
                match self
                    .relay
                    .delete_blob(token.as_bytes(), None, &sync_id, &address, now)
                {
                    Ok(Deleted::Gone) => BlobAnswer::Done,
                    Ok(Deleted::Marked) => BlobAnswer::Marked,
                    Err(code) => BlobAnswer::Refused(code),
                }
            }
            attachment => self.attachment_blob(token.as_bytes(), sync_id, address, attachment),
        }
    }

    /// An attachment's blob request, as the relay's program answers it, gone wrong as
    /// [`World::hostile`] says.
    fn attachment_blob(
        &mut self,
        token: &[u8; 32],
        sync_id: SyncId,
        address: [u8; 32],
        blob: Blob,
    ) -> BlobAnswer {
        let now = self.now;
        match blob {
            _ if self.hostile == Hostile::Down => BlobAnswer::Failed,
            Blob::Head if self.hostile == Hostile::PastEnd && self.past_end_size > 0 => {
                self.heads += 1;
                let size = self.past_end_size;
                BlobAnswer::Length {
                    stored: size + 1,
                    size,
                }
            }
            Blob::Head
                if self.hostile == Hostile::RefuseOneHead
                    && *self.refused.get_or_insert(address) == address =>
            {
                BlobAnswer::Refused(ErrorCode::Internal)
            }
            Blob::Head => match self.relay.blob_length(token, None, &sync_id, &address, now) {
                Ok(Some((stored, size))) => BlobAnswer::Length { stored, size },
                Ok(None) => BlobAnswer::Refused(ErrorCode::BlobNotFound),
                Err(code) => BlobAnswer::Refused(code),
            },
            // The relay learns the stream's size from the first part, and fails it.
            Blob::PutPart { .. } if self.hostile == Hostile::TooLarge => {
                BlobAnswer::Refused(ErrorCode::TooLarge)
            }
            Blob::PutPart { size, .. } if self.hostile == Hostile::PastEnd => {
                self.past_end_puts += 1;
                self.past_end_size = size;
                BlobAnswer::Failed
            }
            Blob::PutPart {
                offset,
                size,
                bytes,
            } => {
                self.put_offsets.push(offset);
                self.last_put_size = size;
                let upload = BlobUpload {
                    offset,
                    size,
                    bytes: &bytes,
                    snapshot: false,
                };
                match self
                    .relay
                    .put_blob(token, None, &sync_id, &address, upload, now)
                {
                    Ok(stored) => BlobAnswer::Stored(stored),
                    Err(code) => BlobAnswer::Refused(code),
                }
            }
            Blob::GetPart { offset, length } => {
                let skip = if self.hostile == Hostile::MissingPart && offset == 1 << 20 {
                    1_000
                } else {
                    0
                };
                let range = (offset + skip, Some(offset + skip + length));
                match self
                    .relay
                    .get_blob(token, None, &sync_id, &address, range, now)
                {
                    Ok((mut bytes, mut size)) => {
                        match self.hostile {
                            Hostile::WrongBytes => bytes[0] ^= 1,
                            Hostile::WrongSize => size += 1,
                            Hostile::TooMany => bytes.push(0),
                            _ => {}
                        }
                        BlobAnswer::Part { bytes, size }
                    }
                    Err(code) => BlobAnswer::Refused(code),
                }
            }
            Blob::Put { .. } | Blob::Get { .. } | Blob::Delete => unreachable!("snapshot requests"),
        }
    }

    /// A second passes: the relay's timers, then each host whose time came.
    fn second(&mut self) {
        self.now += 1_000;
        let now = self.now;
        let out = self.relay.tick(now);
        self.deliver(out);
        for at in 0..self.devices.len() {
            let due = self.devices[at]
                .host
                .as_ref()
                .and_then(SyncHost::wakes_at)
                .is_some_and(|t| t <= now);
            if due {
                host!(self, at, |h, db| h.tick(db, now)).unwrap();
            }
        }
    }

    /// Turns of the network, a second apart, until `done`.
    fn run_until(&mut self, done: impl Fn(&Self) -> bool) {
        for _ in 0..3_000 {
            self.turn();
            if done(self) {
                return;
            }
            self.second();
        }
        for d in &self.devices {
            eprintln!("{}: {:?}", d.name, d.status());
        }
        panic!("the network never reached what the test waits for");
    }

    /// Every device online with a host sends what it holds, then fetches what the others sent:
    /// each ends up to date with nothing pending, or stopped.
    fn settle(&mut self) {
        let now = self.now;
        for at in 0..self.devices.len() {
            if self.devices[at].host.is_some() {
                host!(self, at, |h, db| h.flush(db, now)).unwrap();
            }
        }
        self.run_until(Self::quiet);
        let now = self.now;
        for at in 0..self.devices.len() {
            if self.devices[at].host.is_some() && !self.devices[at].offline {
                host!(self, at, |h, db| h.sync_now(db, now)).unwrap();
            }
        }
        self.run_until(Self::quiet);
    }

    fn quiet(&self) -> bool {
        self.devices
            .iter()
            .filter(|d| !d.offline && d.host.is_some())
            .all(|d| {
                let Some(status) = d.status() else {
                    return false;
                };
                status.state == State::Stopped
                    || status.state == State::UpToDate
                        && status.pending_up == 0
                        && status.pending_down == 0
                        && status.waiting_for.transactions == 0
                        && d.wire.borrow().up.is_empty()
                        && d.down.is_empty()
            })
    }

    /// Report intervals pass, so every device reports and reads the others' reports.
    fn report(&mut self) {
        for _ in 0..2 {
            for _ in 0..61 {
                self.second();
            }
            self.settle();
        }
    }

    /// Device `existing` makes a code, device `new` reads it, both confirm; `new` joins.
    fn pair(&mut self, existing: usize, new: usize, kind: CodeKind, restart_existing: bool) {
        let now = self.now;
        let options = self.options;
        {
            let device = &mut self.devices[new];
            let new_sync = device.new_sync(options);
            let host = SyncHost::for_pairing(device.db.as_mut().unwrap(), new_sync).unwrap();
            device.host = Some(host);
        }
        let (on_existing, code) =
            host!(self, existing, |h, db| h.start_pairing(db, kind, now)).unwrap();
        let (on_new, _) = host!(self, new, |h, db| {
            let input = match &code {
                PairingCode::Scanned(bytes) => CodeInput::Scanned(bytes),
                PairingCode::Typed(text) => CodeInput::Typed(text),
            };
            h.pair_with_code(db, input, now)
        })
        .unwrap();
        host!(self, new, |h, db| h.start(db, now)).unwrap();
        self.run_until(|w| asked(w, existing, on_existing));
        host!(self, existing, |h, db| h.confirm_pairing(
            db,
            on_existing,
            now
        ))
        .unwrap();
        if kind == CodeKind::Typed {
            self.run_until(|w| last(w, new, on_new).is_some());
            host!(self, new, |h, db| h.confirm_pairing(db, on_new, now)).unwrap();
        }
        self.run_until(|w| {
            matches!(last(w, new, on_new), Some(PairingUpdate::Joining { .. }))
                && matches!(
                    last(w, existing, on_existing),
                    Some(PairingUpdate::Added { .. })
                )
        });
        if restart_existing {
            self.restart(existing);
        }
    }
}

fn last(world: &World, at: usize, pairing: PairingId) -> Option<PairingUpdate> {
    world.devices[at]
        .updates
        .iter()
        .rev()
        .find_map(|u| match u {
            HostUpdate::Pairing { pairing: p, update } if *p == pairing => Some(update.clone()),
            _ => None,
        })
}

fn asked(world: &World, at: usize, pairing: PairingId) -> bool {
    matches!(
        last(world, at, pairing),
        Some(PairingUpdate::AsksToJoin { .. })
    )
}

/// Puts the database files of folder `from` in folder `to`, in place of the ones there.
fn copy_files(from: &PathBuf, to: &PathBuf) {
    let files = |dir: &PathBuf| {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                name.starts_with("db.cairn") && !name.ends_with("-lock")
            })
            .collect::<Vec<_>>()
    };
    for path in files(to) {
        std::fs::remove_file(path).unwrap();
    }
    for path in files(from) {
        std::fs::copy(&path, to.join(path.file_name().unwrap())).unwrap();
    }
}

fn fingerprint(world: &World, at: usize) -> [u8; 32] {
    let status = world.devices[at].status().unwrap();
    status
        .devices
        .iter()
        .find(|d| d.this_device)
        .unwrap()
        .fingerprint
}

fn assert_same_records(world: &World, devices: &[usize]) {
    let expected = world.devices[devices[0]].records();
    assert!(
        expected.iter().any(Option::is_some),
        "the devices hold records"
    );
    for &at in devices {
        assert_eq!(
            world.devices[at].records(),
            expected,
            "device {}",
            world.devices[at].name
        );
    }
}

fn options() -> SyncOptions {
    let mut options = SyncOptions::default();
    options.batch_window = 0;
    options
}

/// A creates the database with records it wrote before; B joins by a scanned code and C by a
/// typed one. All three edit, and A, B and C each restart in the middle; they end with the same
/// records, each holding the others as current devices.
#[test]
fn devices_create_join_by_pairing_and_edit_across_restarts() {
    let mut world = World::new(options());
    let (a, b, c) = (world.add('A'), world.add('B'), world.add('C'));
    world.write(a, 3);
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, true);
    world.write(a, 2);
    world.restart(b);
    world.settle();
    world.pair(b, c, CodeKind::Typed, false);
    world.write(b, 2);
    world.write(c, 2);
    world.restart(c);
    world.write(c, 1);
    world.settle();
    world.report();
    assert_same_records(&world, &[a, b, c]);
    for at in [a, b, c] {
        let status = world.devices[at].status().unwrap();
        assert_eq!(status.state, State::UpToDate);
        assert_eq!(status.error, None, "device {}", world.devices[at].name);
        assert_eq!(status.devices.len(), 3);
        assert!(status.devices.iter().all(|d| d.current));
    }
}

/// A removes C (7.7); A restarts before the removal is sent. C stops; A and B go on writing to
/// the same records.
#[test]
fn a_removed_device_stops_and_the_others_go_on() {
    let mut world = World::new(options());
    let (a, b, c) = (world.add('A'), world.add('B'), world.add('C'));
    world.write(a, 1);
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, false);
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    let fc = fingerprint(&world, c);
    let now = world.now;
    world.devices[a].offline = true;
    host!(world, a, |h, db| h.remove_devices(db, &[fc], now)).unwrap();
    world.restart(a);
    world.devices[a].offline = false;
    world.settle();
    world.write(a, 2);
    world.write(b, 2);
    world.settle();
    assert_same_records(&world, &[a, b]);
    let status = world.devices[c].status().unwrap();
    assert_eq!(status.state, State::Stopped);
    assert!(status.notices.contains(&Notice::DeviceRemoved));
    for at in [a, b] {
        let status = world.devices[at].status().unwrap();
        assert!(
            status
                .devices
                .iter()
                .any(|d| d.fingerprint == fc && !d.current)
        );
    }
}

/// A removes B. B, stopped, restarts, then resets with the recovery words keeping A (7.8): it
/// is reinstated, and A and B go on writing to the same records.
#[test]
fn a_reset_brings_a_removed_device_back() {
    let mut world = World::new(options());
    let (a, b) = (world.add('A'), world.add('B'));
    world.write(a, 1);
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, false);
    world.write(b, 2);
    world.settle();
    let (fa, fb) = (fingerprint(&world, a), fingerprint(&world, b));
    let now = world.now;
    host!(world, a, |h, db| h.remove_devices(db, &[fb], now)).unwrap();
    world.settle();
    assert_eq!(world.devices[b].status().unwrap().state, State::Stopped);
    world.restart(b);
    let identity = PrivateKeys::from_seeds(&world.identity);
    let now = world.now;
    host!(world, b, |h, db| h.reset(db, identity, &[fa], now)).unwrap();
    world.settle();
    world.write(a, 2);
    world.write(b, 2);
    world.settle();
    world.report();
    assert_same_records(&world, &[a, b]);
    let status = world.devices[b].status().unwrap();
    assert_ne!(status.state, State::Stopped);
    assert!(status.notices.contains(&Notice::Reinstated));
}

/// The core sets this device's own writes aside under a cut-off on its own id, and moves to a
/// new id (`spec/storage.md` section 5.7): the host makes new keys, binds the new id to them,
/// and the device goes on writing under it (`spec/sync.md` section 7.9). B restarts before
/// the new keys reach the relay.
#[test]
fn a_cut_off_on_this_devices_own_id_makes_new_keys() {
    let mut world = World::new(options());
    let (a, b) = (world.add('A'), world.add('B'));
    world.write(a, 1);
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, false);
    world.write(b, 1);
    world.settle();
    let before = fingerprint(&world, b);
    let first_id = world.devices[b].db().device_id();
    let accepted = world.devices[b].db().version_vector().unwrap()[&first_id];
    // A write the host is not told of, which the cut-off sets aside before it is sent.
    let host = world.devices[b].host.take();
    world.write(b, 1);
    world.devices[b].host = host;
    let report = world.devices[b]
        .db()
        .cutoff(first_id, Some(accepted))
        .unwrap();
    assert!(report.own);
    let new_id = world.devices[b].db().device_id();
    assert_ne!(new_id, first_id, "the core moved to a new id");
    let now = world.now;
    host!(world, b, |h, db| h.local_writes(db, now)).unwrap();
    world.restart(b);
    world.settle();
    world.write(b, 2);
    world.write(a, 1);
    world.settle();
    world.report();
    assert_same_records(&world, &[a, b]);
    let status = world.devices[b].status().unwrap();
    let this = status.devices.iter().find(|d| d.this_device).unwrap();
    assert_ne!(this.fingerprint, before, "B has new keys");
    assert!(this.device_ids.contains(&world.devices[b].db().device_id()));
    assert_eq!(status.error, None);
}

/// B's keys change after a cut-off on its own id; its earlier keys' seeds stay in the key
/// store when A removes them, since a reset may keep them and bring them back, and go once B
/// leaves, as the list no longer shows them current; `forget_device_keys` forgets the rest
/// when the app deletes the database. The
/// removal's cut-off names B's own last batch under the earlier id: B keeps the writes it
/// sealed there.
#[test]
fn earlier_keys_are_kept_until_this_device_leaves() {
    let mut world = World::new(options());
    let (a, b) = (world.add('A'), world.add('B'));
    world.write(a, 1);
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, false);
    world.write(b, 1);
    world.settle();
    let earlier = fingerprint(&world, b);
    let first_id = world.devices[b].db().device_id();
    let accepted = world.devices[b].db().version_vector().unwrap()[&first_id];
    world.devices[b]
        .db()
        .cutoff(first_id, Some(accepted))
        .unwrap();
    let now = world.now;
    host!(world, b, |h, db| h.local_writes(db, now)).unwrap();
    world.settle();
    world.report();
    assert_ne!(fingerprint(&world, b), earlier, "B has new keys");
    let stored = |world: &World| world.devices[b].keys.0.lock().unwrap().len();
    assert_eq!(
        stored(&world),
        6,
        "both key sets, while the earlier one is current"
    );
    world.restart(b);
    assert_eq!(stored(&world), 6);
    let now = world.now;
    host!(world, a, |h, db| h.remove_devices(db, &[earlier], now)).unwrap();
    world.settle();
    assert_eq!(stored(&world), 6, "kept: a reset may bring them back");
    world.write(b, 1);
    world.write(a, 1);
    world.settle();
    assert_same_records(&world, &[a, b]);
    let now = world.now;
    host!(world, b, |h, db| h.leave(db, now)).unwrap();
    world.settle();
    assert!(
        !world.devices[b]
            .status()
            .unwrap()
            .devices
            .iter()
            .any(|d| d.current && d.fingerprint == earlier),
        "the list shows the earlier keys removed"
    );
    assert_eq!(
        stored(&world),
        3,
        "B left: its earlier keys' seeds are gone"
    );
    let keys = world.devices[b].keys.clone();
    cairndb::sync::forget_device_keys(world.devices[b].db(), keys.as_ref()).unwrap();
    assert_eq!(stored(&world), 0, "nothing is left for a deleted database");
}

/// A's file is copied at rest on the same machine, sharing its key store; the copy makes keys
/// of its own, keeping A's as its earlier keys, and then leaves, and the app deletes it. A's
/// keys stay current in the list, so neither the leave nor `forget_device_keys` forgets them:
/// A restarts and goes on with C.
#[test]
fn a_copys_leave_keeps_the_keys_the_other_copy_uses() {
    let mut world = World::new(options());
    let (a, c) = (world.add('A'), world.add('C'));
    world.write(a, 2);
    world.create(a);
    world.settle();
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    let keys_of_a = fingerprint(&world, a);
    let b = world.copy(a, 'B');
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.write(b, 1);
    world.settle();
    world.report();
    world.settle();
    assert_ne!(fingerprint(&world, b), keys_of_a, "B made keys of its own");
    let earlier = world.devices[b].db().read_sync().unwrap();
    let state =
        cairndb_sync::protocol::SyncState::decode(earlier.meta(SyncMeta::State).unwrap()).unwrap();
    assert!(
        state.earlier_keys.iter().any(|(f, _)| *f == keys_of_a),
        "A's keys are B's earlier keys"
    );
    let held = |world: &World| {
        use std::fmt::Write as _;
        let mut prefix = String::from("cairndb-sync-device/");
        for byte in keys_of_a {
            let _ = write!(prefix, "{byte:02x}");
        }
        prefix.push('/');
        world.devices[a]
            .keys
            .0
            .lock()
            .unwrap()
            .keys()
            .filter(|id| id.starts_with(prefix.as_bytes()))
            .count()
    };
    assert_eq!(held(&world), 3);
    let now = world.now;
    host!(world, b, |h, db| h.leave(db, now)).unwrap();
    world.settle();
    assert_eq!(held(&world), 3, "B's leave keeps A's keys");
    let keys = world.devices[b].keys.clone();
    cairndb::sync::forget_device_keys(world.devices[b].db(), keys.as_ref()).unwrap();
    assert_eq!(held(&world), 3, "deleting B keeps A's keys");
    world.restart(a);
    world.write(a, 1);
    world.write(c, 1);
    world.settle();
    assert_same_records(&world, &[a, c]);
    assert_eq!(world.devices[a].status().unwrap().error, None);
}

/// A new device reads two codes, then its process dies before either pairing ends: the keys
/// made for them are forgotten when it prepares to pair again.
#[test]
fn keys_of_pairings_the_process_did_not_finish_are_forgotten() {
    let mut world = World::new(options());
    let (a, b) = (world.add('A'), world.add('B'));
    world.write(a, 1);
    world.create(a);
    world.settle();
    let now = world.now;
    let options = world.options;
    let device = &mut world.devices[b];
    let new_sync = device.new_sync(options);
    device.host = Some(SyncHost::for_pairing(device.db.as_mut().unwrap(), new_sync).unwrap());
    for _ in 0..2 {
        let (_, code) = host!(world, a, |h, db| h.start_pairing(
            db,
            CodeKind::Scanned,
            now
        ))
        .unwrap();
        host!(world, b, |h, db| {
            let PairingCode::Scanned(bytes) = &code else {
                unreachable!("a scanned code")
            };
            h.pair_with_code(db, CodeInput::Scanned(bytes), now)
        })
        .unwrap();
    }
    let stored = |world: &World| world.devices[b].keys.0.lock().unwrap().len();
    assert_eq!(stored(&world), 6);
    // The process dies: the host goes, the file and the key store stay.
    world.devices[b].host = None;
    let device = &mut world.devices[b];
    let new_sync = device.new_sync(options);
    device.host = Some(SyncHost::for_pairing(device.db.as_mut().unwrap(), new_sync).unwrap());
    assert_eq!(stored(&world), 0);
}

/// A and B make a snapshot once a batch is stable; C pairs and starts from it (8.4), loading
/// its content into its empty database, then catches up and edits like the others.
#[test]
fn a_new_device_joins_from_a_snapshot() {
    let mut opts = options();
    opts.snapshot_transactions = 1;
    let mut world = World::new(opts);
    let (a, b, c) = (world.add('A'), world.add('B'), world.add('C'));
    world.write(a, 3);
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, false);
    world.write(b, 2);
    world.settle();
    world.report();
    world.report();
    assert!(
        world.devices[a].status().unwrap().snapshot.is_some(),
        "a snapshot is current"
    );
    // The relay deletes the batches the current snapshot covers.
    let sync_id = world.devices[a].host.as_ref().unwrap().sync_id().unwrap();
    let header = world
        .relay
        .store()
        .inner
        .snapshot(&sync_id)
        .unwrap()
        .unwrap();
    let header = SnapshotHeader::decode(&header).unwrap();
    let frontier = header
        .body()
        .frontier
        .iter()
        .map(|(id, (n, _))| (*id, *n))
        .collect();
    *world.pruned.borrow_mut() = Some(frontier);
    world.pair(b, c, CodeKind::Scanned, false);
    world.restart(c);
    world.settle();
    let kept = world.devices[c].db().read_sync().unwrap();
    let state = kept.meta(SyncMeta::State).unwrap();
    let state = cairndb_sync::protocol::SyncState::decode(state).unwrap();
    assert!(state.started_from.is_some(), "C started from a snapshot");
    world.write(c, 2);
    world.write(a, 1);
    world.settle();
    assert_same_records(&world, &[a, b, c]);
}

/// B's file is put back from a backup taken before A's later batches; meanwhile a snapshot
/// covered them and the relay deleted them. B writes, and seals and sends the write before it
/// learns of the snapshot: A sets it aside as late. B, not joining, starts again from the
/// snapshot (8.4, "Using one"): the write is made again on top under a new id, with new keys,
/// and every device ends with the same records.
#[test]
fn a_device_behind_deleted_batches_starts_again_from_a_snapshot() {
    let mut opts = options();
    opts.snapshot_transactions = 1;
    let mut world = World::new(opts);
    let (a, b) = (world.add('A'), world.add('B'));
    world.write(a, 2);
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, false);
    world.settle();
    let backup = world.backup(b);
    let (id, keys) = (world.devices[b].db().device_id(), fingerprint(&world, b));
    let now = world.now;
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.write(a, 3);
    world.settle();
    world.report();
    world.report();
    let sync_id = world.devices[a].host.as_ref().unwrap().sync_id().unwrap();
    let header = world.relay.store().inner.snapshot(&sync_id).unwrap();
    let header = SnapshotHeader::decode(&header.expect("a snapshot is current")).unwrap();
    let frontier = header
        .body()
        .frontier
        .iter()
        .map(|(id, (n, _))| (*id, *n))
        .collect();
    *world.pruned.borrow_mut() = Some(frontier);
    world.restore(b, &backup);
    world.write(b, 1);
    let now = world.now;
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.settle();
    let kept = world.devices[b].db().read_sync().unwrap();
    let state = cairndb_sync::protocol::SyncState::decode(kept.meta(SyncMeta::State).unwrap());
    assert!(state.unwrap().started_from.is_some(), "B started again");
    assert_ne!(world.devices[b].db().device_id(), id, "B took a new id");
    assert_ne!(fingerprint(&world, b), keys, "B has new keys");
    world.write(a, 1);
    world.settle();
    assert_same_records(&world, &[a, b]);
    assert_no_fork(&world, &[a, b]);
}

/// The keys, sync id and epoch key come from the operating system, never from the app's
/// platform: two databases on platforms whose random bytes are all zeros get different ones.
#[test]
fn sync_draws_no_random_byte_from_the_platform() {
    let made = |seed| {
        let zeros = Arc::new(AtomicBool::new(false));
        let platform = Zeros(cairndb::TestPlatform::new(1, seed), zeros.clone());
        let mut db =
            Database::open(Location::Memory, "z", &[schema()], Box::new(platform)).unwrap();
        zeros.store(true, Ordering::Relaxed);
        let keys = Arc::new(MemoryKeys::default());
        let new = NewSync {
            origin: ORIGIN,
            options: options(),
            key_store: keys.clone(),
            transport: Box::new(Pipe(Rc::default())),
            allow_plain_on_disk: true,
        };
        let identity = PrivateKeys::from_seeds(&Seeds::generate(&OsRandom).unwrap());
        let host = SyncHost::create(&mut db, new, &identity, None).unwrap();
        let record = db.read_sync().unwrap();
        let seeds: Vec<[u8; 32]> = keys.0.lock().unwrap().values().copied().collect();
        (
            host.sync_id().unwrap(),
            record.meta(SyncMeta::Keys).unwrap().to_vec(),
            seeds,
        )
    };
    let (id1, keys1, seeds1) = made(1);
    let (id2, keys2, seeds2) = made(1);
    assert_ne!(id1, [0; 16]);
    assert_ne!(id1, id2);
    assert_ne!(keys1, keys2);
    for seed in seeds1.iter().chain(&seeds2) {
        assert_ne!(*seed, [0; 32]);
    }
}

/// A database opened with durability `normal` cannot sync (`spec/storage.md` section 4.5).
#[test]
fn a_database_opened_with_durability_normal_cannot_sync() {
    let dir = TempDir::new("normal");
    let platform = SystemPlatform::new(dir.0.join("device")).unwrap();
    let mut db = Database::open_with(
        Location::File(&dir.0.join("db.cairn")),
        "test",
        &[schema()],
        Box::new(platform),
        OpenOptions::default().with_durability(Durability::Normal),
    )
    .unwrap();
    let keys = Arc::new(MemoryKeys::default());
    let new = |keys: &Arc<MemoryKeys>| NewSync {
        origin: ORIGIN,
        options: options(),
        key_store: keys.clone(),
        transport: Box::new(Pipe(Rc::default())),
        allow_plain_on_disk: true,
    };
    let identity = PrivateKeys::from_seeds(&Seeds::generate(&OsRandom).unwrap());
    let refused = SyncHost::create(&mut db, new(&keys), &identity, None)
        .err()
        .unwrap();
    assert_eq!(refused.kind(), ErrorKind::InvalidValue);
    let refused = SyncHost::for_pairing(&mut db, new(&keys)).err().unwrap();
    assert_eq!(refused.kind(), ErrorKind::InvalidValue);
    assert!(keys.0.lock().unwrap().is_empty(), "no keys were made");
}

/// A database file syncs only encrypted on disk, or plain when the app says so; a
/// database in memory is never on disk (`spec/encryption.md` section 11).
#[test]
fn a_plain_database_file_syncs_only_when_the_app_says_so() {
    let identity = PrivateKeys::from_seeds(&Seeds::generate(&OsRandom).unwrap());
    let new = |keys: &Arc<MemoryKeys>, allow_plain_on_disk| NewSync {
        origin: ORIGIN,
        options: options(),
        key_store: keys.clone(),
        transport: Box::new(Pipe(Rc::default())),
        allow_plain_on_disk,
    };
    let open = |dir: &TempDir, encrypted: bool| {
        let platform = SystemPlatform::new(dir.0.join("device")).unwrap();
        let mut options = OpenOptions::default();
        if encrypted {
            let encryption = cairndb::encryption::Encryption::new(
                cairndb::encryption::Unlock::app_key("k", Key::from_bytes([7; 32])),
            );
            options = options.with_file_layer(Box::new(encryption));
        }
        let location = Location::File(&dir.0.join("db.cairn"));
        Database::open_with(location, "test", &[schema()], Box::new(platform), options).unwrap()
    };

    let dir = TempDir::new("plain");
    let mut db = open(&dir, false);
    let keys = Arc::new(MemoryKeys::default());
    let refused = SyncHost::create(&mut db, new(&keys, false), &identity, None);
    assert_eq!(refused.err().unwrap().kind(), ErrorKind::InvalidValue);
    let refused = SyncHost::for_pairing(&mut db, new(&keys, false));
    assert_eq!(refused.err().unwrap().kind(), ErrorKind::InvalidValue);
    assert!(keys.0.lock().unwrap().is_empty(), "no keys were made");
    drop(SyncHost::create(&mut db, new(&keys, true), &identity, None).unwrap());
    // A database that syncs plain resumes only when the app still says so.
    let resume = |db: &mut Database, allow| {
        let transport = Box::new(Pipe(Rc::default()));
        SyncHost::resume(db, options(), keys.clone(), transport, allow)
    };
    let refused = resume(&mut db, false).err().unwrap();
    assert_eq!(refused.kind(), ErrorKind::InvalidValue);
    // Refused before the key store is used: a store that fails every call is never reached.
    let transport = Box::new(Pipe(Rc::default()));
    let refused = SyncHost::resume(&mut db, options(), Arc::new(Untouched), transport, false)
        .err()
        .unwrap();
    assert_eq!(refused.kind(), ErrorKind::InvalidValue, "{refused}");
    assert!(resume(&mut db, true).unwrap().is_some());

    let dir = TempDir::new("encrypted");
    let mut db = open(&dir, true);
    let keys = Arc::new(MemoryKeys::default());
    SyncHost::create(&mut db, new(&keys, false), &identity, None).unwrap();

    let platform = cairndb::TestPlatform::new(1, 1);
    let mut db = Database::open(Location::Memory, "test", &[schema()], Box::new(platform)).unwrap();
    let keys = Arc::new(MemoryKeys::default());
    SyncHost::create(&mut db, new(&keys, false), &identity, None).unwrap();
}

/// The relay is reached over TLS; plain `http:` only on this machine (`spec/sync.md` 4.1).
#[test]
fn a_relay_without_tls_is_refused_unless_on_this_machine() {
    for (origin, allowed) in [
        ("http://relay.example.org", false),
        ("ftp://relay.example.org", false),
        ("http://localhost:8080", true),
        ("http://127.0.0.1:8080", true),
        ("http://[::1]:8080", true),
    ] {
        let mut world = World::new(options());
        let a = world.add('A');
        let identity = PrivateKeys::from_seeds(&world.identity);
        let device = &mut world.devices[a];
        let new = NewSync {
            origin,
            options: options(),
            key_store: device.keys.clone(),
            transport: Box::new(Pipe(device.wire.clone())),
            allow_plain_on_disk: true,
        };
        let made = SyncHost::create(device.db.as_mut().unwrap(), new, &identity, None);
        match made {
            Ok(_) => assert!(allowed, "{origin}"),
            Err(refused) => {
                assert!(!allowed, "{origin}: {refused}");
                assert_eq!(refused.kind(), ErrorKind::InvalidValue);
            }
        }
    }
}

/// A database closed between `create` and `start` resumes, and syncs once started.
#[test]
fn a_database_closed_before_it_started_resumes() {
    let mut world = World::new(options());
    let a = world.add('A');
    world.write(a, 1);
    let options = world.options;
    let identity = PrivateKeys::from_seeds(&world.identity);
    let device = &mut world.devices[a];
    let new = device.new_sync(options);
    let host = SyncHost::create(device.db.as_mut().unwrap(), new, &identity, None).unwrap();
    device.host = Some(host);
    let made = fingerprint(&world, a);
    let device = &mut world.devices[a];
    device.host = None;
    device.db.take().unwrap().close().unwrap();
    device.db = Some(open(&device.dir, &device.record, device.zeros));
    let transport = Box::new(Pipe(device.wire.clone()));
    let keys = device.keys.clone();
    let host = SyncHost::resume(device.db(), options, keys, transport, true)
        .unwrap()
        .expect("the database syncs");
    device.host = Some(host);
    assert_eq!(fingerprint(&world, a), made);
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    world.settle();
    assert_eq!(world.devices[a].status().unwrap().state, State::UpToDate);
}

/// A database that holds data cannot join one that syncs (`spec/sync.md` section 7.3).
#[test]
fn a_database_with_data_cannot_join() {
    let mut world = World::new(options());
    let a = world.add('A');
    world.write(a, 1);
    let device = &mut world.devices[a];
    let new = device.new_sync(options());
    let refused = SyncHost::for_pairing(device.db.as_mut().unwrap(), new)
        .err()
        .unwrap();
    assert_eq!(refused.kind(), ErrorKind::DatabaseNotEmpty, "{refused}");
}

/// No two devices hold different batches under one device id and number, and none has seen
/// a batch conflict or an equivocation, or shows an error.
fn assert_no_fork(world: &World, devices: &[usize]) {
    let mut seen: BTreeMap<(DeviceId, u64), [u8; 32]> = BTreeMap::new();
    for &at in devices {
        let device = &world.devices[at];
        for batch in device.db.as_ref().unwrap().read_sync().unwrap().batches {
            if let Some(hash) = seen.insert((batch.device, batch.number), batch.hash) {
                assert_eq!(hash, batch.hash, "device {}: two batches", device.name);
            }
        }
        let status = device.status().unwrap();
        assert_eq!(status.error, None, "device {}", device.name);
        assert!(
            !status.notices.iter().any(|n| matches!(
                n,
                Notice::BatchConflict { .. } | Notice::Equivocation { .. }
            )),
            "device {}: {:?}",
            device.name,
            status.notices
        );
    }
}

/// The devices hold the same transactions: every write each one made reached the others.
fn assert_same_log(world: &World, devices: &[usize]) {
    let vector = |at: usize| {
        world.devices[at]
            .db
            .as_ref()
            .unwrap()
            .version_vector()
            .unwrap()
    };
    for &at in devices {
        assert_eq!(
            vector(at),
            vector(devices[0]),
            "device {}",
            world.devices[at].name
        );
    }
}

/// The batches device `at` holds under device id `id`, by number.
fn batches_under(world: &World, at: usize, id: DeviceId) -> Vec<u64> {
    let db = world.devices[at].db.as_ref().unwrap();
    db.read_sync()
        .unwrap()
        .batches
        .iter()
        .filter(|batch| batch.device == id)
        .map(|batch| batch.number)
        .collect()
}

/// A's file is copied while A holds two transactions it has not handed to sync, and the copy's
/// app writes and tells its host before starting it (`spec/sync.md` section 7.9). The copy
/// seals nothing under A's id, even with A's keys in the key store they share: it makes new
/// keys, and its writes, moved under their id, reach A. No number holds two batches, and A
/// still finds its keys after a restart.
#[test]
fn a_copy_with_unsent_writes_seals_nothing_under_the_originals_id() {
    let mut opts = options();
    opts.batch_window = 1_000;
    let mut world = World::new(opts);
    let a = world.add('A');
    world.write(a, 3);
    world.create(a);
    world.settle();
    let original = world.devices[a].db().device_id();
    let sealed = batches_under(&world, a, original);
    let host = world.devices[a].host.take();
    world.write(a, 2);
    world.devices[a].host = host;
    let b = world.copy(a, 'B');
    assert_ne!(
        world.devices[b].db().device_id(),
        original,
        "the copy took an id"
    );
    let now = world.now;
    world.write(a, 1);
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    world.write(b, 1);
    host!(world, b, |h, db| h.flush(db, now)).unwrap();
    assert_eq!(
        batches_under(&world, b, original),
        sealed,
        "B sealed nothing under A's id"
    );
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.settle();
    world.write(b, 1);
    world.write(a, 1);
    world.settle();
    world.report();
    assert_same_records(&world, &[a, b]);
    assert_same_log(&world, &[a, b]);
    assert_no_fork(&world, &[a, b]);
    assert_eq!(
        batches_under(&world, b, original),
        batches_under(&world, a, original)
    );
    assert_ne!(
        fingerprint(&world, a),
        fingerprint(&world, b),
        "B has keys of its own"
    );
    world.restart(a);
    world.restart(b);
    world.write(a, 1);
    world.write(b, 1);
    world.settle();
    assert_same_records(&world, &[a, b]);
}

/// A's file is copied with two transactions it never sealed, to a copy on the same machine
/// that shares its record outside the file; both open before either writes, so neither takes
/// a new id when it opens (`spec/storage.md` section 15.1). Both would seal the same writes
/// under the same id: the record lets exactly one seal them, and the other takes new keys.
#[test]
fn two_copies_sharing_a_record_seal_their_unsent_writes_once() {
    let mut world = World::new(options());
    let (a, c) = (world.add('A'), world.add('C'));
    world.write(a, 2);
    world.create(a);
    world.settle();
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    let original = world.devices[a].db().device_id();
    let sealed = batches_under(&world, a, original);
    let host = world.devices[a].host.take();
    world.write(a, 2);
    world.devices[a].host = host;
    let b = world.copy_sharing_record(a, 'B');
    assert_eq!(world.devices[b].db().device_id(), original);
    assert_eq!(world.devices[a].db().device_id(), original);
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.settle();
    let after_a = batches_under(&world, a, original);
    let after_b = batches_under(&world, b, original);
    assert!(after_a.len() > sealed.len(), "A sealed its two writes");
    assert_eq!(
        after_a, after_b,
        "B sealed nothing under the id A sealed under"
    );
    assert_ne!(
        world.devices[b].db().device_id(),
        original,
        "B took a new id"
    );
    assert_ne!(
        fingerprint(&world, a),
        fingerprint(&world, b),
        "B has keys of its own"
    );
    world.write(a, 1);
    world.write(b, 1);
    world.write(c, 1);
    world.settle();
    world.report();
    assert_same_records(&world, &[a, b, c]);
    assert_same_log(&world, &[a, b, c]);
    assert_no_fork(&world, &[a, b, c]);
    world.restart(a);
    world.restart(b);
    world.write(a, 1);
    world.write(b, 1);
    world.settle();
    assert_same_records(&world, &[a, b, c]);
    assert_no_fork(&world, &[a, b, c]);
}

/// A backup of A's file is taken after A wrote two transactions and before it sealed them;
/// A seals them, and then the backup is put back. Its write number matches the record outside
/// the file, but the record also counts the batch A claimed: the file takes a new id when it
/// opens, seals nothing under the old one, takes new keys, and ends with the same records as
/// C (`spec/storage.md` section 15.1).
#[test]
fn a_backup_restored_after_its_writes_were_sealed_takes_new_keys() {
    let mut world = World::new(options());
    let (a, c) = (world.add('A'), world.add('C'));
    world.write(a, 2);
    world.create(a);
    world.settle();
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    let original = world.devices[a].db().device_id();
    let keys = fingerprint(&world, a);
    let host = world.devices[a].host.take();
    world.write(a, 2);
    world.devices[a].host = host;
    let backup = world.backup(a);
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    world.settle();
    let sealed = batches_under(&world, a, original);
    world.restore(a, &backup);
    // The record counts the batch A claimed after the backup: the file is behind it, and
    // takes a new id when it opens.
    assert_ne!(world.devices[a].db().device_id(), original);
    assert!(batches_under(&world, a, original).len() < sealed.len());
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    world.settle();
    assert_ne!(
        world.devices[a].db().device_id(),
        original,
        "A took a new id"
    );
    assert_ne!(fingerprint(&world, a), keys, "A has new keys");
    world.write(a, 1);
    world.write(c, 1);
    world.settle();
    world.report();
    assert_same_records(&world, &[a, c]);
    assert_same_log(&world, &[a, c]);
    assert_no_fork(&world, &[a, c]);
    world.restart(a);
    world.write(a, 1);
    world.settle();
    assert_same_records(&world, &[a, c]);
    assert_no_fork(&world, &[a, c]);
}

/// A backup of A's file is put back after A sealed what it held; the restored file writes
/// before sync starts. The record counts A's claim, so the file takes a new id when it opens:
/// the write goes under it, and everything settles with the same records.
#[test]
fn a_restored_file_that_writes_before_it_seals_settles() {
    let mut world = World::new(options());
    let (a, c) = (world.add('A'), world.add('C'));
    world.write(a, 2);
    world.create(a);
    world.settle();
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    let original = world.devices[a].db().device_id();
    let host = world.devices[a].host.take();
    world.write(a, 2);
    world.devices[a].host = host;
    let backup = world.backup(a);
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    world.settle();
    world.restore(a, &backup);
    let host = world.devices[a].host.take();
    world.write(a, 1);
    world.devices[a].host = host;
    assert_ne!(
        world.devices[a].db().device_id(),
        original,
        "the write is not under the old id"
    );
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    world.settle();
    world.write(a, 1);
    world.write(c, 1);
    world.settle();
    world.report();
    world.settle();
    assert_same_records(&world, &[a, c]);
    assert_same_log(&world, &[a, c]);
    assert_no_fork(&world, &[a, c]);
}

/// Two copies share one record; A claims a batch of the writes they share, then B writes. B's
/// write is found at once and goes under a new id; A sends the shared writes, B sends none of
/// them, and everything settles.
#[test]
fn a_copy_that_writes_after_the_other_claims_writes_under_a_new_id() {
    let mut world = World::new(options());
    let (a, c) = (world.add('A'), world.add('C'));
    world.write(a, 2);
    world.create(a);
    world.settle();
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    let original = world.devices[a].db().device_id();
    let host = world.devices[a].host.take();
    world.write(a, 2);
    world.devices[a].host = host;
    let b = world.copy_sharing_record(a, 'B');
    // B is not started until it writes.
    world.devices[b].offline = true;
    let shared = world.devices[a].db().version_vector().unwrap()[&original];
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    world.settle();
    world.devices[b].offline = false;
    let host = world.devices[b].host.take();
    world.write(b, 1);
    world.devices[b].host = host;
    assert_ne!(
        world.devices[b].db().device_id(),
        original,
        "B's write moved"
    );
    assert_eq!(
        world.devices[b].db().version_vector().unwrap()[&original],
        shared,
        "B moved none of the shared writes"
    );
    let now = world.now;
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.settle();
    world.write(a, 1);
    world.write(b, 1);
    world.write(c, 1);
    world.settle();
    world.report();
    world.settle();
    assert_ne!(fingerprint(&world, a), fingerprint(&world, b));
    assert_eq!(
        batches_under(&world, b, original),
        batches_under(&world, a, original)
    );
    assert_same_records(&world, &[a, b, c]);
    assert_same_log(&world, &[a, b, c]);
    assert_no_fork(&world, &[a, b, c]);
}

/// Two copies share one record; B writes first, then A claims a batch of the writes they
/// share: A is refused, keeps and moves nothing of them, and takes new keys; B sends them. A
/// logs in under the old keys only to add its new ones, and reports nothing under them.
#[test]
fn a_copy_whose_claim_is_refused_moves_nothing_and_reports_nothing_under_the_old_keys() {
    let mut world = World::new(options());
    let (a, c) = (world.add('A'), world.add('C'));
    world.write(a, 2);
    world.create(a);
    world.settle();
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    let original = world.devices[a].db().device_id();
    let old_keys = fingerprint(&world, a);
    let host = world.devices[a].host.take();
    world.write(a, 2);
    world.devices[a].host = host;
    let b = world.copy_sharing_record(a, 'B');
    let shared = world.devices[a].db().version_vector().unwrap()[&original];
    let host = world.devices[b].host.take();
    world.write(b, 1);
    world.devices[b].host = host;
    assert_eq!(world.devices[b].db().device_id(), original, "B wrote first");
    // B is not started until A has its new keys.
    world.devices[b].offline = true;
    let from = world.signed.len();
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    assert_ne!(
        world.devices[a].db().device_id(),
        original,
        "A's claim was refused"
    );
    assert_eq!(
        world.devices[a].db().version_vector().unwrap()[&original],
        shared,
        "A moved none of the shared writes"
    );
    world.settle();
    world.devices[b].offline = false;
    let now = world.now;
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.settle();
    world.write(a, 1);
    world.write(b, 1);
    world.write(c, 1);
    world.settle();
    world.report();
    world.settle();
    for signed in world.signed[from..].iter().filter(|s| s.at == a) {
        if signed.fingerprint == old_keys {
            assert!(!signed.report, "A reported under the old keys: {signed:?}");
            assert_eq!(
                signed.previous_keys.as_deref(),
                Some(old_keys.as_slice()),
                "A logged in under the old keys with no new ones waiting"
            );
        }
    }
    assert_ne!(fingerprint(&world, a), old_keys, "A has new keys");
    assert!(batches_under(&world, a, original).len() <= batches_under(&world, b, original).len());
    assert_same_records(&world, &[a, b, c]);
    assert_same_log(&world, &[a, b, c]);
    assert_no_fork(&world, &[a, b, c]);
}

/// A's file is backed up with two writes it never sealed; A writes once more, never sealed,
/// and the backup is put back. No device will ever send those writes: the restored file keeps
/// them, but what its new writes saw of them is capped at what was sealed, so nothing waits for
/// them, and C takes in every write A makes after.
#[test]
fn a_restore_with_writes_no_device_sends_stalls_nothing() {
    let mut world = World::new(options());
    let (a, c) = (world.add('A'), world.add('C'));
    world.write(a, 2);
    world.create(a);
    world.settle();
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    let original = world.devices[a].db().device_id();
    let sealed = world.devices[c].db().version_vector().unwrap()[&original];
    let host = world.devices[a].host.take();
    world.write(a, 2);
    let backup = world.backup_closed(a, host);
    let host = world.devices[a].host.take();
    world.write(a, 1);
    world.devices[a].host = host;
    world.restore(a, &backup);
    assert_ne!(world.devices[a].db().device_id(), original);
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    world.settle();
    world.write(a, 2);
    world.write(c, 1);
    world.settle();
    world.report();
    world.settle();
    let in_c = world.devices[c].db().version_vector().unwrap();
    assert_eq!(in_c[&original], sealed, "the unsealed writes reach no one");
    let mine = world.devices[a].db().device_id();
    assert_eq!(
        in_c.get(&mine),
        world.devices[a].db().version_vector().unwrap().get(&mine)
    );
    let status = world.devices[c].status().unwrap();
    assert_eq!(status.waiting_for.transactions, 0, "C waits for nothing");
    assert_no_fork(&world, &[a, c]);
}

/// A cut-off on A's own id moves A's core to an id its keys do not own, and A writes under
/// it; the file is backed up. A then takes new keys, which moves those writes under their id.
/// The backup, put back beside A on the same machine, is found as a copy when it opens and
/// moves none of them again: C holds each of A's writes once.
#[test]
fn a_backup_of_an_id_that_new_keys_moved_from_moves_nothing() {
    let mut world = World::new(options());
    let (a, c) = (world.add('A'), world.add('C'));
    world.write(a, 2);
    world.create(a);
    world.settle();
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    world.devices[a].offline = true;
    let first_id = world.devices[a].db().device_id();
    let accepted = world.devices[a].db().version_vector().unwrap()[&first_id];
    let host = world.devices[a].host.take();
    world.devices[a]
        .db()
        .cutoff(first_id, Some(accepted))
        .unwrap();
    world.write(a, 2);
    let moved = world.devices[a].db().device_id();
    assert_ne!(moved, first_id);
    let backup = world.backup_closed(a, host);
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    host!(world, a, |h, db| h.sync_now(db, now)).unwrap();
    assert_ne!(
        world.devices[a].db().device_id(),
        moved,
        "A's new keys moved the writes"
    );
    let b = world.restore_beside(a, &backup, 'B');
    assert_ne!(
        world.devices[b].db().device_id(),
        moved,
        "the backup is found when it opens"
    );
    world.devices[a].offline = false;
    let now = world.now;
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.settle();
    world.write(a, 1);
    world.write(c, 1);
    world.settle();
    world.report();
    world.settle();
    let in_c = world.devices[c].db().version_vector().unwrap();
    let mut known = world.devices[a].db().own_device_ids().unwrap();
    known.extend(world.devices[c].db().own_device_ids().unwrap());
    for (id, writes) in &in_c {
        assert!(
            known.contains(id),
            "C took in {writes} writes under an id of the backup's"
        );
    }
    assert_same_records(&world, &[a, b, c]);
    assert_same_log(&world, &[a, c]);
    assert_no_fork(&world, &[a, b, c]);
}

/// A's file is copied at rest; A, its copy and C all go on writing. The copy makes keys of its
/// own and the three end with the same records, with no number holding two batches.
#[test]
fn a_copy_at_rest_makes_keys_of_its_own_and_the_others_go_on() {
    let mut world = World::new(options());
    let (a, c) = (world.add('A'), world.add('C'));
    world.write(a, 2);
    world.create(a);
    world.settle();
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    let b = world.copy(a, 'B');
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.write(a, 1);
    world.write(b, 2);
    world.write(c, 1);
    world.settle();
    world.restart(b);
    world.write(b, 1);
    world.settle();
    world.report();
    assert_same_records(&world, &[a, b, c]);
    assert_same_log(&world, &[a, b, c]);
    assert_no_fork(&world, &[a, b, c]);
    let status = world.devices[c].status().unwrap();
    assert_eq!(
        status.devices.iter().filter(|d| d.current).count(),
        3,
        "A, B and C are current"
    );
}

/// A cut-off on A's own id makes A change keys while it is offline; its file is copied before
/// the relay holds the entry that adds the new keys (`spec/sync.md` section 7.9). The copy
/// lets the change end, then makes keys of its own; A, the copy and C end with the same
/// records, with no number holding two batches.
#[test]
fn a_copy_made_during_a_change_of_keys_makes_keys_of_its_own() {
    let mut world = World::new(options());
    let (a, c) = (world.add('A'), world.add('C'));
    world.write(a, 2);
    world.create(a);
    world.settle();
    world.pair(a, c, CodeKind::Scanned, false);
    world.write(c, 1);
    world.settle();
    world.devices[a].offline = true;
    let first_id = world.devices[a].db().device_id();
    let accepted = world.devices[a].db().version_vector().unwrap()[&first_id];
    world.devices[a]
        .db()
        .cutoff(first_id, Some(accepted))
        .unwrap();
    world.write(a, 1);
    let now = world.now;
    host!(world, a, |h, db| h.sync_now(db, now)).unwrap();
    let kept = world.devices[a].db().read_sync().unwrap();
    assert!(
        kept.meta(SyncMeta::PreviousKeys).is_some(),
        "A changes its keys"
    );
    let b = world.copy(a, 'B');
    world.devices[a].offline = false;
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.write(b, 1);
    world.settle();
    world.write(a, 1);
    world.write(b, 1);
    world.write(c, 1);
    world.settle();
    world.report();
    assert_same_records(&world, &[a, b, c]);
    assert_same_log(&world, &[a, b, c]);
    assert_no_fork(&world, &[a, b, c]);
    assert_ne!(fingerprint(&world, a), fingerprint(&world, b));
}

/// Pairing and a change of keys draw no random byte from the platform either: on platforms
/// that give zeros, A and B pair, B changes its keys after a cut-off on its own id, and every
/// seed in their key stores differs from the others and from zeros.
#[test]
fn pairing_and_new_keys_draw_no_random_byte_from_the_platform() {
    let mut world = World::new(options());
    let (a, b) = (world.add_zeros('A'), world.add_zeros('B'));
    world.write(a, 1);
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Typed, false);
    world.write(b, 1);
    world.settle();
    let before = fingerprint(&world, b);
    let first_id = world.devices[b].db().device_id();
    let accepted = world.devices[b].db().version_vector().unwrap()[&first_id];
    world.devices[b]
        .db()
        .cutoff(first_id, Some(accepted))
        .unwrap();
    world.write(b, 1);
    world.settle();
    world.write(a, 1);
    world.settle();
    assert_same_records(&world, &[a, b]);
    assert_ne!(fingerprint(&world, b), before, "B has new keys");
    let mut seeds: Vec<[u8; 32]> = Vec::new();
    for at in [a, b] {
        seeds.extend(world.devices[at].keys.0.lock().unwrap().values().copied());
    }
    assert!(seeds.len() >= 9, "A's keys, B's first and new keys");
    let distinct: std::collections::BTreeSet<_> = seeds.iter().collect();
    assert_eq!(distinct.len(), seeds.len());
    assert!(!seeds.contains(&[0; 32]));
}

/// The key store fails while the host makes new keys, after the file names them as pending
/// (`syncPendingKeys`): the call fails, and the host made again from the file forgets the
/// seeds it kept, then makes new keys and goes on.
#[test]
fn keys_left_by_a_failed_change_are_forgotten_on_resume() {
    let mut world = World::new(options());
    let (a, b) = (world.add('A'), world.add('B'));
    world.write(a, 1);
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, false);
    world.write(b, 1);
    world.settle();
    let stored = |world: &World| world.devices[b].keys.0.lock().unwrap().len();
    let before = stored(&world);
    let first_id = world.devices[b].db().device_id();
    let accepted = world.devices[b].db().version_vector().unwrap()[&first_id];
    world.devices[b]
        .db()
        .cutoff(first_id, Some(accepted))
        .unwrap();
    // The second seed's put fails.
    world.devices[b].keys.fail_after(1);
    let now = world.now;
    let failed = host!(world, b, |h, db| h.sync_now(db, now)).unwrap_err();
    assert_eq!(failed.kind(), ErrorKind::Storage);
    assert_eq!(stored(&world), before + 1, "one seed was kept");
    let kept = world.devices[b].db().read_sync().unwrap();
    assert!(kept.meta(SyncMeta::PendingKeys).is_some());
    world.restart(b);
    assert!(
        world.devices[b]
            .db()
            .read_sync()
            .unwrap()
            .meta(SyncMeta::PendingKeys)
            .is_none()
    );
    world.write(b, 1);
    world.settle();
    world.write(a, 1);
    world.settle();
    assert_same_records(&world, &[a, b]);
    // B's first keys and its new ones: the seed of the failed keys is gone.
    assert_eq!(stored(&world), before + 3);
}

// Attachment content through the relay (`spec/sync.md` section 7.10).

use cairndb::attachments::{AttachmentWrites, Attachments, ContentState, Unavailable};
use cairndb::sync::AttachmentRef;

/// The photo of record `k1`, as a host's update names it.
fn photo_ref() -> Vec<AttachmentRef> {
    vec![AttachmentRef::new("items", "k1", "photo")]
}

/// Content of `size` bytes, different for each `seed`.
fn content(seed: u8, size: usize) -> Vec<u8> {
    (0..size)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

impl World {
    /// Device `at` puts `bytes` on record `key` (made if missing) under attachment id
    /// `photo`, and hands the write to its host.
    fn put_photo(&mut self, at: usize, key: &str, bytes: &[u8]) {
        let db = self.devices[at].db();
        let prepared = db
            .prepare_attachment("items", "image/png", bytes.len() as u64, bytes)
            .unwrap();
        let exists = db.get("items", key).unwrap().is_some();
        db.write(|tx| {
            if !exists {
                let record = BTreeMap::from([("id".to_owned(), Value::from(key))]);
                tx.insert("items", &record)?;
            }
            tx.put_attachment("items", key, Some("photo"), &prepared)
        })
        .unwrap();
        let now = self.now;
        if self.devices[at].host.is_some() {
            host!(self, at, |h, db| h.local_writes(db, now)).unwrap();
        }
    }

    /// The content state of the photo on record `key` of device `at`.
    fn photo_state(&mut self, at: usize, key: &str) -> ContentState {
        self.devices[at].db().attachments("items", key).unwrap()[0].content
    }

    /// Device `at` reads the photo on record `key`: the content, or the error's kind and
    /// message.
    fn read_photo(&mut self, at: usize, key: &str) -> Result<Vec<u8>, (ErrorKind, String)> {
        let db = self.devices[at].db();
        let mut reader = db
            .read_attachment("items", key, "photo")
            .map_err(|e| (e.kind(), e.to_string()))?;
        let mut out = Vec::new();
        std::io::Read::read_to_end(&mut reader, &mut out).map_err(|e| {
            let inner = e
                .into_inner()
                .and_then(|e| e.downcast::<cairndb::Error>().ok())
                .expect("a CairnDB error");
            (inner.kind(), inner.to_string())
        })?;
        Ok(out)
    }

    /// Device `at` asks its host to start the transfers that wait, then the network runs
    /// until nothing moves.
    fn transfer(&mut self, at: usize) {
        let now = self.now;
        host!(self, at, |h, db| h.transfer(db, now)).unwrap();
        self.turn();
    }

    /// As [`World::transfer`], but the request the host sends is never answered.
    fn transfer_unanswered(&mut self, at: usize) -> BlobRequest {
        let now = self.now;
        host!(self, at, |h, db| h.transfer(db, now)).unwrap();
        let request = self.devices[at]
            .wire
            .borrow_mut()
            .blobs
            .pop_front()
            .unwrap();
        assert!(matches!(request.blob, Blob::GetPart { .. }), "{request:?}");
        request
    }

    /// Whether device `at` was told, since the last call, that the photo of `k1` was
    /// downloaded; forgets it.
    fn heard_downloaded(&mut self, at: usize) -> bool {
        let downloaded = |u: &HostUpdate| {
            matches!(u, HostUpdate::AttachmentDownloaded { attachments, .. }
                if *attachments == photo_ref())
        };
        let updates = &mut self.devices[at].updates;
        let found = updates.iter().any(downloaded);
        updates.retain(|u| !downloaded(u));
        found
    }

    /// Whether device `at`'s status shows `notice`; the notices are cleared.
    fn noticed(&mut self, at: usize, notice: &Notice) -> bool {
        let found = self.devices[at]
            .status()
            .is_some_and(|s| s.notices.contains(notice));
        let now = self.now;
        host!(self, at, |h, db| h.clear_notices(db, now)).unwrap();
        found
    }
}

/// Two devices that sync, A holding a record without an attachment yet.
fn two_devices() -> (World, usize, usize) {
    let mut world = World::new(options());
    let (a, b) = (world.add('A'), world.add('B'));
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, false);
    world.settle();
    (world, a, b)
}

/// A puts a photo of more than one part; it uploads beside the record, and B, which syncs the
/// record at once, downloads the content when a read asks for it, checked before it is read.
#[test]
fn attachment_content_uploads_and_downloads_between_two_devices() {
    let (mut world, a, b) = two_devices();
    let photo = content(1, 1_500_000);
    world.put_photo(a, "k1", &photo);
    assert_eq!(world.photo_state(a, "k1"), ContentState::Uploading);
    world.settle();
    assert_eq!(world.photo_state(a, "k1"), ContentState::Local);
    // B holds the record and its attachment, not its content.
    assert_eq!(world.photo_state(b, "k1"), ContentState::Remote);
    let (kind, message) = world.read_photo(b, "k1").unwrap_err();
    assert_eq!(kind, ErrorKind::AttachmentUnavailable);
    assert!(message.contains("downloading"), "{message}");
    world.transfer(b);
    assert!(world.heard_downloaded(b));
    assert_eq!(world.photo_state(b, "k1"), ContentState::Local);
    assert_eq!(world.read_photo(b, "k1").unwrap(), photo);
    // B may let its copy go: the relay holds it, and the next read downloads it again.
    assert!(
        world.devices[b]
            .db()
            .release_attachment("items", "k1", "photo")
            .unwrap()
    );
    assert_eq!(world.photo_state(b, "k1"), ContentState::Remote);
    assert!(world.read_photo(b, "k1").is_err());
    world.transfer(b);
    assert_eq!(world.read_photo(b, "k1").unwrap(), photo);
}

/// An upload cut off by the network goes on, after A restarts, from the bytes the relay
/// holds; a download asked for before the content is uploaded finds it missing, and the next
/// read finds it.
#[test]
fn an_upload_goes_on_after_a_restart_and_a_download_waits_for_it() {
    let (mut world, a, b) = two_devices();
    let photo = content(2, 2_500_000);
    world.hostile = Hostile::Down;
    world.put_photo(a, "k1", &photo);
    world.settle();
    // The record synced; the content did not.
    assert_eq!(world.photo_state(a, "k1"), ContentState::Uploading);
    assert!(world.read_photo(b, "k1").is_err());
    world.hostile = Hostile::No;
    world.transfer(b);
    let (kind, message) = world.read_photo(b, "k1").unwrap_err();
    assert_eq!(kind, ErrorKind::AttachmentUnavailable);
    assert!(message.contains("notFound"), "{message}");
    assert_eq!(
        world.photo_state(b, "k1"),
        ContentState::Unavailable(Unavailable::NotFound)
    );
    // Part of the upload, then the network fails again and A restarts.
    let now = world.now;
    host!(world, a, |h, db| h.sync_now(db, now)).unwrap();
    let request = world.devices[a]
        .wire
        .borrow_mut()
        .blobs
        .pop_front()
        .unwrap();
    assert!(matches!(request.blob, Blob::Head), "{request:?}");
    let id = request.id;
    let answer = world.blob(request);
    host!(world, a, |h, db| h.blob_answer(db, id, answer, now)).unwrap();
    let request = world.devices[a]
        .wire
        .borrow_mut()
        .blobs
        .pop_front()
        .unwrap();
    assert!(
        matches!(request.blob, Blob::PutPart { offset: 0, .. }),
        "{request:?}"
    );
    let id = request.id;
    let answer = world.blob(request);
    assert_eq!(answer, BlobAnswer::Stored(1 << 20));
    host!(world, a, |h, db| h.blob_answer(db, id, answer, now)).unwrap();
    world.restart(a);
    world.put_offsets.clear();
    world.settle();
    // After the restart A asked what the relay holds, and went on from there.
    assert_eq!(world.put_offsets.first(), Some(&(1 << 20)));
    assert_eq!(world.photo_state(a, "k1"), ContentState::Local);
    world.transfer(b);
    assert_eq!(world.read_photo(b, "k1").unwrap(), photo);
}

/// A store of the app's that gives wrong bytes, another size, a stream with a part missing,
/// or more bytes than asked: the download is dropped and counts as missing, never as
/// tampered, and a read once the store is right gets the content. Only another size raises
/// no `addressMismatch`, since it may be another attachment's stream.
#[test]
fn a_hostile_store_never_makes_content_readable_or_tampered() {
    let (mut world, a, b) = two_devices();
    let photo = content(3, 1_500_000);
    world.put_photo(a, "k1", &photo);
    world.settle();
    for hostile in [
        Hostile::WrongBytes,
        Hostile::WrongSize,
        Hostile::MissingPart,
        Hostile::TooMany,
    ] {
        world.hostile = hostile;
        assert!(world.read_photo(b, "k1").is_err());
        world.transfer(b);
        // Another size may be another attachment's stream: the store is not blamed.
        let blamed = world.noticed(
            b,
            &Notice::AttachmentNotDownloaded {
                attachments: photo_ref(),
                reason: "addressMismatch",
            },
        );
        assert_eq!(blamed, hostile != Hostile::WrongSize, "{hostile:?}");
        assert_eq!(
            world.photo_state(b, "k1"),
            ContentState::Unavailable(Unavailable::NotFound),
            "{hostile:?}"
        );
        let (kind, _) = world.read_photo(b, "k1").unwrap_err();
        assert_eq!(kind, ErrorKind::AttachmentUnavailable, "{hostile:?}");
    }
    world.hostile = Hostile::No;
    world.transfer(b);
    assert_eq!(world.read_photo(b, "k1").unwrap(), photo);
}

/// A read while sync is stopped says `offline`; once sync runs it says `downloading`; a read
/// waits for no upload, and the host's wake-up time never stays in the past.
#[test]
fn a_read_says_offline_while_sync_cannot_run_and_its_download_goes_before_an_upload() {
    let (mut world, a, b) = two_devices();
    let photo = content(4, 3_000);
    world.put_photo(a, "k1", &photo);
    world.settle();
    // B stops: its read cannot be downloaded now.
    let now = world.now;
    host!(world, b, |h, db| h.stop(db, now)).unwrap();
    let (_, message) = world.read_photo(b, "k1").unwrap_err();
    assert!(message.contains("offline"), "{message}");
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.settle();
    assert_eq!(world.read_photo(b, "k1").unwrap(), photo);

    // B starts a large upload; a read of A's other content goes first, between its parts.
    let other = content(5, 2_000);
    world.put_photo(a, "k2", &other);
    world.settle();
    let big = content(6, 3 << 20);
    world.put_photo(b, "k3", &big);
    world.turn();
    let (_, message) = world.read_photo(b, "k2").unwrap_err();
    assert!(message.contains("downloading"), "{message}");
    world.transfer(b);
    world.settle();
    assert_eq!(world.read_photo(b, "k2").unwrap(), other);
    assert_eq!(world.photo_state(b, "k3"), ContentState::Local);
    let wakes = host!(world, b, |h, _db| Ok::<_, cairndb::Error>(h.wakes_at())).unwrap();
    assert!(
        wakes.is_none_or(|at| at > world.now),
        "{wakes:?} {}",
        world.now
    );
}

/// A read says `offline` once a download could not reach the relay, and again
/// `downloading` once the relay answers; a broken or resumed host makes reads say `offline`.
#[test]
fn a_read_says_offline_after_a_download_could_not_reach_the_relay() {
    let (mut world, a, b) = two_devices();
    let photo = content(7, 3_000);
    world.put_photo(a, "k1", &photo);
    world.settle();
    world.hostile = Hostile::Down;
    assert!(world.read_photo(b, "k1").is_err());
    world.settle();
    let (_, message) = world.read_photo(b, "k1").unwrap_err();
    assert!(message.contains("offline"), "{message}");
    world.hostile = Hostile::No;
    world.transfer(b);
    world.settle();
    assert_eq!(world.read_photo(b, "k1").unwrap(), photo);
    assert!(
        world.devices[b]
            .db()
            .release_attachment("items", "k1", "photo")
            .unwrap()
    );
    world.restart(b);
    let (_, message) = world.read_photo(b, "k1").unwrap_err();
    assert!(message.contains("offline"), "{message}");
}

/// A download begun, and never checked, for an attachment that names the same address with
/// another length (as a device that writes a false length would cause) never makes an honest
/// attachment tampered: not while the relay is down, not after a restart, and its download
/// starts again at the honest length.
#[test]
fn an_unchecked_download_at_another_length_never_makes_an_attachment_tampered() {
    let (mut world, a, b) = two_devices();
    let photo = content(8, 5_000);
    world.put_photo(a, "k1", &photo);
    world.settle();
    world.reopen(b, |dir| {
        let conn = rusqlite::Connection::open(dir.join("db.cairn")).unwrap();
        conn.execute_batch(
            "INSERT INTO cairn_contents (address, length, stored, own, remote)
             SELECT address, 1048630, 0, 0, 1 FROM cairn_attachments LIMIT 1",
        )
        .unwrap();
    });
    let now = world.now;
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.hostile = Hostile::Down;
    world.settle();
    assert_ne!(
        world.photo_state(b, "k1"),
        ContentState::Unavailable(Unavailable::Tampered)
    );
    let (kind, message) = world.read_photo(b, "k1").unwrap_err();
    assert_eq!(kind, ErrorKind::AttachmentUnavailable, "{message}");
    world.settle();
    world.restart(b);
    assert_ne!(
        world.photo_state(b, "k1"),
        ContentState::Unavailable(Unavailable::Tampered)
    );
    world.hostile = Hostile::No;
    world.settle();
    assert!(world.read_photo(b, "k1").is_err());
    world.transfer(b);
    world.settle();
    assert_eq!(world.read_photo(b, "k1").unwrap(), photo);
}

/// A relay whose `HEAD` says it holds more bytes than the blob's size is not asked again at
/// once, so it cannot keep the device busy; a request never answered is forgotten after its
/// deadline, reads say `offline` meanwhile, and a late answer is ignored.
#[test]
fn a_relay_that_answers_wrong_or_never_cannot_keep_transfers_busy_or_stuck() {
    let (mut world, a, b) = two_devices();
    let photo = content(9, 4_000);
    world.hostile = Hostile::PastEnd;
    world.put_photo(a, "k1", &photo);
    world.settle();
    // Past `retryLater`, A asks again, and waits again: a few `HEAD`s, not one per call.
    for _ in 0..130 {
        world.second();
    }
    world.settle();
    assert!(world.past_end_size > 0);
    assert!((1..=4).contains(&world.heads), "{}", world.heads);
    // A `HEAD` past the blob's end is not believed: no part is sent after it.
    assert_eq!(world.past_end_puts, 1);
    assert_eq!(world.photo_state(a, "k1"), ContentState::Uploading);
    world.hostile = Hostile::No;
    world.settle();
    assert_eq!(world.photo_state(a, "k1"), ContentState::Local);

    // B's download request goes unanswered.
    assert!(world.read_photo(b, "k1").is_err());
    let late = world.transfer_unanswered(b);
    let now = world.now + cairndb_deadline() + 1;
    world.now = now;
    host!(world, b, |h, db| h.tick(db, now)).unwrap();
    let (_, message) = world.read_photo(b, "k1").unwrap_err();
    assert!(message.contains("offline"), "{message}");
    // The answer that comes after the deadline is ignored.
    let id = late.id;
    let answer = world.blob(late);
    host!(world, b, |h, db| h.blob_answer(db, id, answer, now)).unwrap();
    assert_ne!(world.photo_state(b, "k1"), ContentState::Local);
    let (_, message) = world.read_photo(b, "k1").unwrap_err();
    assert!(message.contains("offline"), "{message}");
    let wakes = host!(world, b, |h, _db| Ok::<_, cairndb::Error>(h.wakes_at())).unwrap();
    assert!(wakes.is_some_and(|at| at > now), "{wakes:?}");
    world.transfer(b);
    world.settle();
    assert_eq!(world.read_photo(b, "k1").unwrap(), photo);
}

/// The host's deadline for a transfer's request, from `Transport::blob`'s docs.
fn cairndb_deadline() -> u64 {
    300_000
}

/// Content no record can show again is deleted (`spec/sync.md` section 7.10, "Deleting
/// content"): once the writes that put and replaced it are stable, each device asks the relay
/// to delete it, which marks it for after its grace period, and lets its own copy go. The
/// content the record shows now stays.
#[test]
fn content_no_record_can_show_again_is_deleted_once_its_writes_are_stable() {
    let (mut world, a, b) = two_devices();
    let first = content(9, 3_000);
    let second = content(10, 3_000);
    world.put_photo(a, "k1", &first);
    world.settle();
    let _ = world.read_photo(b, "k1");
    world.transfer(b);
    assert_eq!(world.read_photo(b, "k1").unwrap(), first);
    world.put_photo(a, "k1", &second);
    world.settle();
    let sync_id = world.devices[a].host.as_ref().unwrap().sync_id().unwrap();
    assert_eq!(world.relay.store().blob_marks(&sync_id).unwrap(), []);
    // Reports go round: the writes become stable, and both devices ask.
    world.report();
    world.settle();
    let marks = world.relay.store().blob_marks(&sync_id).unwrap();
    assert_eq!(marks.len(), 2, "{marks:?}");
    assert_eq!(marks[0].address, marks[1].address);
    assert!(
        world
            .relay
            .store()
            .blob(&sync_id, &marks[0].address)
            .unwrap()
            .is_some()
    );
    // Asked once: the next reports ask nothing more.
    world.report();
    assert_eq!(world.relay.store().blob_marks(&sync_id).unwrap(), marks);
    assert_eq!(world.read_photo(a, "k1").unwrap(), second);
    let _ = world.read_photo(b, "k1");
    world.transfer(b);
    assert_eq!(world.read_photo(b, "k1").unwrap(), second);
}

/// A host dropped without `stop` downloads nothing more: reads say `offline`, not
/// `downloading`.
#[test]
fn a_read_says_offline_once_its_host_is_dropped() {
    let (mut world, a, b) = two_devices();
    world.put_photo(a, "k1", &content(13, 3_000));
    world.settle();
    let (_, message) = world.read_photo(b, "k1").unwrap_err();
    assert!(message.contains("downloading"), "{message}");
    world.devices[b].host = None;
    let (_, message) = world.read_photo(b, "k1").unwrap_err();
    assert!(message.contains("offline"), "{message}");
}

/// An upload yields between its parts to a download a read asks for, and goes on from the
/// bytes the relay holds once the download is done.
#[test]
fn an_upload_yields_between_parts_to_a_download_and_goes_on() {
    let (mut world, a, b) = two_devices();
    let other = content(14, 2_000);
    world.put_photo(a, "k1", &other);
    world.settle();
    let big = content(15, 3 << 20);
    world.put_photo(b, "k2", &big);
    world.put_offsets.clear();
    let now = world.now;
    host!(world, b, |h, db| h.sync_now(db, now)).unwrap();
    let mut first_part = None;
    // B's messages go; its `HEAD` is answered, then its first part is out.
    while first_part.is_none() {
        let request = world.devices[b].wire.borrow_mut().blobs.pop_front();
        let Some(request) = request else {
            world.turn();
            continue;
        };
        if matches!(request.blob, Blob::PutPart { .. }) {
            first_part = Some(request);
        } else {
            let id = request.id;
            let answer = world.blob(request);
            host!(world, b, |h, db| h.blob_answer(db, id, answer, now)).unwrap();
        }
    }
    // A read asks for A's photo while the part is out.
    assert!(world.read_photo(b, "k1").is_err());
    let request = first_part.unwrap();
    let id = request.id;
    let answer = world.blob(request);
    host!(world, b, |h, db| h.blob_answer(db, id, answer, now)).unwrap();
    let next = world.devices[b]
        .wire
        .borrow_mut()
        .blobs
        .pop_front()
        .unwrap();
    assert!(matches!(next.blob, Blob::GetPart { .. }), "{next:?}");
    let id = next.id;
    let answer = world.blob(next);
    host!(world, b, |h, db| h.blob_answer(db, id, answer, now)).unwrap();
    assert_eq!(world.read_photo(b, "k1").unwrap(), other);
    world.settle();
    // Each part went once, in order: the upload went on from the relay's bytes.
    let parts: Vec<u64> = (0..4).map(|i| i << 20).collect();
    assert_eq!(world.put_offsets, parts);
    assert_eq!(world.photo_state(b, "k2"), ContentState::Local);
}

/// A download's wait that ends while an upload's request is out is forgotten: the host's
/// wake-up time does not stay in the past.
#[test]
fn a_wait_that_ends_while_a_transfer_is_out_moves_the_wake_up_on() {
    let (mut world, a, b) = two_devices();
    world.put_photo(a, "k1", &content(16, 3_000));
    world.settle();
    world.hostile = Hostile::Down;
    assert!(world.read_photo(b, "k1").is_err());
    world.transfer(b);
    world.hostile = Hostile::No;
    // B's upload starts and its request stays out.
    let photo = content(17, 3_000);
    let db = world.devices[b].db();
    let prepared = db
        .prepare_attachment("items", "image/png", photo.len() as u64, photo.as_slice())
        .unwrap();
    db.write(|tx| tx.put_attachment("items", "k1", Some("other"), &prepared))
        .unwrap();
    let now = world.now;
    host!(world, b, |h, db| h.tick(db, now)).unwrap();
    let out = world.devices[b].wire.borrow_mut().blobs.pop_front();
    assert!(matches!(out.map(|r| r.blob), Some(Blob::Head)));
    let now = world.now + 61_000;
    world.now = now;
    host!(world, b, |h, db| h.tick(db, now)).unwrap();
    let wakes = host!(world, b, |h, _db| Ok::<_, cairndb::Error>(h.wakes_at())).unwrap();
    assert!(wakes.is_some_and(|at| at > now), "{wakes:?} {now}");
}

/// An upload whose `HEAD` the relay keeps refusing waits on its own: a newer upload goes on
/// meanwhile, and the refused one goes once the relay answers.
#[test]
fn an_upload_the_relay_keeps_refusing_holds_back_no_newer_one() {
    let (mut world, a, _) = two_devices();
    world.hostile = Hostile::RefuseOneHead;
    world.put_photo(a, "k1", &content(18, 3_000));
    world.settle();
    world.put_photo(a, "k2", &content(19, 3_000));
    world.settle();
    assert_eq!(world.photo_state(a, "k1"), ContentState::Uploading);
    assert_eq!(world.photo_state(a, "k2"), ContentState::Local);
    world.hostile = Hostile::No;
    for _ in 0..61 {
        world.second();
    }
    world.settle();
    assert_eq!(world.photo_state(a, "k1"), ContentState::Local);
}

/// Content prepared while a host syncs the database is padded at least to sync's
/// `paddingMinimum`, whatever the prepare's own (`spec/encryption.md` section 11).
#[test]
fn content_prepared_while_syncing_is_padded_at_least_as_sync_says() {
    let mut options = options();
    options.padding_minimum = 1 << 16;
    let mut world = World::new(options);
    let a = world.add('A');
    world.create(a);
    world.settle();
    world.put_photo(a, "k1", b"abc");
    world.settle();
    assert_eq!(world.photo_state(a, "k1"), ContentState::Local);
    assert!(world.last_put_size >= 1 << 16, "{}", world.last_put_size);
    // In a later opening, content prepared before a host is made is padded the same way:
    // the file keeps the minimum.
    {
        let device = &mut world.devices[a];
        device.host = None;
        device.db.take().unwrap().close().unwrap();
        device.db = Some(open(&device.dir, &device.record, device.zeros));
    }
    world.put_photo(a, "k2", b"de");
    world.restart(a);
    world.settle();
    assert_eq!(world.photo_state(a, "k2"), ContentState::Local);
    assert!(world.last_put_size >= 1 << 16, "{}", world.last_put_size);
}

/// The status counts the content this device must still upload (`pendingAttachments`).
#[test]
fn the_status_counts_the_uploads_left() {
    let (mut world, a, _) = two_devices();
    world.hostile = Hostile::Down;
    world.put_photo(a, "k1", &content(20, 3_000));
    world.settle();
    let pending = world.devices[a].status().unwrap().pending_attachments;
    assert_eq!(pending.streams, 1);
    assert!(pending.bytes > 3_000, "{pending:?}");
    world.hostile = Hostile::No;
    let now = world.now;
    host!(world, a, |h, db| h.sync_now(db, now)).unwrap();
    world.settle();
    let status = world.devices[a].status().unwrap();
    assert_eq!(status.pending_attachments.streams, 0);
    assert_eq!(status.pending_attachments.bytes, 0);
}

/// Refusals for the same reason make one notice naming every attachment, until the app
/// clears it.
#[test]
fn refusals_for_one_reason_make_one_notice() {
    let (mut world, a, _) = two_devices();
    world.hostile = Hostile::TooLarge;
    world.put_photo(a, "k1", &content(21, 3_000));
    world.settle();
    world.put_photo(a, "k2", &content(22, 3_000));
    world.settle();
    let notices = world.devices[a].status().unwrap().notices;
    let refused: Vec<_> = notices
        .iter()
        .filter(|n| matches!(n, Notice::AttachmentNotUploaded { .. }))
        .collect();
    assert_eq!(
        refused,
        [&Notice::AttachmentNotUploaded {
            attachments: vec![
                AttachmentRef::new("items", "k1", "photo"),
                AttachmentRef::new("items", "k2", "photo"),
            ],
            reason: "tooLarge",
        }]
    );
    let now = world.now;
    host!(world, a, |h, db| h.clear_notices(db, now)).unwrap();
    let notices = world.devices[a].status().unwrap().notices;
    assert!(
        !notices
            .iter()
            .any(|n| matches!(n, Notice::AttachmentNotUploaded { .. }))
    );
}
