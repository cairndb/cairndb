//! The memory a device takes for what a current device signed and compressed on purpose
//! (`spec/sync.md` section 7.6, `spec/encryption.md` section 4.6): a reply of small batches that
//! each decompress to the most a batch may hold, and snapshots whose sizes are not what they say.
//! An allocator counts the most bytes held at once.
//!
//! One test only: the allocator counts every thread of this binary.

#![cfg(not(target_family = "wasm"))]
// Counting what is allocated needs a global allocator, which is `unsafe` to write. It is sound:
// every call goes to the system allocator unchanged, and only atomic counters are added.
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::{BTreeMap, VecDeque};
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use cairndb_core::{Database, Location, Schema, TestPlatform, Value};
use cairndb_crypto::{
    Key, PrivateKeys, RandomSource, Seeds, SignatureLabel, make_grant, padded_length, seal,
};
use cairndb_relay::{MemoryStore, Output, Relay, Settings};
use cairndb_sync::Compression;
use cairndb_sync::batch::{Header, MAX_CONTENT_BYTES};
use cairndb_sync::device_list::{Body, DeviceId, Entry, Hash, KeyBytes, Kind};
use cairndb_sync::keys::EpochKeys;
use cairndb_sync::protocol::{
    Action, Body as MessageBody, Connection, DatabaseSync, Event, Joining, Message, NewDatabase,
    SyncOptions,
};
use cairndb_sync::snapshot::{ContentForm, ContentReader};
use sha2::{Digest, Sha256};

/// The system allocator, counting the bytes held now and the most held since the last reset.
struct Counting;

static HELD: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call goes to the system allocator unchanged; only counters are added.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's contract is passed on.
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            let held = HELD.fetch_add(layout.size(), Ordering::SeqCst) + layout.size();
            PEAK.fetch_max(held, Ordering::SeqCst);
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: the caller's contract is passed on.
        unsafe { System.dealloc(pointer, layout) };
        HELD.fetch_sub(layout.size(), Ordering::SeqCst);
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// What `run` returns, and the most bytes held at once meanwhile beyond those held before.
fn peak<T>(run: impl FnOnce() -> T) -> (T, usize) {
    let before = HELD.load(Ordering::SeqCst);
    PEAK.store(before, Ordering::SeqCst);
    let result = run();
    (result, PEAK.load(Ordering::SeqCst) - before)
}

const ORIGIN: &str = "https://relay.example.org";
const SYNC_ID: [u8; 16] = [9; 16];
const MIB: usize = 1 << 20;
/// The writes in each batch.
const WRITES: u64 = 5;

/// `SplitMix64`, seeded.
struct Random(Cell<u64>);

impl RandomSource for Random {
    type Error = std::convert::Infallible;

    fn fill_random(&self, bytes: &mut [u8]) -> Result<(), Self::Error> {
        for chunk in bytes.chunks_mut(8) {
            self.0.set(self.0.get().wrapping_add(0x9e37_79b9_7f4a_7c15));
            let mut z = self.0.get();
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            chunk.copy_from_slice(&(z ^ (z >> 31)).to_le_bytes()[..chunk.len()]);
        }
        Ok(())
    }
}

/// `count` batches of the device id of a database, each of two transactions that together come
/// close to [`MAX_CONTENT_BYTES`], sealed: 4 MiB is the most this version's own batches hold, so
/// these are made by hand.
fn batches(count: u64, device: &PrivateKeys, random: &Random) -> (DeviceId, Vec<Vec<u8>>) {
    let schema = Schema::from_json(&serde_json::json!({
        "version": 1,
        "collections": { "items": {
            "primaryKey": "id",
            "fields": { "id": { "type": "string" }, "name": { "type": "string" } }
        } }
    }));
    let platform = Box::new(Arc::new(TestPlatform::new(1_000, 1)));
    let mut db = Database::open(Location::Memory, "test", &[schema.unwrap()], platform).unwrap();
    let id = db.device_id();
    let keys = EpochKeys::new(SYNC_ID);
    let batch_key = keys.batch_key(&database_key(), 1);
    let mut previous: Hash = [0; 32];
    let mut sealed = Vec::new();
    for number in 1..=count {
        let held = db.version_vector().unwrap();
        // A transaction holds at most 4 MiB, and a string 1 MiB.
        for records in [0..4, 4..5] {
            let records = records.map(|record| {
                BTreeMap::from([
                    ("id".to_owned(), Value::from(format!("{number}-{record}"))),
                    ("name".to_owned(), Value::from("x".repeat(1_035_000))),
                ])
            });
            db.write(|tx| {
                for record in records {
                    tx.insert("items", &record)?;
                }
                Ok(())
            })
            .unwrap();
        }
        let mut content = Vec::new();
        for entry in db.entries_since(&held).unwrap() {
            let bytes = entry.into_bytes();
            content.extend(u32::try_from(bytes.len()).unwrap().to_be_bytes());
            content.extend(bytes);
        }
        assert!((MAX_CONTENT_BYTES * 98 / 100..=MAX_CONTENT_BYTES).contains(&content.len()));
        let payload = lz4_flex::block::compress(&content);
        let content_length = u32::try_from(content.len()).unwrap().to_be_bytes();
        let compression = [Compression::LZ4.number()];
        let fields = [
            &1_u16.to_be_bytes()[..],
            &SYNC_ID,
            &id,
            &number.to_be_bytes(),
            &previous,
            &compression,
            &content_length,
            &Sha256::digest(&payload),
        ]
        .concat();
        let signature = device.sign(SignatureLabel::Batch, &fields, random).unwrap();
        let body = [
            &1_u16.to_be_bytes()[..],
            &previous,
            &signature,
            &compression,
            &content_length,
            &payload,
        ]
        .concat();
        let label = SignatureLabel::Batch.as_str().as_bytes();
        previous = Sha256::digest([label, &[0], &fields].concat()).into();
        let length = u32::try_from(body.len()).unwrap().to_be_bytes();
        let mut plaintext = [&length[..], &body].concat();
        let padded = padded_length(plaintext.len() as u64, 4_096).unwrap();
        plaintext.resize(usize::try_from(padded).unwrap(), 0);
        let header = Header {
            suite: 1,
            sync_id: SYNC_ID,
            device_id: id,
            number,
            epoch: 1,
        }
        .to_bytes();
        let object = seal(&batch_key, &header, &plaintext, random).unwrap();
        sealed.push([&header[..], &object].concat());
    }
    assert_eq!(db.version_vector().unwrap()[&id], WRITES * count);
    (id, sealed)
}

