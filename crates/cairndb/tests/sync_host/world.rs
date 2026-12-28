//! The world the tests run in: the relay and the devices, and the network between them.

use super::crash::Crash;
use super::*;

use cairndb::attachments::Attachments;

pub(crate) struct World {
    pub(crate) relay: Relay<Store>,
    /// What the relay acts as if it deleted.
    pub(crate) pruned: Pruned,
    /// What it serves in place of what it stored.
    pub(crate) changed: Rc<RefCell<Changed>>,
    /// Snapshot contents it serves without having stored them, by address.
    pub(crate) changed_blobs: BTreeMap<[u8; 32], Vec<u8>>,
    pub(crate) devices: Vec<Device>,
    pub(crate) options: SyncOptions,
    pub(crate) now: u64,
    /// The identity's seeds, as the recovery words give them.
    pub(crate) identity: Seeds,
    pub(crate) step: u64,
    /// How often [`World::write`] updated each record: each adds 1 to its `stock`.
    pub(crate) updates: BTreeMap<&'static str, i64>,
    /// The same, by the device that made them.
    pub(crate) updates_by: BTreeMap<(usize, &'static str), i64>,
    /// Each update that [`World::write`] made: the device, the record's key, and what the
    /// device held before it.
    pub(crate) updates_saw: Vec<(usize, &'static str, BTreeMap<DeviceId, u64>)>,
    /// Logins and reports each device sent, in order.
    pub(crate) signed: Vec<Signed>,
    /// How the relay's blob answers go wrong, for the hostile store tests.
    pub(crate) hostile: Hostile,
    /// Where each attachment upload's part started, in order.
    pub(crate) put_offsets: Vec<u64>,
    /// How many `HEAD`s a [`Hostile::PastEnd`] relay answered, and the size it gives.
    pub(crate) heads: u64,
    pub(crate) past_end_size: u64,
    /// How many parts a [`Hostile::PastEnd`] relay was sent.
    pub(crate) past_end_puts: u64,
    /// The blob a [`Hostile::RefuseOneHead`] relay refuses.
    pub(crate) refused: Option<[u8; 32]>,
    /// The size of the last attachment blob a part was uploaded of, and its address.
    pub(crate) last_put_size: u64,
    pub(crate) last_put: [u8; 32],
    /// What every request for a part of these blobs is answered; `None`: never.
    pub(crate) bad_parts: BTreeMap<[u8; 32], Option<BlobAnswer>>,
    /// What every other request for these blobs is answered: uploads and deletions.
    pub(crate) bad_blobs: BTreeMap<[u8; 32], BlobAnswer>,
    /// What every part put of these blobs is answered, and how many were.
    pub(crate) bad_puts: BTreeMap<[u8; 32], BlobAnswer>,
    pub(crate) puts_refused: usize,
    /// What every `DELETE` is answered, if not by the relay.
    pub(crate) bad_deletes: Option<BlobAnswer>,
    /// How many first parts a [`Hostile::AnySize`] relay gave.
    pub(crate) first_parts: usize,
    /// A device that hears no more once it shows the photo of `k1` while it still joins.
    pub(crate) stop_joining: Option<usize>,
    /// A device whose batches are lost on their way to the relay.
    pub(crate) lose_batches_of: Option<usize>,
    /// A device that never hears what the relay answered to its batches.
    pub(crate) lose_answers_of: Option<usize>,
    /// A device that is told that its batches are refused, though the relay stores them.
    pub(crate) lie_about_batches_of: Option<usize>,
    /// A device whose entries that remove a device are lost on their way to the relay.
    pub(crate) lose_removals_of: Option<usize>,
    /// A device whose snapshot downloads never end.
    pub(crate) endless_snapshots_of: Option<usize>,
    /// A device whose app ends at one of its next commits, while it takes in what comes.
    pub(crate) crash: Option<Crash>,
    /// The devices' storage may fail: a host's call that says so is no fault.
    pub(crate) storage_fails: bool,
    /// The parts of content asked for, by device and address, in order.
    pub(crate) parts_asked: Vec<(usize, [u8; 32])>,
    /// How often a snapshot's content was asked for.
    pub(crate) snapshots_asked: u32,
    /// The device whose `DELETE`s are held, unanswered, in [`World::held_deletes`].
    pub(crate) hold_deletes_of: Option<usize>,
    /// A device whose requests for parts of content are held in `held_part`, not answered.
    pub(crate) hold_parts_of: Option<usize>,
    pub(crate) held_part: Option<BlobRequest>,
    pub(crate) held_deletes: Vec<BlobRequest>,
    /// The bytes every device sent and was sent.
    pub(crate) traffic: Traffic,
}

/// How the relay's answers to attachment requests go wrong.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Hostile {
    /// They do not.
    #[default]
    No,
    /// A download's bytes, or a snapshot's, have one bit changed.
    WrongBytes,
    /// A download says the blob is one byte longer.
    WrongSize,
    /// A download's second answer skips 1,000 bytes of the blob.
    MissingPart,
    /// A download's answer holds one byte more than asked.
    TooMany,
    /// A download's answer holds 100 bytes, whatever was asked.
    FewBytes,
    /// The relay has the first part of a download, and then says it holds no such blob; of a
    /// snapshot, the connection breaks before the end.
    GoneAfterOne,
    /// Every attachment request fails, as a network that is down.
    Down,
    /// A `HEAD` says the relay holds more bytes than the blob's size; a part fails.
    PastEnd,
    /// Every `HEAD` of the first blob asked is refused.
    RefuseOneHead,
    /// Every part put is refused with `tooLarge`.
    TooLarge,
    /// A download's first part comes at whatever size was asked for; any other is refused.
    AnySize,
    /// The relay takes every part of an upload but the last, and has none at the next `HEAD`.
    LosesParts,
    /// The relay refuses the last part of an upload, and then says at `HEAD` that it holds a blob
    /// of another size.
    OtherSizeAfter,
    /// The relay refuses the parts of an upload with `addressMismatch` and `internal` in turn, and
    /// has none at `HEAD`.
    RefusesInTurn,
}

/// A login or a report a device sent, with the keys it was under.
#[derive(Debug)]
pub(crate) struct Signed {
    pub(crate) at: usize,
    /// A login's signer, or a report's fingerprint.
    pub(crate) fingerprint: Fingerprint,
    pub(crate) report: bool,
}

/// What a copy of a database file has of the record outside the file.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RecordOfCopy {
    /// None: another machine.
    None,
    /// The same one: the same machine and user.
    Shared,
    /// Its own copy: a machine copied or rolled back with all it keeps.
    Copied,
}

