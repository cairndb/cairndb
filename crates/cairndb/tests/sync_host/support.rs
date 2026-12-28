//! What the devices are made of: their folders, key stores, side of the network and
//! platform, the relay's store in memory, and the checks the tests share.

use super::crash;
use super::*;

use cairndb_sync::batch::Header;

pub(crate) const ORIGIN: &str = "https://relay.example.org";
pub(crate) const KEYS: [&str; 5] = ["k1", "k2", "k3", "k4", "k5"];

pub(crate) struct TempDir(pub(crate) PathBuf);

impl TempDir {
    pub(crate) fn new(tag: &str) -> Self {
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
        if std::thread::panicking() {
            return;
        }
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A key store in memory, kept across a device's restarts. It can be made to fail.
#[derive(Default)]
pub(crate) struct MemoryKeys(
    pub(crate) Mutex<BTreeMap<Vec<u8>, [u8; 32]>>,
    Mutex<Option<usize>>,
);

impl MemoryKeys {
    /// The `put` after the next `puts` fails, once.
    pub(crate) fn fail_after(&self, puts: usize) {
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
        crash::still_runs()?;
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
        crash::still_runs()?;
        self.0.lock().unwrap().remove(identifier);
        Ok(())
    }
}

/// A key store that fails every call, for a step that must not use one.
pub(crate) struct Untouched;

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

pub(crate) fn untouched() -> cairndb::Error {
    cairndb::Error::new(ErrorKind::Storage, "the key store was used")
}

/// A device's side of the network, as its transport leaves it.
#[derive(Default)]
pub(crate) struct Wire {
    /// The host asked to connect.
    pub(crate) connect: bool,
    /// The connection is open.
    pub(crate) open: bool,
    /// The host closed the connection.
    pub(crate) closed: bool,
    pub(crate) up: VecDeque<Vec<u8>>,
    pub(crate) blobs: VecDeque<BlobRequest>,
}

pub(crate) struct Pipe(pub(crate) Rc<RefCell<Wire>>);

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
pub(crate) struct Store {
    pub(crate) inner: MemoryStore,
    pub(crate) pruned: Pruned,
    pub(crate) changed: Rc<RefCell<Changed>>,
}

/// What the relay serves in place of what it stored.
#[derive(Default)]
pub(crate) struct Changed {
    /// The header of the current snapshot.
    pub(crate) snapshot: Option<Vec<u8>>,
    /// The header of the last snapshot, where none is current.
    pub(crate) last_snapshot: Option<Vec<u8>>,
    /// Batches, by device id and number.
    pub(crate) batches: BTreeMap<(DeviceId, u64), Vec<u8>>,
    /// The device whose grants the relay lost.
    pub(crate) no_grants_to: Option<Fingerprint>,
    /// The relay was put back to a state before this batch, and those after it, came.
    pub(crate) lost_from: Option<(DeviceId, u64)>,
}

/// The highest batch number deleted per device id, once the test deletes some.
pub(crate) type Pruned = Rc<RefCell<Option<BTreeMap<DeviceId, u64>>>>;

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

    fn snapshot(&self, sync_id: &SyncId) -> Result<Option<Vec<u8>>, Infallible> {
        match &self.changed.borrow().snapshot {
            Some(header) => Ok(Some(header.clone())),
            None => self.inner.snapshot(sync_id),
        }
    }

    fn snapshots(&self, sync_id: &SyncId) -> Result<Vec<StoredSnapshot>, Infallible> {
        let mut kept = self.inner.snapshots(sync_id)?;
        if let Some((last, changed)) = kept
            .last_mut()
            .zip(self.changed.borrow().last_snapshot.clone())
        {
            last.header = changed;
        }
        Ok(kept)
    }

    fn grant_hashes(
        &self,
        sync_id: &SyncId,
        recipient: &Fingerprint,
    ) -> Result<Vec<Hash>, Infallible> {
        if self.changed.borrow().no_grants_to == Some(*recipient) {
            return Ok(Vec::new());
        }
        self.inner.grant_hashes(sync_id, recipient)
    }

    fn batch_heads(&self, sync_id: &SyncId) -> Result<BTreeMap<DeviceId, u64>, Infallible> {
        let mut heads = self.inner.batch_heads(sync_id)?;
        if let Some((id, from)) = self.changed.borrow().lost_from {
            heads.entry(id).and_modify(|n| *n = (*n).min(from - 1));
        }
        Ok(heads)
    }

    fn batch(
        &self,
        sync_id: &SyncId,
        device_id: &DeviceId,
        number: u64,
    ) -> Result<Option<Vec<u8>>, Infallible> {
        let deleted = self.pruned.borrow();
        let deleted = deleted.as_ref().and_then(|deleted| deleted.get(device_id));
        if deleted.is_some_and(|deleted| number <= *deleted) {
            return Ok(None);
        }
        self.inner.batch(sync_id, device_id, number)
    }

    fn batches_from(
        &self,
        sync_id: &SyncId,
        device_id: &DeviceId,
        from: u64,
        most: (usize, usize),
    ) -> Result<Vec<Vec<u8>>, Infallible> {
        let mut batches = self.inner.batches_from(sync_id, device_id, from, most)?;
        let lost = self.changed.borrow().lost_from;
        if let Some((_, lost)) = lost.filter(|(id, _)| id == device_id) {
            batches.retain(|batch| Header::read(batch).unwrap().number < lost);
        }
        for batch in &mut batches {
            let number = Header::read(batch).unwrap().number;
            if let Some(changed) = self.changed.borrow().batches.get(&(*device_id, number)) {
                batch.clone_from(changed);
            }
        }
        Ok(batches)
    }

    pass! {
        fn database(&self, sync_id: &SyncId) -> Option<DatabaseRecord>;
        fn low_cutoff(&self, sync_id: &SyncId, signer: &Fingerprint) -> Option<LowCutoff>;
        fn databases_of(&self, identity: &Fingerprint) -> Vec<SyncId>;
        fn admitted(&self, admission: &Hash) -> u64;
        fn account(&self, account: &Hash) -> AccountRecord;
        fn is_dropped(&self, sync_id: &SyncId) -> bool;
        fn entries(&self, sync_id: &SyncId) -> Vec<StoredEntry>;
        fn grant_count(&self, sync_id: &SyncId, recipient: &Fingerprint) -> u64;
        fn grant_count_in_epoch(&self, sync_id: &SyncId, recipient: &Fingerprint, epoch: u32) -> u64;
        fn grant(&self, sync_id: &SyncId, hash: &Hash) -> Option<Vec<u8>>;
        fn used(&self, sync_id: &SyncId) -> u64;
        fn reports(&self, sync_id: &SyncId) -> Reports;
        fn report_count(&self, sync_id: &SyncId) -> u64;
        fn blob(&self, sync_id: &SyncId, address: &Hash) -> Option<BlobInfo>;
        fn read_blob(&self, sync_id: &SyncId, address: &Hash, start: u64, length: usize) -> Vec<u8>;
        fn sessions_after(&self, time: u64) -> Vec<Hash>;
        fn session(&self, token_hash: &Hash) -> Option<SessionRecord>;
        fn mailbox_created(&self, mailbox: &[u8; 16]) -> Option<u64>;
        fn oldest_mailbox(&self) -> Option<u64>;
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
        fn set_account_limit(&mut self, account: &Hash, limit: Option<u64>) -> ();
        fn set_account_reserve(&mut self, account: &Hash, reserve: Reserve) -> ();
        fn drop_account(&mut self, account: &Hash) -> Vec<SyncId>;
        fn purge_dropped(&mut self) -> bool;
        fn put_entry(&mut self, sync_id: &SyncId, entry: StoredEntry) -> ();
        fn put_grant(&mut self, sync_id: &SyncId, recipient: &Fingerprint, epoch: u32, grant: &[u8]) -> bool;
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
        fn put_low_cutoff(
            &mut self,
            sync_id: &SyncId,
            signer: &Fingerprint,
            cutoff: LowCutoff
        ) -> ();
        fn forget_low_cutoff(&mut self, sync_id: &SyncId, signer: &Fingerprint) -> ();
    }
}

pub(crate) fn schema() -> Schema {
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
pub(crate) struct Zeros<P>(pub(crate) P, pub(crate) Arc<AtomicBool>);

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
        crash::still_runs()?;
        self.0.store_write_number(device, number)
    }
    fn compare_and_set_write_number(
        &self,
        device: &[u8; 16],
        expected: u64,
        number: u64,
    ) -> cairndb::Result<bool> {
        crash::still_runs()?;
        self.0
            .compare_and_set_write_number(device, expected, number)
    }
    fn create_write_number(&self, device: &[u8; 16], number: u64) -> cairndb::Result<bool> {
        crash::still_runs()?;
        self.0.create_write_number(device, number)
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
pub(crate) fn open(dir: &TempDir, record: &Path, zeros: bool, schemas: &[Schema]) -> Database {
    let flag = Arc::new(AtomicBool::new(false));
    let platform = Zeros(SystemPlatform::new(record).unwrap(), flag.clone());
    let db = Database::open(
        Location::File(&dir.0.join("db.cairn")),
        "test",
        schemas,
        Box::new(platform),
    )
    .unwrap();
    flag.store(zeros, Ordering::Relaxed);
    db
}

/// One device: its folder, database, host, key store and side of the network.
pub(crate) struct Device {
    pub(crate) name: char,
    pub(crate) db: Option<Database>,
    pub(crate) host: Option<SyncHost>,
    pub(crate) keys: Arc<MemoryKeys>,
    pub(crate) wire: Rc<RefCell<Wire>>,
    /// Messages from the relay; an empty one says the relay closed the connection.
    pub(crate) down: VecDeque<Vec<u8>>,
    pub(crate) offline: bool,
    /// It recovers with the words: a crash counts before its database syncs too.
    pub(crate) recovers: bool,
    /// Milliseconds by which its clock is ahead of the world's.
    pub(crate) clock_ahead: i64,
    pub(crate) updates: Vec<HostUpdate>,
    /// Its platform gives zeros for random bytes.
    pub(crate) zeros: bool,
    /// Where its platform keeps the records outside the file.
    pub(crate) record: PathBuf,
    /// Its app's list of schema versions, from the next time it opens its file.
    pub(crate) schemas: Vec<Schema>,
    /// The most memory its host took for one message from the relay.
    pub(crate) peak: usize,
    /// Last, so that it goes after the database in it is closed: Windows removes no open file.
    pub(crate) dir: TempDir,
}

impl Device {
    pub(crate) fn new(name: char, zeros: bool) -> Self {
        let dir = TempDir::new(&name.to_string());
        let record = dir.0.join("device");
        let schemas = vec![schema()];
        let db = open(&dir, &record, zeros, &schemas);
        Self {
            peak: 0,
            schemas,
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
            recovers: false,
            clock_ahead: 0,
            updates: Vec::new(),
        }
    }

    pub(crate) fn new_sync(&self, options: SyncOptions) -> NewSync<'static> {
        NewSync {
            origin: ORIGIN,
            options,
            key_store: self.keys.clone(),
            transport: Box::new(Pipe(self.wire.clone())),
            allow_plain_on_disk: true,
        }
    }

    pub(crate) fn db(&mut self) -> &mut Database {
        self.db.as_mut().unwrap()
    }

    pub(crate) fn status(&self) -> Option<cairndb::sync::Status> {
        self.host.as_ref()?.status()
    }

    pub(crate) fn records(&self) -> Vec<Option<cairndb::Record>> {
        let db = self.db.as_ref().unwrap();
        KEYS.iter()
            .map(|key| db.get("items", key).unwrap())
            .collect()
    }
}

pub(crate) fn last(world: &World, at: usize, pairing: PairingId) -> Option<PairingUpdate> {
    world.devices[at]
        .updates
        .iter()
        .rev()
        .find_map(|u| match u {
            HostUpdate::Pairing { pairing: p, update } if *p == pairing => Some(update.clone()),
            _ => None,
        })
}

pub(crate) fn asked(world: &World, at: usize, pairing: PairingId) -> bool {
    matches!(
        last(world, at, pairing),
        Some(PairingUpdate::AsksToJoin { .. })
    )
}

/// Puts the database files of folder `from` in folder `to`, in place of the ones there.
pub(crate) fn copy_files(from: &PathBuf, to: &PathBuf) {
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

pub(crate) fn fingerprint(world: &World, at: usize) -> [u8; 32] {
    own_fingerprint(world, at).unwrap()
}

/// The fingerprint of device `at`'s keys, once its list holds them.
pub(crate) fn own_fingerprint(world: &World, at: usize) -> Option<[u8; 32]> {
    let status = world.devices[at].status()?;
    let own = status.devices.iter().find(|d| d.this_device)?;
    Some(own.fingerprint)
}

pub(crate) fn assert_same_records(world: &World, devices: &[usize]) {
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

pub(crate) fn options() -> SyncOptions {
    let mut options = SyncOptions::default();
    options.batch_window = 0;
    options.report_interval = 60_000;
    options
}

/// No two devices hold different batches under one device id and number, and none has seen
/// a batch conflict or an equivocation, or shows an error.
pub(crate) fn assert_no_fork(world: &World, devices: &[usize]) {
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
pub(crate) fn assert_same_log(world: &World, devices: &[usize]) {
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
pub(crate) fn batches_under(world: &World, at: usize, id: DeviceId) -> Vec<u64> {
    let db = world.devices[at].db.as_ref().unwrap();
    db.read_sync()
        .unwrap()
        .batches
        .iter()
        .filter(|batch| batch.device == id)
        .map(|batch| batch.number)
        .collect()
}