fn database_key() -> Key {
    Key::from_bytes([1; 32])
}

/// Two devices of one identity on a relay: the first created the database and added the
/// second, which joins.
struct World<'a> {
    random: &'a Random,
    relay: Relay<MemoryStore>,
    devices: [Connection; 2],
    /// Messages on their way: to the relay from a device, or to it.
    up: VecDeque<(usize, Vec<u8>)>,
    down: VecDeque<(usize, Vec<u8>)>,
    /// Whose batches there are.
    writer: DeviceId,
    /// The highest batch the second device kept.
    kept: u64,
    /// The most memory one message took, with the actions it led to.
    peak: usize,
    /// The most bytes of transactions handed to the core at once.
    handed: usize,
}

impl World<'_> {
    /// Gives `event` to device `at`, and carries out what it asks.
    fn handle(&mut self, at: usize, event: Event<'_>) {
        let machine = &mut self.devices[at];
        let (actions, peak) = peak(|| machine.handle(event, 10_000, self.random).unwrap());
        self.peak = self.peak.max(peak);
        let mut applied = false;
        for action in actions {
            match action {
                Action::Connect => {
                    let address = IpAddr::V4(Ipv4Addr::LOCALHOST);
                    let relay = &mut self.relay;
                    let out = relay.connect(at as u64, address, None, 10_000, self.random);
                    self.deliver(out.unwrap());
                    self.handle(at, Event::Connected);
                }
                Action::Send(message) => self.up.push_back((at, message)),
                Action::StoreBatch { number, .. } => self.kept = self.kept.max(number),
                Action::Apply { transactions, .. } => {
                    let bytes = transactions.iter().map(Vec::len).sum();
                    self.handed = self.handed.max(bytes);
                    applied = true;
                }
                Action::Close => panic!("device {at} closed its connection"),
                _ => {}
            }
        }
        if applied {
            let event = Event::Applied {
                sync_id: SYNC_ID,
                version_vector: BTreeMap::from([(self.writer, WRITES * self.kept)]),
                refused: Vec::new(),
            };
            self.handle(at, event);
        }
    }

    fn deliver(&mut self, outputs: Vec<Output>) {
        for output in outputs {
            if let Output::Send { to, message } = output {
                self.down.push_back((usize::try_from(to).unwrap(), message));
            }
        }
    }

    /// Carries every message, until none is left.
    fn settle(&mut self) {
        loop {
            if let Some((at, message)) = self.up.pop_front() {
                let out = self.relay.receive(at as u64, &message, 10_000, self.random);
                self.deliver(out);
            } else if let Some((at, message)) = self.down.pop_front() {
                self.handle(at, Event::Received(&message));
            } else {
                return;
            }
        }
    }
}