/// Whether a message appends an entry that removes a device.
fn removes_a_device(body: Body) -> bool {
    let Body::AppendEntries { entries, .. } = body else {
        return false;
    };
    let mut entries = entries.iter().filter_map(|entry| Entry::decode(entry).ok());
    entries.any(|entry| matches!(entry.body().kind, Kind::RemoveDevice { .. }))
}

/// The relay's answer to a `putBatches`, changed to say that it took none.
fn say_refused(output: &mut Output) {
    let Output::Send { message, .. } = output else {
        return;
    };
    let decoded = Message::decode(message).unwrap();
    if let Body::Results { mut results } = decoded.body {
        for outcome in &mut results {
            outcome.code = ErrorCode::Internal.code();
            outcome.value = cairndb_sync::protocol::Value::Null;
        }
        *message = Message::new(decoded.request_id, Body::Results { results }).encode();
    }
}

impl World {
    pub(crate) fn new(options: SyncOptions) -> Self {
        let pruned = Pruned::default();
        let changed = Rc::<RefCell<Changed>>::default();
        Self {
            pruned: pruned.clone(),
            changed: changed.clone(),
            changed_blobs: BTreeMap::new(),
            relay: Relay::new(
                Settings::new(ORIGIN),
                Store {
                    inner: MemoryStore::new(),
                    pruned: pruned.clone(),
                    changed,
                },
            ),
            devices: Vec::new(),
            options,
            now: 1_000_000,
            identity: Seeds::generate(&OsRandom).unwrap(),
            step: 0,
            updates: BTreeMap::new(),
            updates_by: BTreeMap::new(),
            updates_saw: Vec::new(),
            signed: Vec::new(),
            hostile: Hostile::No,
            put_offsets: Vec::new(),
            heads: 0,
            past_end_size: 0,
            past_end_puts: 0,
            refused: None,
            last_put_size: 0,
            last_put: [0; 32],
            bad_parts: BTreeMap::new(),
            bad_blobs: BTreeMap::new(),
            bad_puts: BTreeMap::new(),
            puts_refused: 0,
            bad_deletes: None,
            first_parts: 0,
            stop_joining: None,
            lose_batches_of: None,
            lose_answers_of: None,
            lie_about_batches_of: None,
            lose_removals_of: None,
            endless_snapshots_of: None,
            crash: None,
            storage_fails: false,
            parts_asked: Vec::new(),
            snapshots_asked: 0,
            hold_deletes_of: None,
            held_deletes: Vec::new(),
            hold_parts_of: None,
            held_part: None,
            traffic: Traffic::default(),
        }
    }

