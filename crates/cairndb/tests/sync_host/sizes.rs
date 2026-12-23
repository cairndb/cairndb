//! How many bytes sync moves and keeps for realistic work, counted, not timed: up and down at
//! each device, on the relay and on the device. It prints tables and fails nothing, so it is
//! ignored in a normal run:
//!
//! `cargo test -p cairndb --release --test sync_host -- --ignored --show-output sizes::`

use super::*;

use std::sync::atomic::AtomicI64;

use cairndb::TestPlatform;
use cairndb_crypto::RandomSource;

/// A sealed batch around its transactions (`spec/encryption.md` sections 9.2 and 9.3): the
/// header and the seal.
const HEADER_AND_SEAL: u64 = 47 + 72;
/// The length, signature suite, previous hash, signature and count of its body.
const SIGNATURE: u64 = 4 + 2 + 32 + 3_373 + 4;

/// A platform whose clock the world moves, with the system's random bytes.
struct Clocked(TestPlatform, Arc<AtomicI64>);

impl Platform for Clocked {
    fn now(&self) -> i64 {
        self.1.load(Ordering::Relaxed)
    }
    fn fill_random(&self, bytes: &mut [u8]) -> cairndb::Result<()> {
        OsRandom.fill_random(bytes).unwrap();
        Ok(())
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
    fn create_write_number(&self, device: &[u8; 16], number: u64) -> cairndb::Result<bool> {
        self.0.create_write_number(device, number)
    }
    fn remove_file(&self, path: &Path) -> cairndb::Result<()> {
        let _ = std::fs::remove_file(path);
        Ok(())
    }
    fn file_exists(&self, path: &Path) -> cairndb::Result<bool> {
        Ok(path.exists())
    }
}

fn app_schema() -> Schema {
    Schema::from_json(&json!({ "version": 1, "collections": {
        "notes": { "primaryKey": "id", "fields": {
            "id": { "type": "string" },
            "title": { "type": "string" },
            "body": { "type": "string" },
            "updated": { "type": "integer" }
        } },
        "tasks": { "primaryKey": "id", "fields": {
            "id": { "type": "string" },
            "title": { "type": "string" },
            "list": { "type": "string" },
            "note": { "type": "string" },
            "due": { "type": "integer" },
            "done": { "type": "boolean" }
        }, "indexes": [["list", "due"]] }
    } }))
    .unwrap()
}

const WORDS: [&str; 48] = [
    "the", "of", "and", "to", "a", "in", "is", "for", "that", "with", "on", "meeting", "call",
    "project", "we", "should", "review", "before", "week", "team", "about", "next", "draft",
    "budget", "from", "this", "will", "have", "notes", "send", "buy", "milk", "book", "flight",
    "garden", "paint", "kitchen", "window", "letter", "report", "customer", "question", "answer",
    "Friday", "Monday", "morning", "change", "design",
];

/// The next number of a fixed sequence (`SplitMix64`), so each run measures the same text.
fn next(seed: &mut u64) -> usize {
    *seed = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *seed;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    (z ^ (z >> 31)) as usize
}

/// About `length` bytes of words.
fn text(seed: &mut u64, length: usize) -> String {
    let mut text = String::new();
    while text.len() < length {
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(WORDS[next(seed) % WORDS.len()]);
    }
    text
}

fn uuid(seed: &mut u64) -> String {
    let (a, b) = (next(seed) as u64, next(seed) as u64);
    format!(
        "{:08x}-{:04x}-7{:03x}-a{:03x}-{:012x}",
        a >> 32,
        a >> 16 & 0xffff,
        a & 0xfff,
        b >> 48 & 0xfff,
        b & 0xffff_ffff_ffff
    )
}

/// Two devices of one database, both online, and what the app wrote.
struct Scene {
    world: World,
    clock: Arc<AtomicI64>,
    seed: u64,
    /// The bytes of the values written, as JSON.
    app: u64,
}

const A: usize = 0;
const B: usize = 1;

impl Scene {
    fn new(options: SyncOptions) -> Self {
        let mut scene = Self {
            world: World::new(options),
            clock: Arc::new(AtomicI64::new(1_790_000_000_000)),
            seed: 1,
            app: 0,
        };
        scene.add('A');
        scene.world.create(A);
        scene.world.settle();
        scene.add('B');
        scene.world.pair(A, B, CodeKind::Scanned, false);
        scene
    }