/// A database that the first device created, with the second one added, and `batches` of the
/// device id `writer` on the relay, which the second device has not fetched.
fn world(
    random: &Random,
    options: SyncOptions,
    device: PrivateKeys,
    writer: DeviceId,
    batches: Vec<Vec<u8>>,
) -> World<'_> {
    let new = || PrivateKeys::from_seeds(&Seeds::generate(random).unwrap());
    let (identity, joining) = (new(), new());
    let own = device.public_keys().fingerprint();
    let grant = make_grant(
        &SYNC_ID,
        1,
        &database_key(),
        joining.public_keys(),
        &device,
        random,
    )
    .unwrap();
    let body = |parent: Hash| Body {
        sync_id: SYNC_ID,
        number: 2,
        parents: vec![parent],
        signer: own,
        kind: Kind::AddDevice {
            device_keys: KeyBytes::of(joining.public_keys()),
        },
    };
    let signer = PrivateKeys::from_seeds(&device_seeds());
    let sync = DatabaseSync::create(
        NewDatabase {
            sync_id: SYNC_ID,
            identity: &identity,
            device,
            device_ids: vec![writer],
            epoch_key: database_key(),
            admission: None,
        },
        random,
    )
    .unwrap();
    let create = *sync.device_list().state().heads().first().unwrap();
    let add = Entry::sign(body(create), &signer, random).unwrap();
    let mut devices = [(); 2].map(|()| Connection::new(ORIGIN, options).unwrap());
    devices[0].add(sync);
    devices[1].add(DatabaseSync::join(Joining {
        sync_id: SYNC_ID,
        identity: identity.public_keys().fingerprint(),
        device: joining,
        target: BTreeMap::new(),
        added_by: None,
        added_before: None,
    }));
    let mut world = World {
        random,
        relay: Relay::new(Settings::new(ORIGIN), MemoryStore::new()),
        devices,
        up: VecDeque::new(),
        down: VecDeque::new(),
        writer,
        kept: 0,
        peak: 0,
        handed: 0,
    };
    world.handle(
        0,
        Event::AppendEntries {
            sync_id: SYNC_ID,
            entries: vec![add.encode()],
            grants: vec![grant],
        },
    );
    world.handle(0, Event::Start);
    world.settle();
    // As the first device would send them.
    let put = MessageBody::PutBatches {
        sync_id: SYNC_ID,
        batches,
    };
    let put = Message::new(1_000_000, put).encode();
    let out = world.relay.receive(0, &put, 10_000, random);
    let Output::Send { message, .. } = &out[0] else {
        panic!("a reply");
    };
    let MessageBody::Results { results } = Message::decode(message).unwrap().body else {
        panic!("results");
    };
    assert!(results.iter().all(|result| result.code == 0));
    world
}

fn device_seeds() -> Seeds {
    Seeds::generate(&Random(Cell::new(77))).unwrap()
}

/// A content of `form` read from `stream` to its end or its fault, and the most memory it took.
fn read(form: ContentForm, stream: &[u8]) -> (bool, usize) {
    let mut out = vec![0; 64 << 10];
    peak(|| {
        let mut reader = ContentReader::new(form, stream).unwrap();
        while reader.read(&mut out).is_ok_and(|read| read > 0) {}
        reader.is_damaged()
    })
}

#[test]
fn what_decompresses_to_much_takes_little_memory() {
    const COUNT: u64 = 20;
    let random = Random(Cell::new(1));
    let device = PrivateKeys::from_seeds(&device_seeds());
    let (writer, batches) = batches(COUNT, &device, &random);
    let sealed: usize = batches.iter().map(Vec::len).sum();
    assert!(sealed < MIB, "one reply holds them all: {sealed} bytes");

    let mut options = SyncOptions::default();
    options.catch_up_memory = 16 * MIB;
    let mut world = world(&random, options, device, writer, batches);
    world.handle(1, Event::Start);
    world.settle();
    assert_eq!(world.kept, COUNT, "every batch is taken in");
    println!(
        "{COUNT} batches, {sealed} bytes sealed, {} MiB: {} KiB handed at once, {} KiB at the peak",
        usize::try_from(COUNT).unwrap() * MAX_CONTENT_BYTES / MIB,
        world.handed >> 10,
        world.peak >> 10,
    );
    let most = options.catch_up_memory + MAX_CONTENT_BYTES;
    assert!(world.handed <= most, "{} bytes at once", world.handed);
    // The transactions held, their copy for the core, and a batch's content while it is read.
    assert!(world.peak <= 2 * most + 2 * MAX_CONTENT_BYTES);

    // A block of 1 MiB of zeros, and what lies about it.
    let block = lz4_flex::block::compress(&vec![0; MIB]);
    let with_length = |length: usize, block: &[u8]| {
        [&u32::try_from(length).unwrap().to_be_bytes()[..], block].concat()
    };
    let one = with_length(block.len(), &block);
    let small = with_length(20, &block[..20]);
    let endless = with_length(0xffff_ffff, &block);
    for (what, size, stream) in [
        ("a size without end", u64::MAX, one.repeat(20)),
        ("one block more", 20 * MIB as u64, one.repeat(21)),
        ("a size of a few bytes", 10, one.clone()),
        ("a block too short for its content", MIB as u64, small),
        ("a block's length without end", MIB as u64, endless),
    ] {
        let form = ContentForm {
            compression: Compression::LZ4,
            size,
        };
        let (damaged, peak) = read(form, &stream);
        println!("{what}: {} KiB at the peak", peak >> 10);
        assert!(damaged, "{what}");
        // One block, and the one before it until it is replaced.
        assert!(peak <= 2 * MIB + (64 << 10), "{what}: {peak} bytes");
    }
}