    /// The relay's operator puts a backup of its store back, and every connection ends.
    pub(crate) fn restore_relay(&mut self, backup: MemoryStore) {
        self.restart_relay(backup, Settings::new(ORIGIN));
    }

    /// The relay starts again with `store` and `settings`, and every device online connects anew.
    pub(crate) fn restart_relay(&mut self, backup: MemoryStore, settings: Settings) {
        let store = Store {
            inner: backup,
            pruned: self.pruned.clone(),
            changed: self.changed.clone(),
        };
        self.relay = Relay::new(settings, store);
        for at in 0..self.devices.len() {
            if !self.devices[at].offline && self.devices[at].host.is_some() {
                self.lose_network(at);
                self.regain_network(at);
            }
        }
    }

    /// Notes a login or a report device `at` sends.
    pub(crate) fn note_signed(&mut self, at: usize, bytes: &[u8]) {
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
        self.signed.push(Signed {
            at,
            fingerprint,
            report,
        });
    }

    /// The time on device `at`'s clock.
    pub(crate) fn clock(&self, at: usize) -> u64 {
        self.now.saturating_add_signed(self.devices[at].clock_ahead)
    }

    /// A new device with an empty database. Returns its place.
    pub(crate) fn add(&mut self, name: char) -> usize {
        self.devices.push(Device::new(name, false));
        self.devices.len() - 1
    }

    /// A new device whose platform gives zeros for random bytes.
    pub(crate) fn add_zeros(&mut self, name: char) -> usize {
        self.devices.push(Device::new(name, true));
        self.devices.len() - 1
    }

    /// Device `from`'s database file is copied, while it is closed, to a new device `name`
    /// that shares its key store (one machine, one keychain) but not its record of write
    /// numbers. Both open their file and resume their host, not started. Returns the copy.
    pub(crate) fn copy(&mut self, from: usize, name: char) -> usize {
        self.copy_with(from, name, RecordOfCopy::None)
    }

    /// As [`World::copy`], and the copy shares the record outside the file too: two copies on
    /// one machine, under one user.
    pub(crate) fn copy_sharing_record(&mut self, from: usize, name: char) -> usize {
        self.copy_with(from, name, RecordOfCopy::Shared)
    }

    /// As [`World::copy`], and the copy has a copy of the record outside the file: the whole
    /// machine was copied, or rolled back.
    pub(crate) fn copy_machine(&mut self, from: usize, name: char) -> usize {
        self.copy_with(from, name, RecordOfCopy::Copied)
    }