    /// A device with the app's schema, on the world's clock.
    fn add(&mut self, name: char) -> usize {
        let at = self.world.add(name);
        let device = &mut self.world.devices[at];
        device.db.take().unwrap().close().unwrap();
        let platform = Clocked(TestPlatform::new(0, 0), self.clock.clone());
        let db = Database::open(
            Location::File(&device.dir.0.join("app.cairn")),
            "app",
            &[app_schema()],
            Box::new(platform),
        );
        device.db = Some(db.unwrap());
        at
    }

    /// Ends the setup: from here on the bytes count.
    fn start(&mut self) {
        self.world.settle();
        self.world.report();
        self.world.traffic.reset();
        self.app = 0;
    }

    fn pass(&mut self, seconds: u64) {
        for _ in 0..seconds {
            self.clock.fetch_add(1_000, Ordering::Relaxed);
            self.world.second();
            self.world.turn();
        }
    }

    fn sent(&mut self, at: usize) {
        let now = self.world.now;
        host!(self.world, at, |h, db| h.local_writes(db, now)).unwrap();
        self.world.turn();
    }

    /// One transaction on device `at` that sets `fields` of a record.
    fn update(&mut self, at: usize, collection: &str, key: &str, fields: serde_json::Value) {
        self.app += fields.to_string().len() as u64;
        let fields = record(fields);
        self.world.devices[at]
            .db()
            .write(|tx| tx.update(collection, key, &fields))
            .unwrap();
        self.sent(at);
    }

    /// Inserts `count` tasks on device A, 500 in a transaction. Gives their keys.
    fn import(&mut self, count: usize) -> Vec<String> {
        let mut keys = Vec::new();
        while keys.len() < count {
            let records: Vec<_> = (0..500.min(count - keys.len()))
                .map(|_| {
                    let seed = &mut self.seed;
                    let key = uuid(seed);
                    let task = json!({
                        "id": key,
                        "title": text(seed, 40),
                        "list": format!("list {}", next(seed) % 12),
                        "note": text(seed, 80),
                        "due": 1_790_000_000_000_u64 + (next(seed) % 5_000_000_000) as u64,
                        "done": false,
                    });
                    self.app += task.to_string().len() as u64;
                    keys.push(key);
                    record(task)
                })
                .collect();
            for result in self.world.devices[A]
                .db()
                .bulk_insert("tasks", &records)
                .unwrap()
            {
                result.unwrap();
            }
            self.sent(A);
        }
        keys
    }

    /// Closes device `at`, prints the size of its tables and gives the bytes of its file.
    fn size_on_disk(&mut self, at: usize) -> u64 {
        let device = &mut self.world.devices[at];
        device.host = None;
        device.db.take().unwrap().close().unwrap();
        print_tables(&device.dir.0.join("app.cairn"));
        std::fs::read_dir(&device.dir.0)
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("app.cairn"))
            .map(|entry| entry.metadata().unwrap().len())
            .sum()
    }

    /// Prints what device A sent and device `other` was sent, and what is kept.
    fn print(&mut self, title: &str, other: usize) {
        println!("\n### {title}\n");
        println!("Values written, as JSON: {}\n", self.app);
        println!("| Bytes | A up | A down | Other up | Other down |");
        println!("|---|---|---|---|---|");
        let ways = [
            (A, Way::Up),
            (A, Way::Down),
            (other, Way::Up),
            (other, Way::Down),
        ];
        let names: std::collections::BTreeSet<_> = ways
            .iter()
            .flat_map(|(at, way)| self.world.traffic.of(*at, *way).map(|(name, _)| name))
            .collect();
        for name in names {
            let cells = ways.map(|(at, way)| {
                let found = self.world.traffic.of(at, way).find(|(n, _)| *n == name);
                found.map_or(String::new(), |(_, c)| {
                    format!("{} ({}×)", c.bytes, c.messages)
                })
            });
            println!("| {name} | {} |", cells.join(" | "));
        }
        let totals = ways.map(|(at, way)| self.world.traffic.total(at, way).to_string());
        println!("| **all** | {} |", totals.join(" | "));
        self.print_batches();
        let sync_id = self.world.devices[A]
            .host
            .as_ref()
            .unwrap()
            .sync_id()
            .unwrap();
        let relay = self.world.relay.store().inner.used(&sync_id).unwrap();
        println!("\nKept on the relay: {relay}. On device A's disk:\n");
        println!("{} in all.", self.size_on_disk(A));
    }

