//! Property test of batches over real databases (`spec/encryption.md` section 9, `spec/sync.md`
//! sections 7.5 and 7.6): two databases of one device, each with its own device id, write and
//! exchange at random; their own transactions are gathered by the batching window, signed and
//! sealed. A third database takes every batch in, in a random order, with every check of 9.4,
//! hands the transactions to the core, and ends with the same records as the senders.
//!
//! `CAIRNDB_BATCH_CASES` (default 12) and `CAIRNDB_BATCH_SEED` (default a fixed seed) set the
//! number of cases and the seed; a failing case prints its seed.

#![cfg(not(target_family = "wasm"))]

use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cairndb_core::{Database, Entry as CoreEntry, Location, Schema, TestPlatform, Value};
use cairndb_crypto::{Key, PrivateKeys, RandomSource, Seeds, database_key_check, make_grant};
use cairndb_sync::batch::{GatherOptions, Gatherer, Link, OwnChain, Packing, Received, take_in};
use cairndb_sync::device_list::{Body, DeviceId, DeviceList, Entry, KeyBytes, Kind};
use cairndb_sync::keys::EpochKeys;

const SYNC_ID: [u8; 16] = [9; 16];
/// The default options.
const PACKING: Packing = Packing {
    compress: true,
    padding_minimum: 4096,
};
const KEYS: [&str; 4] = ["k1", "k2", "k3", "k4"];

/// `SplitMix64`, seeded: the same cases on every platform.
struct Random(Cell<u64>);

impl Random {
    fn next(&self) -> u64 {
        self.0.set(self.0.get().wrapping_add(0x9e37_79b9_7f4a_7c15));
        let mut z = self.0.get();
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&self, n: u64) -> u64 {
        self.next() % n
    }

    fn shuffle<T>(&self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = usize::try_from(self.below(u64::try_from(i + 1).unwrap())).unwrap();
            items.swap(i, j);
        }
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

fn open(seed: u64, byte: u8) -> Database {
    let platform = TestPlatform::new(1_000, seed).with_device_byte(byte);
    Database::open(
        Location::Memory,
        "test",
        &[schema()],
        Box::new(Arc::new(platform)),
    )
    .expect("opens")
}

/// One database of the sending device: its own transactions not yet gathered, the gatherer,
/// the end of its chain of batches, and the sealed batches it made.
struct Copy {
    db: Database,
    id: DeviceId,
    gathered_to: u64,
    gatherer: Gatherer,
    chain: OwnChain,
    sealed: Vec<Vec<u8>>,
}

struct Sender<'a> {
    random: &'a Random,
    keys: &'a PrivateKeys,
    batch_key: Key,
}

impl Sender<'_> {
    /// Gathers the copy's new transactions, made at `now`, and seals what is ready.
    fn gather(&self, copy: &mut Copy, now: u64) {
        let vector: BTreeMap<DeviceId, u64> = copy
            .db
            .version_vector()
            .unwrap()
            .into_keys()
            .map(|id| {
                (
                    id,
                    if id == copy.id {
                        copy.gathered_to
                    } else {
                        u64::MAX
                    },
                )
            })
            .collect();
        for entry in copy.db.entries_since(&vector).unwrap() {
            copy.gatherer.add(entry.into_bytes(), now);
        }
        copy.gathered_to = copy
            .db
            .version_vector()
            .unwrap()
            .get(&copy.id)
            .copied()
            .unwrap_or(0);
        let ready = copy.gatherer.take(now, usize::MAX);
        self.seal(copy, ready);
    }

    fn seal(&self, copy: &mut Copy, ready: Vec<Vec<Vec<u8>>>) {
        for transactions in ready {
            let (batch, chain) = copy
                .chain
                .sign_next(SYNC_ID, transactions, PACKING, self.keys, self.random)
                .unwrap();
            copy.chain = chain;
            copy.sealed
                .push(batch.seal(1, &self.batch_key, 4096, self.random).unwrap());
        }
    }
}