    fn copy_with(&mut self, from: usize, name: char, record: RecordOfCopy) -> usize {
        let to = self.add(name);
        if record == RecordOfCopy::Shared {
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
        if record == RecordOfCopy::Copied {
            let (from, to) = (&self.devices[from].record, &self.devices[to].record);
            std::fs::create_dir_all(to).unwrap();
            for file in std::fs::read_dir(from).unwrap() {
                let file = file.unwrap();
                std::fs::copy(file.path(), to.join(file.file_name())).unwrap();
            }
        }
        self.devices[to].keys = self.devices[from].keys.clone();
        let options = self.options;
        for at in [from, to] {
            let device = &mut self.devices[at];
            device.db = Some(open(
                &device.dir,
                &device.record,
                device.zeros,
                &device.schemas,
            ));
            let transport = Box::new(Pipe(device.wire.clone()));
            let keys = device.keys.clone();
            let host = SyncHost::resume(device.db(), options, keys, transport, true).unwrap();
            device.host = Some(host.expect("the database synced before"));
        }
        to
    }

    /// Device `at` creates the database, with what it wrote before.
    pub(crate) fn create(&mut self, at: usize) {
        let options = self.options;
        let device = &mut self.devices[at];
        let new = device.new_sync(options);
        let identity = PrivateKeys::from_seeds(&self.identity);
        let host = SyncHost::create(device.db.as_mut().unwrap(), new, &identity, None).unwrap();
        device.host = Some(host);
        let now = self.now;
        host!(self, at, |h, db| h.start(db, now)).unwrap();
    }

    pub(crate) fn write(&mut self, at: usize, n: usize) {
        for i in 0..n {
            let _ = i;
            let key = KEYS[self.step as usize % KEYS.len()];
            let name = format!("{}{}", self.devices[at].name, self.step);
            let db = self.devices[at].db();
            let exists = db.get("items", key).unwrap().is_some();
            let saw = db.version_vector().unwrap();
            db.write(|tx| {
                if exists {
                    let change = BTreeMap::from([("name".to_owned(), Value::from(name.as_str()))]);
                    tx.update("items", key, &change)?;
                    // A write taken in twice shows.
                    tx.add("items", key, "stock", &Value::from(1))?;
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
            if exists {
                *self.updates.entry(key).or_default() += 1;
                *self.updates_by.entry((at, key)).or_default() += 1;
                self.updates_saw.push((at, key, saw));
            }
            self.step += 1;
        }
        let clock = self.clock(at);
        if self.devices[at].host.is_some() {
            host!(self, at, |h, db| h.local_writes(db, clock)).unwrap();
        }
    }

    /// One write to a record that exists, with 40 KB in it.
    pub(crate) fn write_long(&mut self, at: usize, key: &'static str) {
        self.devices[at]
            .db()
            .write(|tx| {
                let name = Value::from("x".repeat(40_000).as_str());
                tx.update("items", key, &BTreeMap::from([("name".to_owned(), name)]))?;
                tx.add("items", key, "stock", &Value::from(1))
            })
            .unwrap();
        *self.updates.entry(key).or_default() += 1;
        *self.updates_by.entry((at, key)).or_default() += 1;
        let clock = self.clock(at);
        host!(self, at, |h, db| h.local_writes(db, clock)).unwrap();
    }

    /// Device `at` restarts: its connection drops, its database file closes and opens again,
    /// and its host resumes from what it kept.
    pub(crate) fn restart(&mut self, at: usize) {
        let device = &mut self.devices[at];
        device.host = None;
        device.db.take().unwrap().close().unwrap();
        self.start_again(at);
    }

    /// Device `at`, whose app ended, opens its database file, and its host resumes.
    pub(crate) fn start_again(&mut self, at: usize) {
        let now = self.now;
        let options = self.options;
        self.relay.close(at as u64, now);
        let device = &mut self.devices[at];
        *device.wire.borrow_mut() = Wire::default();
        device.down.clear();
        device.db = Some(open(
            &device.dir,
            &device.record,
            device.zeros,
            &device.schemas,
        ));
        let transport = Box::new(Pipe(device.wire.clone()));
        let keys = device.keys.clone();
        let host = SyncHost::resume(device.db(), options, keys, transport, true).unwrap();
        // One that never kept the join has nothing to resume.
        device.host = host;
        if self.devices[at].host.is_some() {
            let clock = self.clock(at);
            host!(self, at, |h, db| h.start(db, clock)).unwrap();
        }
    }

    /// Device `at`'s database file, copied while it is closed (a backup); the device opens it
    /// again and resumes its host, not started.
    pub(crate) fn backup(&mut self, at: usize) -> TempDir {
        let backup = TempDir::new("backup");
        self.reopen(at, |dir| copy_files(dir, &backup.0));
        backup
    }

    /// As [`World::backup`], for a device whose host the test took: it is given back after.
    pub(crate) fn backup_closed(&mut self, at: usize, host: Option<SyncHost>) -> TempDir {
        self.devices[at].host = host;
        self.backup(at)
    }

    /// Device `at`'s database file is put back as `backup` held it, while it is closed; the
    /// device opens it and resumes its host, not started. The record outside the file stays.
    pub(crate) fn restore(&mut self, at: usize, backup: &TempDir) {
        self.reopen(at, |dir| copy_files(&backup.0, dir));
    }

    /// A new device `name` on device `like`'s machine: `backup` put back in another folder,
    /// with `like`'s key store and record outside the file. Its host resumes, not started.
    pub(crate) fn restore_beside(&mut self, like: usize, backup: &TempDir, name: char) -> usize {
        let to = self.add(name);
        self.devices[to].record = self.devices[like].record.clone();
        self.devices[to].keys = self.devices[like].keys.clone();
        let options = self.options;
        let device = &mut self.devices[to];
        device.db.take().unwrap().close().unwrap();
        copy_files(&backup.0, &device.dir.0);
        device.db = Some(open(
            &device.dir,
            &device.record,
            device.zeros,
            &device.schemas,
        ));
        let transport = Box::new(Pipe(device.wire.clone()));
        let keys = device.keys.clone();
        let host = SyncHost::resume(device.db(), options, keys, transport, true).unwrap();
        device.host = Some(host.expect("the database synced before"));
        to
    }

    pub(crate) fn reopen(&mut self, at: usize, between: impl FnOnce(&PathBuf)) {
        let options = self.options;
        self.relay.close(at as u64, self.now);
        let device = &mut self.devices[at];
        device.host = None;
        *device.wire.borrow_mut() = Wire::default();
        device.down.clear();
        device.db.take().unwrap().close().unwrap();
        between(&device.dir.0);
        device.db = Some(open(
            &device.dir,
            &device.record,
            device.zeros,
            &device.schemas,
        ));
        let transport = Box::new(Pipe(device.wire.clone()));
        let keys = device.keys.clone();
        let host = SyncHost::resume(device.db(), options, keys, transport, true).unwrap();
        device.host = Some(host.expect("the database synced before"));
    }

    pub(crate) fn deliver(&mut self, messages: Vec<Output>) {
        for output in messages {
            match output {
                Output::Send { to, message } => self.devices[to as usize].down.push_back(message),
                Output::Close { connection, .. } => {
                    self.devices[connection as usize].down.push_back(Vec::new());
                }
            }
        }
    }

    /// Whether device `at` is one that [`World::stop_joining`] stopped.
    pub(crate) fn stopped_joining(&mut self, at: usize) -> bool {
        self.stop_joining == Some(at)
            && self.devices[at]
                .status()
                .is_some_and(|s| s.state == State::Joining)
            && self.devices[at]
                .db()
                .attachments("items", "k1")
                .is_ok_and(|shown| !shown.is_empty())
    }

    /// Opens and closes the connections as the devices asked.
    fn open_and_close(&mut self) {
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
                let clock = self.clock(at);
                host!(self, at, |h, db| h.connected(db, clock)).unwrap();
            } else if wire.connect {
                wire.connect = false;
                drop(wire);
                let clock = self.clock(at);
                host!(self, at, |h, db| h.closed(db, clock)).unwrap();
            }
        }
    }

    /// One turn of the network: connections asked for open, every message and blob request is
    /// carried, until nothing moves.
    pub(crate) fn turn(&mut self) {
        self.open_and_close();
        let now = self.now;
        let mut moved = true;
        let mut rounds = 0;
        while moved {
            moved = false;
            rounds += 1;
            assert!(rounds < 100_000, "the devices ask the relay without end");
            for at in 0..self.devices.len() {
                if self.devices[at].host.is_none() || self.stopped_joining(at) {
                    continue;
                }
                let up = self.devices[at].wire.borrow_mut().up.pop_front();
                if let Some(bytes) = up {
                    moved = true;
                    self.note_signed(at, &bytes);
                    self.traffic.message(at, Way::Up, &bytes);
                    let body = Message::decode(&bytes).ok().map(|message| message.body);
                    let is_put = matches!(body, Some(Body::PutBatches { .. }));
                    if self.lose_batches_of == Some(at) && is_put
                        || self.lose_removals_of == Some(at) && body.is_some_and(removes_a_device)
                    {
                        continue;
                    }
                    let mut out = self.relay.receive(at as u64, &bytes, now, &OsRandom);
                    if self.lose_answers_of == Some(at) && is_put {
                        out.retain(
                            |output| !matches!(output, Output::Send { to, .. } if *to == at as u64),
                        );
                    }
                    if self.lie_about_batches_of == Some(at) && is_put {
                        out.iter_mut().for_each(say_refused);
                    }
                    self.deliver(out);
                }
                if let Some(bytes) = self.devices[at].down.pop_front() {
                    moved = true;
                    self.traffic.message(at, Way::Down, &bytes);
                    if bytes.is_empty() {
                        self.devices[at].wire.borrow_mut().open = false;
                        let clock = self.clock(at);
                        host!(self, at, |h, db| h.closed(db, clock)).unwrap();
                    } else if self.devices[at].wire.borrow().open {
                        self.arm(at);
                        let clock = self.clock(at);
                        let (received, peak) =
                            memory::peak(|| host!(self, at, |h, db| h.received(db, &bytes, clock)));
                        self.devices[at].peak = self.devices[at].peak.max(peak);
                        if self.crashed(at) {
                            continue;
                        }
                        if !self.storage_fails {
                            received.unwrap();
                        }
                    }
                }
                let blob = self.devices[at].wire.borrow_mut().blobs.pop_front();
                if let Some(request) = blob {
                    moved = true;
                    if self.hold_deletes_of == Some(at) && matches!(request.blob, Blob::Delete) {
                        self.held_deletes.push(request);
                        continue;
                    }
                    if self.hold_parts_of == Some(at)
                        && matches!(request.blob, Blob::GetPart { .. })
                    {
                        self.held_part = Some(request);
                        continue;
                    }
                    if self.endless_snapshots_of == Some(at)
                        && matches!(request.blob, Blob::Get { .. })
                    {
                        self.snapshots_asked += 1;
                        continue;
                    }
                    if matches!(request.blob, Blob::GetPart { .. }) {
                        self.parts_asked.push((at, request.address));
                        if self.bad_parts.get(&request.address) == Some(&None) {
                            continue;
                        }
                    }
                    let id = request.id;
                    self.traffic.request(at, &request.blob);
                    let answer = self.blob(request);
                    self.traffic.answer(at, &answer);
                    // A device whose storage fails says so, and goes on.
                    self.arm(at);
                    let clock = self.clock(at);
                    let answered = host!(self, at, |h, db| h.blob_answer(db, id, answer, clock));
                    if self.crashed(at) {
                        continue;
                    }
                    if !self.storage_fails {
                        answered.unwrap();
                    }
                }
            }
        }
    }

    /// A blob request, as the relay's program answers it over HTTP.
    pub(crate) fn blob(&mut self, request: BlobRequest) -> BlobAnswer {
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
                self.snapshots_asked += 1;
                if let Some(bytes) = self.changed_blobs.get(&address) {
                    return BlobAnswer::Bytes(bytes.clone());
                }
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
                if self.hostile == Hostile::WrongBytes {
                    bytes[0] ^= 1;
                }
                if self.hostile == Hostile::GoneAfterOne {
                    return BlobAnswer::BrokenOff;
                }
                BlobAnswer::Bytes(bytes)
            }
            Blob::Delete => {
                let bad = self.bad_deletes.as_ref();
                if let Some(answer) = bad.or_else(|| self.bad_blobs.get(&address)) {
                    return answer.clone();
                }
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
    pub(crate) fn attachment_blob(
        &mut self,
        token: &[u8; 32],
        sync_id: SyncId,
        address: [u8; 32],
        blob: Blob,
    ) -> BlobAnswer {
        let now = self.now;
        if !matches!(blob, Blob::GetPart { .. })
            && let Some(answer) = self.bad_blobs.get(&address)
        {
            return answer.clone();
        }
        if let Some(answer) = self.invented(&blob) {
            return answer;
        }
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
            Blob::PutPart { .. } if self.bad_puts.contains_key(&address) => {
                self.puts_refused += 1;
                self.bad_puts[&address].clone()
            }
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
                self.last_put = address;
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
            Blob::GetPart { offset, length, .. } => {
                if let Some(Some(answer)) = self.bad_parts.get(&address) {
                    return answer.clone();
                }
                if self.hostile == Hostile::GoneAfterOne && offset > 0 {
                    return BlobAnswer::Refused(ErrorCode::BlobNotFound);
                }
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
                            Hostile::FewBytes => bytes.truncate(100),
                            _ => {}
                        }
                        BlobAnswer::Part {
                            bytes,
                            size,
                            out_of_time: false,
                        }
                    }
                    Err(code) => BlobAnswer::Refused(code),
                }
            }
            Blob::Put { .. } | Blob::Get { .. } | Blob::Delete => unreachable!("snapshot requests"),
        }
    }

    /// The answer of a relay that makes its answers up and never asks its store
    /// ([`Hostile::AnySize`], [`Hostile::LosesParts`]).
    fn invented(&mut self, blob: &Blob) -> Option<BlobAnswer> {
        match (self.hostile, blob) {
            (
                Hostile::AnySize,
                Blob::GetPart {
                    offset: 0,
                    length,
                    size,
                },
            ) => {
                self.first_parts += 1;
                Some(BlobAnswer::Part {
                    bytes: vec![0; usize::try_from(*length).unwrap()],
                    size: *size,
                    out_of_time: false,
                })
            }
            (Hostile::AnySize, Blob::GetPart { .. }) => {
                Some(BlobAnswer::Refused(ErrorCode::Internal))
            }
            (Hostile::OtherSizeAfter, Blob::Head) => Some(BlobAnswer::Length {
                stored: 1,
                size: self.last_put_size + 1,
            }),
            (
                Hostile::OtherSizeAfter,
                Blob::PutPart {
                    offset,
                    size,
                    bytes,
                },
            ) => {
                self.put_offsets.push(*offset);
                self.last_put_size = *size;
                let stored = offset + bytes.len() as u64;
                Some(if stored == *size {
                    BlobAnswer::Refused(ErrorCode::Internal)
                } else {
                    BlobAnswer::Stored(stored)
                })
            }
            (Hostile::RefusesInTurn, Blob::PutPart { offset, .. }) => {
                self.put_offsets.push(*offset);
                let odd = self.put_offsets.len() % 2 == 1;
                Some(BlobAnswer::Refused(if odd {
                    ErrorCode::AddressMismatch
                } else {
                    ErrorCode::Internal
                }))
            }
            (Hostile::LosesParts | Hostile::RefusesInTurn, Blob::Head) => {
                Some(BlobAnswer::Refused(ErrorCode::BlobNotFound))
            }
            (
                Hostile::LosesParts,
                Blob::PutPart {
                    offset,
                    size,
                    bytes,
                },
            ) => {
                self.put_offsets.push(*offset);
                let stored = offset + bytes.len() as u64;
                Some(if stored == *size {
                    BlobAnswer::Failed
                } else {
                    BlobAnswer::Stored(stored)
                })
            }
            _ => None,
        }
    }

    /// A second passes: the relay's timers, then each host whose time came.
    pub(crate) fn second(&mut self) {
        self.now += 1_000;
        let now = self.now;
        let out = self.relay.tick(now);
        self.deliver(out);
        for at in 0..self.devices.len() {
            let mut ticks = 0;
            while self.devices[at]
                .host
                .as_ref()
                .and_then(SyncHost::wakes_at)
                .is_some_and(|t| t <= self.clock(at))
            {
                ticks += 1;
                assert!(ticks < 100, "the host of device {at} wakes again and again");
                self.arm(at);
                let clock = self.clock(at);
                let ticked = host!(self, at, |h, db| h.tick(db, clock));
                if self.crashed(at) {
                    continue;
                }
                if !self.storage_fails {
                    ticked.unwrap();
                }
            }
        }
    }

    /// Turns of the network, a second apart, until `done`.
    pub(crate) fn run_until(&mut self, done: impl Fn(&Self) -> bool) {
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
    pub(crate) fn settle(&mut self) {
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

    pub(crate) fn quiet(&self) -> bool {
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
    pub(crate) fn report(&mut self) {
        for _ in 0..2 {
            self.pass(61);
            self.settle();
        }
    }

    /// Device `existing` makes a code, device `new` reads it, both confirm; `new` joins.
    pub(crate) fn pair(
        &mut self,
        existing: usize,
        new: usize,
        kind: CodeKind,
        restart_existing: bool,
    ) {
        assert!(self.try_pair(existing, new, kind), "a device can be added");
        if restart_existing {
            self.restart(existing);
        }
    }

    /// As [`World::pair`]; `false` when `existing` cannot add a device now, or learns
    /// meanwhile that it was removed.
    pub(crate) fn try_pair(&mut self, existing: usize, new: usize, kind: CodeKind) -> bool {
        let (clock, new_clock) = (self.clock(existing), self.clock(new));
        let options = self.options;
        let started = host!(self, existing, |h, db| h.start_pairing(db, kind, clock));
        let Ok((on_existing, code)) = started else {
            return false;
        };
        {
            let device = &mut self.devices[new];
            let new_sync = device.new_sync(options);
            let host = SyncHost::for_pairing(device.db.as_mut().unwrap(), new_sync).unwrap();
            device.host = Some(host);
        }
        let (on_new, _) = host!(self, new, |h, db| {
            let input = match &code {
                PairingCode::Scanned(bytes) => CodeInput::Scanned(bytes),
                PairingCode::Typed(text) => CodeInput::Typed(text),
            };
            h.pair_with_code(db, input, new_clock)
        })
        .unwrap();
        host!(self, new, |h, db| h.start(db, new_clock)).unwrap();
        let removed = |w: &Self| {
            let status = w.devices[existing].status();
            status.is_some_and(|status| status.state == State::Stopped)
        };
        self.run_until(|w| removed(w) || asked(w, existing, on_existing));
        if removed(self) {
            return false;
        }
        let confirmed = self.clock(existing);
        let taken = host!(self, existing, |h, db| h.confirm_pairing(
            db,
            on_existing,
            confirmed
        ));
        if taken.is_err() {
            // A change of the list meanwhile keeps it from adding a device, as at the start.
            return false;
        }
        if kind == CodeKind::Typed {
            self.run_until(|w| last(w, new, on_new).is_some());
            let confirmed = self.clock(new);
            host!(self, new, |h, db| h.confirm_pairing(db, on_new, confirmed)).unwrap();
        }
        let added = |w: &Self| {
            matches!(last(w, new, on_new), Some(PairingUpdate::Joining { .. }))
                && matches!(
                    last(w, existing, on_existing),
                    Some(PairingUpdate::Added { .. })
                )
        };
        self.run_until(|w| removed(w) || added(w));
        added(self)
    }
}