    /// Splits every batch device A holds into its parts.
    fn print_batches(&mut self) {
        let db = self.world.devices[A].db();
        let batches = db.read_sync().unwrap().batches;
        let mut spans: BTreeMap<(DeviceId, u64), u64> = BTreeMap::new();
        for entry in db.entries_since(&BTreeMap::new()).unwrap() {
            let bytes = entry.as_bytes();
            spans.insert(first_write(bytes), bytes.len() as u64);
        }
        let (mut transactions, mut padding) = (0, 0);
        for batch in &batches {
            let of_batch: Vec<u64> = spans
                .range((batch.device, batch.first)..=(batch.device, batch.last))
                .map(|(_, bytes)| 4 + bytes)
                .collect();
            let bytes: u64 = of_batch.iter().sum();
            let body = SIGNATURE + bytes;
            transactions += bytes;
            padding += padded(body) - body;
        }
        let count = batches.len() as u64;
        println!(
            "\nThe whole log: {} transactions in {count} batches of {} bytes: transactions \
             {transactions}, signatures and hashes {}, header and seal {}, padding {padding}.",
            spans.len(),
            count * (HEADER_AND_SEAL + SIGNATURE) + transactions + padding,
            count * SIGNATURE,
            count * HEADER_AND_SEAL,
        );
    }
}

/// Prints the pages of each table and index of a closed database that takes 64 KiB or more.
fn print_tables(path: &Path) {
    let conn = rusqlite::Connection::open(path).unwrap();
    let mut statement = conn
        .prepare("SELECT name, sum(pgsize) FROM dbstat GROUP BY name HAVING sum(pgsize) >= 65536 ORDER BY 2 DESC")
        .unwrap();
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .unwrap();
    for row in rows {
        let (name, bytes) = row.unwrap();
        println!("- `{name}`: {bytes}");
    }
}

/// The padded length of `length` bytes with the default minimum (4.4).
fn padded(length: u64) -> u64 {
    let e = length.ilog2();
    let mask = (1_u64 << (e - e.ilog2() - 1)) - 1;
    ((length + mask) & !mask).max(4_096)
}

/// The device id and first write number a transaction's canonical encoding starts with
/// (`spec/storage.md` section 5.6).
fn first_write(transaction: &[u8]) -> (DeviceId, u64) {
    let id = transaction[2..18].try_into().unwrap();
    let length = match transaction[18] {
        small @ 0..24 => return (id, u64::from(small)),
        head => 1 << (head - 24),
    };
    let number = &transaction[19..19 + length];
    (
        id,
        number.iter().fold(0, |n, byte| n << 8 | u64::from(*byte)),
    )
}

fn record(json: serde_json::Value) -> BTreeMap<String, Value> {
    let serde_json::Value::Object(fields) = json else {
        panic!("an object");
    };
    fields
        .into_iter()
        .map(|(name, value)| (name, Value::from_json(&value)))
        .collect()
}

/// A note of `body` bytes, one field of which changes 200 times in 10 minutes: every 3 seconds,
/// as an app that saves while the person types.
fn typing(body: usize) {
    let mut scene = Scene::new(SyncOptions::default());
    let key = uuid(&mut scene.seed);
    let mut written = text(&mut scene.seed, body);
    let note = json!({ "id": key, "title": "Notes", "body": written, "updated": 0 });
    let note = record(note);
    scene.world.devices[A]
        .db()
        .write(|tx| tx.insert("notes", &note))
        .unwrap();
    scene.sent(A);
    scene.start();
    for _ in 0..200 {
        written.push(' ');
        written.push_str(&text(&mut scene.seed, 12));
        scene.update(A, "notes", &key, json!({ "body": written }));
        scene.pass(3);
    }
    scene.pass(120);
    scene.print(
        &format!("Typing: 200 saves of a note of {body} bytes, B online"),
        B,
    );
}

#[test]
#[ignore = "a measurement: prints a table"]
fn typing_in_a_short_note() {
    typing(100);
}

#[test]
#[ignore = "a measurement: prints a table"]
fn typing_in_a_long_note() {
    typing(5_000);
}