fn random_write(random: &Random, db: &mut Database) {
    // One to three writes, to different records, in one transaction.
    let mut keys = KEYS;
    random.shuffle(&mut keys);
    let writes: Vec<(&str, bool, i64)> = keys[..usize::try_from(1 + random.below(3)).unwrap()]
        .iter()
        .map(|key| {
            let exists = db.get("items", key).unwrap().is_some();
            (*key, exists, i64::try_from(random.below(100)).unwrap())
        })
        .collect();
    let name_or_price = random.below(2) == 0;
    db.write(|tx| {
        for &(key, exists, n) in &writes {
            if !exists {
                tx.insert(
                    "items",
                    &BTreeMap::from([
                        ("id".to_owned(), Value::from(key)),
                        ("name".to_owned(), Value::from(format!("n{n}"))),
                        ("price".to_owned(), Value::Integer(n)),
                    ]),
                )?;
            } else if name_or_price {
                let name = BTreeMap::from([("name".to_owned(), Value::from(format!("n{n}")))]);
                tx.update("items", key, &name)?;
            } else {
                let price = BTreeMap::from([("price".to_owned(), Value::Integer(n))]);
                tx.update("items", key, &price)?;
            }
        }
        Ok(())
    })
    .expect("writes");
}

/// Gives `to` what `from` holds that it lacks.
fn exchange(from: &Database, to: &mut Database) {
    let entries = from.entries_since(&to.version_vector().unwrap()).unwrap();
    let report = to.apply(&entries).unwrap();
    assert_eq!(report.held_back, 0);
    assert_eq!(report.refused, []);
}

fn records(db: &Database) -> Vec<Option<cairndb_core::Record>> {
    KEYS.iter()
        .map(|key| db.get("items", key).unwrap())
        .collect()
}

/// The device list: the identity creates the database with the device and both its ids.
fn device_list(random: &Random, device: &PrivateKeys, mut ids: Vec<DeviceId>) -> DeviceList {
    let identity = PrivateKeys::from_seeds(&Seeds::generate(random).unwrap());
    ids.sort_unstable();
    let key = Key::from_bytes([1; 32]);
    let kind = Kind::Create {
        suite: 1,
        identity_keys: KeyBytes::of(identity.public_keys()),
        device_keys: KeyBytes::of(device.public_keys()),
        device_ids: ids,
        key_check: database_key_check(&key, &SYNC_ID, 1),
        identity_grant: make_grant(&SYNC_ID, 1, &key, identity.public_keys(), &identity, random)
            .unwrap(),
    };
    let body = Body {
        sync_id: SYNC_ID,
        number: 1,
        parents: Vec::new(),
        signer: identity.public_keys().fingerprint(),
        kind,
    };
    let create = Entry::sign(body, &identity, random).unwrap();
    let mut list = DeviceList::new(SYNC_ID, identity.public_keys().fingerprint());
    list.receive(&create.encode()).unwrap();
    list
}

fn run(seed: u64) {
    let random = Random(Cell::new(seed));
    let device = PrivateKeys::from_seeds(&Seeds::generate(&random).unwrap());
    let mut options = GatherOptions::default();
    options.batch_window = random.below(3) * 1_000;
    options.max_batch_bytes = 64 << 10;
    let mut copies: Vec<Copy> = [(1, b'a'), (2, b'b')]
        .into_iter()
        .map(|(n, byte)| {
            let db = open(seed.wrapping_mul(7).wrapping_add(n), byte);
            let id = db.device_id();
            Copy {
                id,
                db,
                gathered_to: 0,
                gatherer: Gatherer::new(options).unwrap(),
                chain: OwnChain::new(id),
                sealed: Vec::new(),
            }
        })
        .collect();
    let list = device_list(&random, &device, copies.iter().map(|c| c.id).collect());
    let mut keys = EpochKeys::new(SYNC_ID);
    keys.insert(1, Key::from_bytes([1; 32]));
    let sender = Sender {
        random: &random,
        keys: &device,
        batch_key: keys.batch_key(&Key::from_bytes([1; 32]), 1),
    };

    let mut now = 0;
    for _ in 0..10 + random.below(20) {
        let at = usize::try_from(random.below(2)).unwrap();
        match random.below(5) {
            0 => {
                let [first, second] = &mut copies[..] else {
                    unreachable!()
                };
                let (from, to) = if at == 0 {
                    (second, first)
                } else {
                    (first, second)
                };
                exchange(&from.db, &mut to.db);
            }
            1 => now += random.below(3_000),
            _ => random_write(&random, &mut copies[at].db),
        }
        sender.gather(&mut copies[at], now);
    }
    for copy in &mut copies {
        sender.gather(copy, now);
        copy.gatherer.flush();
        let rest = copy.gatherer.take(now, usize::MAX);
        sender.seal(copy, rest);
    }
    let [first, second] = &mut copies[..] else {
        unreachable!()
    };
    exchange(&first.db, &mut second.db);
    exchange(&second.db, &mut first.db);
    assert_eq!(records(&first.db), records(&second.db));

    // The receiver takes every batch in, in a random order, some twice.
    let mut objects: Vec<&Vec<u8>> = copies.iter().flat_map(|copy| &copy.sealed).collect();
    let again = objects.len() / 3;
    objects.extend_from_within(..again);
    random.shuffle(&mut objects);
    let mut receiver = open(seed.wrapping_mul(7).wrapping_add(3), b'c');
    let mut held: BTreeMap<(DeviceId, u64), Link> = BTreeMap::new();
    let mut waiting: Vec<CoreEntry> = Vec::new();
    for object in objects {
        let Ok(Received::Ready(taken)) = take_in(object, &keys, &list, &held) else {
            panic!("a batch was not taken in");
        };
        assert!(!taken.quarantined);
        held.insert((taken.header.device_id, taken.header.number), taken.link);
        waiting.extend(
            taken
                .batch
                .into_transactions()
                .into_iter()
                .map(CoreEntry::from_bytes),
        );
        let report = receiver.apply(&waiting).unwrap();
        assert_eq!(report.refused, []);
        if report.held_back == 0 {
            waiting.clear();
        }
    }
    assert_eq!(receiver.apply(&waiting).unwrap().held_back, 0);
    assert_eq!(records(&receiver), records(&copies[0].db));
}

#[test]
fn batches_taken_in_any_order_reach_the_senders_records() {
    let cases: u64 = std::env::var("CAIRNDB_BATCH_CASES")
        .map_or(12, |cases| cases.parse().expect("a number of cases"));
    let seed: u64 = std::env::var("CAIRNDB_BATCH_SEED")
        .map_or(0x0ba7_c4e5, |seed| seed.parse().expect("a seed"));
    for case in 0..cases {
        let case_seed = seed.wrapping_add(case);
        let outcome = std::panic::catch_unwind(|| run(case_seed));
        assert!(
            outcome.is_ok(),
            "case with CAIRNDB_BATCH_SEED={case_seed} and CAIRNDB_BATCH_CASES=1 failed"
        );
    }
}

/// Three inserts of 1,000,000 random letters, a transaction each: LZ4 makes no block of them
/// smaller, so the batches go as they are.
fn incompressible_inserts(random: &Random) -> (DeviceId, Vec<Vec<u8>>) {
    let mut db = open(1, b'a');
    for key in &KEYS[..3] {
        let letter = |_| char::from(b'0' + u8::try_from(random.below(75)).unwrap());
        let name: String = (0..1_000_000).map(letter).collect();
        let record = BTreeMap::from([
            ("id".to_owned(), Value::from(*key)),
            ("name".to_owned(), Value::from(name)),
        ]);
        db.write(|tx| tx.insert("items", &record)).unwrap();
    }
    entries_of(&db)
}

fn entries_of(db: &Database) -> (DeviceId, Vec<Vec<u8>>) {
    let entries = db.entries_since(&BTreeMap::new()).unwrap();
    let entries = entries.into_iter().map(CoreEntry::into_bytes).collect();
    (db.device_id(), entries)
}