/// 50 small edits over 16 hours; `offline`: device A connects only at the end of the day.
fn a_day_of_edits(offline: bool) {
    let mut scene = Scene::new(SyncOptions::default());
    let keys = scene.import(100);
    scene.start();
    if offline {
        scene.world.devices[A].offline = true;
        scene.world.relay.close(A as u64, scene.world.now);
        let now = scene.world.now;
        scene.world.devices[A].wire.borrow_mut().open = false;
        host!(scene.world, A, |h, db| h.closed(db, now)).unwrap();
    }
    for i in 0..50 {
        let key = keys[next(&mut scene.seed) % keys.len()].clone();
        let change = if i % 3 == 0 {
            json!({ "title": text(&mut scene.seed, 40) })
        } else {
            json!({ "done": i % 3 == 1 })
        };
        scene.update(A, "tasks", &key, change);
        scene.pass(16 * 3_600 / 50);
    }
    scene.world.devices[A].offline = false;
    scene.pass(180);
    let when = if offline {
        "A offline until the end"
    } else {
        "both online"
    };
    scene.print(&format!("A day of a to-do app: 50 small edits, {when}"), B);
}

#[test]
#[ignore = "a measurement: prints a table"]
fn a_day_of_edits_online() {
    a_day_of_edits(false);
}

#[test]
#[ignore = "a measurement: prints a table"]
fn a_day_of_edits_offline() {
    a_day_of_edits(true);
}

#[test]
#[ignore = "a measurement: prints a table"]
fn an_import() {
    let mut scene = Scene::new(SyncOptions::default());
    scene.start();
    scene.import(10_000);
    scene.pass(180);
    scene.print("Importing 10,000 records, 500 in a transaction", B);
}

#[test]
#[ignore = "a measurement: prints a table"]
fn an_idle_day() {
    let mut scene = Scene::new(SyncOptions::default());
    scene.import(100);
    scene.start();
    scene.pass(24 * 3_600);
    scene.print("Two idle devices, a day", B);
}

/// 10,000 records with five changes each, the four edits one in a transaction and `together`
/// in each batching window; then device C joins. With `deleted`, the relay has deleted the
/// batches the current snapshot covers, as it does after its grace period.
fn joining(together: usize, deleted: bool) {
    let mut scene = Scene::new(SyncOptions::default());
    let keys = scene.import(10_000);
    for round in 0..4 {
        for (i, key) in keys.iter().enumerate() {
            let change = record(if round == 1 {
                json!({ "title": text(&mut scene.seed, 40) })
            } else {
                json!({ "done": round == 0 })
            });
            scene.world.devices[A]
                .db()
                .write(|tx| tx.update("tasks", key, &change))
                .unwrap();
            if (i + 1) % together == 0 {
                scene.sent(A);
                scene.pass(2);
            }
        }
    }
    scene.pass(300);
    let uploads: Vec<_> = [A, B]
        .map(|at| {
            scene
                .world
                .traffic
                .of(at, Way::Up)
                .find(|(name, _)| *name == "blob")
        })
        .into_iter()
        .flatten()
        .map(|(_, count)| count)
        .collect();
    println!("\nSnapshots uploaded before device C joins: {uploads:?}");
    scene.start();
    if deleted {
        let sync_id = scene.world.devices[A]
            .host
            .as_ref()
            .unwrap()
            .sync_id()
            .unwrap();
        let header = scene
            .world
            .relay
            .store()
            .inner
            .snapshot(&sync_id)
            .unwrap()
            .unwrap();
        let header = SnapshotHeader::decode(&header).unwrap();
        let frontier = &header.body().frontier;
        let covered = frontier.iter().map(|(id, (n, _))| (*id, *n)).collect();
        *scene.world.pruned.borrow_mut() = Some(covered);
    }
    let c = scene.add('C');
    scene.world.pair(A, c, CodeKind::Scanned, false);
    scene.world.settle();
    let from = if deleted {
        "a snapshot (the relay deleted what it covers)"
    } else {
        "the batches"
    };
    scene.print(
        &format!(
            "Joining from {from}: 10,000 records, five changes each, {together} edits in a batch"
        ),
        c,
    );
}

#[test]
#[ignore = "a measurement: prints a table"]
fn joining_from_batches() {
    joining(20, false);
}

#[test]
#[ignore = "a measurement: prints a table"]
fn joining_from_a_snapshot() {
    joining(20, true);
}