/// 10,000 inserts of about 180 bytes, 500 in a transaction, their text of words or of random
/// letters, of which only what repeats between records gets smaller.
fn many_inserts(random: &Random, words: bool) -> (DeviceId, Vec<Vec<u8>>) {
    const WORDS: [&str; 16] = [
        "meeting", "about", "the", "garden", "and", "a", "letter", "from", "customer", "for",
        "Friday", "morning", "with", "new", "design", "question",
    ];
    let letters = |count: usize| -> String {
        (0..count)
            .map(|_| char::from(b'0' + u8::try_from(random.below(75)).unwrap()))
            .collect()
    };
    let mut db = open(1, b'a');
    for _ in 0..20 {
        let records: Vec<_> = (0..500)
            .map(|_| {
                let mut name = String::new();
                while words && name.len() < 120 {
                    name += WORDS[usize::try_from(random.below(16)).unwrap()];
                    name.push(' ');
                }
                if !words {
                    name = letters(120);
                }
                BTreeMap::from([
                    ("id".to_owned(), Value::from(letters(36))),
                    ("name".to_owned(), Value::from(name)),
                ])
            })
            .collect();
        for result in db.bulk_insert("items", &records).unwrap() {
            result.unwrap();
        }
    }
    entries_of(&db)
}

/// Prints how long 10,000 records, and 3 MB that LZ4 cannot make smaller, take to seal and to
/// take in, up to the transactions the core is given, with compression and without:
///
/// `cargo test -p cairndb-sync --release --test batches -- --ignored --show-output`
#[test]
#[ignore = "a measurement: prints a table"]
fn the_time_to_seal_and_take_in() {
    const ROUNDS: u32 = 20;
    let random = Random(Cell::new(1));
    let device = PrivateKeys::from_seeds(&Seeds::generate(&random).unwrap());
    let database_key = Key::from_bytes([1; 32]);
    let mut keys = EpochKeys::new(SYNC_ID);
    keys.insert(1, database_key.clone());
    let batch_key = keys.batch_key(&database_key, 1);
    println!("| Text | Compressed | Batches | Sealed bytes | Seal (ms) | Take in (ms) |");
    println!("|---|---|---|---|---|---|");
    for (text, (id, entries)) in [
        ("words", many_inserts(&random, true)),
        ("random", many_inserts(&random, false)),
        ("incompressible", incompressible_inserts(&random)),
    ] {
        let list = device_list(&random, &device, vec![id]);
        for compress in [false, true] {
            let packing = Packing {
                compress,
                ..PACKING
            };
            let (mut sealing, mut taking) = (Duration::ZERO, Duration::ZERO);
            let mut sealed = Vec::new();
            for _ in 0..ROUNDS {
                let mut gatherer = Gatherer::new(GatherOptions::default()).unwrap();
                for entry in &entries {
                    gatherer.add(entry.clone(), 0);
                }
                gatherer.flush();
                let ready = gatherer.take(0, usize::MAX);
                let started = Instant::now();
                sealed.clear();
                let mut chain = OwnChain::new(id);
                for transactions in ready {
                    let (batch, next) = chain
                        .sign_next(SYNC_ID, transactions, packing, &device, &random)
                        .unwrap();
                    chain = next;
                    sealed.push(batch.seal(1, &batch_key, 4096, &random).unwrap());
                }
                sealing += started.elapsed();

                let started = Instant::now();
                let mut held: BTreeMap<(DeviceId, u64), Link> = BTreeMap::new();
                let mut taken_in = 0;
                for object in &sealed {
                    let Ok(Received::Ready(taken)) = take_in(object, &keys, &list, &held) else {
                        panic!("a batch was not taken in");
                    };
                    held.insert((id, taken.header.number), taken.link);
                    taken_in += taken.batch.into_transactions().len();
                }
                taking += started.elapsed();
                assert_eq!(taken_in, entries.len());
            }
            println!(
                "| {text} | {compress} | {} | {} | {:.2} | {:.2} |",
                sealed.len(),
                sealed.iter().map(Vec::len).sum::<usize>(),
                (sealing / ROUNDS).as_secs_f64() * 1_000.0,
                (taking / ROUNDS).as_secs_f64() * 1_000.0,
            );
        }
    }
}
