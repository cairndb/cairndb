//! Crash test: a child process writes to a database in a loop (inserts, updates, deletes,
//! counters, sets, bulk writes, imports, and schema moves with migration steps in small
//! batches) and is killed at a random moment. After each kill the parent opens the database
//! again and checks it:
//!
//! - it opens, and its record tables equal what its change log gives;
//! - no transaction is in part: each batch record has all its parts, and the counter that
//!   every batch adds to equals the parts the batches hold;
//! - the last transaction the child reported as committed is there;
//! - the platform's write-number record is not behind the device's writes (`spec/storage.md`
//!   section 4.5);
//! - every few kills, its change log, sent to a new device, is taken in whole, and each
//!   transaction it held after an earlier kill is unchanged: no write id is used twice.
//!
//! A second run has the child compact its log now and then (`spec/storage.md` section 5.8), so
//! kills land in compactions too. A third has it start again now and then from a snapshot's
//! content made by another device (section 5.9), keeping its own writes: after each kill the
//! database holds that device's writes whole or not at all.
//!
//! A kill ends the process but keeps what the operating system has not yet written to disk, so
//! this test does not cover a power loss.
//!
//! The child is this test binary again, run with `CAIRNDB_CRASH_CHILD` set. The number of
//! kills comes from `CAIRNDB_CRASH_KILLS` (default 20; the long run uses 200 or more) and the seed from `CAIRNDB_CRASH_SEED`.
//! It runs on the native platform, as apps do: `SystemPlatform`, a file on disk.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use cairndb::serde_json::{Value as JsonValue, json};
use cairndb::{
    Database, DeviceId, Location, OpenOptions, Platform, Query, Schema, SnapshotLoad,
    SystemPlatform, TestPlatform, Value,
};

/// The newest schema version the test moves to.
const NEWEST: u32 = 6;

/// The bound of a take's offset: a start from a snapshot under a new device id needs one in
/// `1..2^39` (`spec/storage.md` section 15.1).
const TAKE_OFFSETS: u64 = 1 << 39;

/// Version `version` of the schema. From version 2 on, each version adds a field to `items`
/// that a migration step fills from `name`, so each move translates every write.
fn schema(version: u32) -> Schema {
    let mut items = json!({
        "id": { "type": "string" },
        "name": { "type": "string" },
        "price": { "type": "number" },
        "stock": { "type": "counter" },
        "tags": { "type": "array", "items": "string", "conflicts": "set" }
    });
    for v in 2..=version {
        items[format!("n{v}")] = json!({ "type": "string" });
    }
    // History keeps the latest write only, so that compaction can remove the others.
    let mut collection = json!({
        "primaryKey": "id", "fields": items, "indexes": [["name"]], "history": { "changes": 1 }
    });
    if version >= 2 {
        collection["migrate"] = json!([
            { "from": ["name"], "set": { format!("n{version}"): { "upper": "name" } } }
        ]);
    }
    Schema::from_json(&json!({ "version": version, "collections": {
        "items": collection,
        "batches": { "primaryKey": "id", "fields": {
            "id": { "type": "string" },
            "parts": { "type": "integer" },
            "imported": { "type": "boolean" }
        } },
        "parts": { "primaryKey": "id", "fields": {
            "id": { "type": "string" },
            "batch": { "type": "string" }
        } },
        "totals": { "primaryKey": "id", "fields": {
            "id": { "type": "string" },
            "parts": { "type": "counter" }
        } }
    } }))
    .expect("the schema is valid")
}

fn schemas(newest: u32) -> Vec<Schema> {
    (1..=newest).map(schema).collect()
}

/// Opens the database with versions 1 to `newest`, moving in batches of a few writes so that a
/// move takes many SQLite transactions.
fn open(path: &Path, devices: &Path, newest: u32) -> cairndb::Result<Database> {
    Database::open_with(
        Location::File(path),
        "crash",
        &schemas(newest),
        Box::new(SystemPlatform::new(devices)?),
        OpenOptions::default().with_batch_writes(3),
    )
}

fn record(json: &JsonValue) -> BTreeMap<String, Value> {
    match Value::from_json(json) {
        Value::Object(map) => map,
        _ => panic!("a record is an object"),
    }
}

fn all() -> Query {
    Query::parse("{}").expect("a query")
}

/// splitmix64, seeded, so that a run can be repeated.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

// --- The child ------------------------------------------------------------------------------

/// The child's loop. Runs only in the child process; in a normal test run it returns at once.
#[test]
fn crash_child() {
    let Ok(dir) = std::env::var("CAIRNDB_CRASH_CHILD") else {
        return;
    };
    let dir = PathBuf::from(dir);
    let newest = u32::try_from(setting("CAIRNDB_CRASH_NEWEST", 1)).expect("small");
    let mut random = Random(setting("CAIRNDB_CRASH_CHILD_SEED", 1));
    let compact = std::env::var_os("CAIRNDB_CRASH_COMPACT").is_some();
    let content = std::env::var_os("CAIRNDB_CRASH_RESTART")
        .map(|path| std::fs::read(path).expect("the snapshot's content"));
    let mut restart = SnapshotLoad::default();
    restart.restart = true;
    let mut out = std::io::stdout().lock();
    writeln!(out, "opening")
        .and_then(|()| out.flush())
        .expect("prints");
    let mut db = open(&dir.join("db.sqlite"), &dir.join("devices"), newest).expect("opens");
    writeln!(out, "opened")
        .and_then(|()| out.flush())
        .expect("prints");
    let mut batch = db.count("batches", &all()).expect("counts");
    if db.get("totals", "all").expect("reads").is_none() {
        db.insert("totals", &record(&json!({ "id": "all" })))
            .expect("inserts");
    }
    if compact {
        compact_first(&mut db, &mut out);
    }
    loop {
        let key = format!("k{}", random.below(40));
        let name = format!("item {}", random.below(1000));
        if let Some(content) = content.as_ref().filter(|_| random.below(4) == 0) {
            // A start under a new device id moves the records of the ids it leaves by a
            // take's offset: one in `1..2^39`, drawn for each load (`spec/storage.md` section
            // 15.1). That start comes once a stop between a transaction's record and its
            // commit had the database take a new id when it opened.
            restart.offset = 1 + random.below(TAKE_OFFSETS - 1);
            db.load_snapshot(&mut content.as_slice(), &restart)
                .expect("starts again from the snapshot");
            writeln!(out, "started again")
                .and_then(|()| out.flush())
                .expect("prints");
        }
        if compact && random.below(8) == 0 {
            // A device alone holds every write it made: its whole log is a stable frontier.
            let vector = db.version_vector().expect("reads");
            db.compact_to(&vector).expect("compacts");
        }
        // Writes to `items` may fail (a record that exists, or none): that is fine here.
        let _ = match random.below(10) {
            0..=2 => {
                let parts = random.below(5) + 1;
                let id = format!("{batch:08}");
                db.write(|tx| {
                    tx.insert("batches", &record(&json!({ "id": id, "parts": parts })))?;
                    for part in 0..parts {
                        let part = record(&json!({ "id": format!("{id}-{part}"), "batch": id }));
                        tx.insert("parts", &part)?;
                    }
                    tx.add(
                        "totals",
                        "all",
                        "parts",
                        &Value::Integer(i64::try_from(parts).expect("small")),
                    )
                })
                .expect("a batch commits");
                writeln!(out, "committed {id}")
                    .and_then(|()| out.flush())
                    .expect("prints");
                batch += 1;
                Ok(())
            }
            3 => db
                .insert(
                    "items",
                    &record(&json!({ "id": key, "name": name, "price": 1.5 })),
                )
                .map(|_| ()),
            4 => db.update("items", &key, &record(&json!({ "name": name }))),
            5 => db.delete("items", &key),
            6 => db.add("items", &key, "stock", &Value::Integer(1)),
            7 => db.set_add(
                "items",
                &key,
                "tags",
                &Value::from(format!("t{}", random.below(5))),
            ),
            8 => {
                let records: Vec<_> = (0..random.below(20))
                    .map(|i| record(&json!({ "id": format!("k{}", (i * 7 + random.below(40)) % 40), "name": name })))
                    .collect();
                db.write(|tx| tx.bulk_upsert("items", &records).map(|_| ()))
            }
            _ => {
                // An import of one batch and its parts, all or nothing.
                let id = format!("{batch:08}");
                import_batch(&mut db, &id, newest, &mut random);
                writeln!(out, "committed {id}")
                    .and_then(|()| out.flush())
                    .expect("prints");
                batch += 1;
                Ok(())
            }
        };
    }
}

/// Imports batch `id` and its parts, made in another database and exported.
fn import_batch(db: &mut Database, id: &str, newest: u32, random: &mut Random) {
    let parts = random.below(4) + 1;
    let mut source = Database::open(
        Location::Memory,
        "source",
        &schemas(newest),
        Box::new(TestPlatform::new(1_000, random.next())),
    )
    .expect("opens");
    source
        .insert(
            "batches",
            &record(&json!({ "id": id, "parts": parts, "imported": true })),
        )
        .expect("inserts");
    for part in 0..parts {
        source
            .insert(
                "parts",
                &record(&json!({ "id": format!("{id}-{part}"), "batch": id })),
            )
            .expect("inserts");
    }
    let mut export = Vec::new();
    source
        .export(Some(&["batches", "parts"]), &mut export)
        .expect("exports");
    db.import(&mut export.as_slice()).expect("imports");
}

// --- The parent -----------------------------------------------------------------------------

/// A transaction's device id and first write number: the start of its canonical encoding,
/// after the array's head (`spec/storage.md` section 5.6).
fn transaction_id(bytes: &[u8]) -> Vec<u8> {
    // One byte of array head, one of byte-string head, 16 of device id, then `first`.
    let first_len = match bytes[18] & 0x1f {
        0..=23 => 1,
        24 => 2,
        25 => 3,
        26 => 5,
        _ => 9,
    };
    bytes[2..18 + first_len].to_vec()
}

/// What a child did before it was killed.
struct Run {
    /// Whether it had started to open the database.
    started: bool,
    /// Whether it had opened the database (and finished any move).
    opened: bool,
    /// How many batches it reported committed.
    commits: usize,
    /// The last batch it reported committed.
    last: Option<String>,
}

/// A few runs of updates to one record each, then a compaction: every child has something to
/// remove, so each kill may land while it does.
fn compact_first(db: &mut Database, out: &mut impl Write) {
    for n in 0..3 {
        let key = format!("c{n}");
        let _ = db.insert("items", &record(&json!({ "id": key, "name": "new" })));
        for i in 0..4 {
            db.update(
                "items",
                &key,
                &record(&json!({ "name": format!("name {i}") })),
            )
            .expect("updates");
        }
    }
    let vector = db.version_vector().expect("reads");
    db.compact_to(&vector).expect("compacts");
    writeln!(out, "compacted")
        .and_then(|()| out.flush())
        .expect("prints");
}

/// When to kill the child.
enum Kill {
    /// This long after it printed that it starts to open the database. Counting from that
    /// line, not from the start of the process, keeps where the kills land the same on a busy
    /// machine, where starting a process can take longer than the delay.
    AfterOpening(Duration),
    /// Once it printed a line that ends with this.
    AtLine(&'static str),
}

/// How long the parent waits for a line of the child before it gives up: far more than the
/// child needs, even on a busy machine.
const CHILD_LINE_WAIT: Duration = Duration::from_secs(60);

/// Collects the child's lines into `lines` until one ends with `end`, or until
/// [`CHILD_LINE_WAIT`] has passed. Returns whether that line came.
fn wait_for_line(received: &mpsc::Receiver<String>, lines: &mut Vec<String>, end: &str) -> bool {
    let until = std::time::Instant::now() + CHILD_LINE_WAIT;
    while let Some(left) = until.checked_duration_since(std::time::Instant::now()) {
        let Ok(line) = received.recv_timeout(left) else {
            return false;
        };
        let found = line.ends_with(end);
        lines.push(line);
        if found {
            return true;
        }
    }
    false
}

/// Starts the child and kills it as `kill` says.
fn run_child(dir: &Path, newest: u32, seed: u64, kill: &Kill, mode: Mode) -> Run {
    let mut command = Command::new(std::env::current_exe().expect("the test binary"));
    match mode {
        Mode::Plain => {}
        Mode::Compact => {
            command.env("CAIRNDB_CRASH_COMPACT", "1");
        }
        Mode::Restart => {
            command.env("CAIRNDB_CRASH_RESTART", dir.join(SNAPSHOT_FILE));
        }
    }
    let mut child = command
        .args(["--exact", "crash_child", "--nocapture", "--test-threads=1"])
        .env("CAIRNDB_CRASH_CHILD", dir)
        .env("CAIRNDB_CRASH_NEWEST", newest.to_string())
        .env("CAIRNDB_CRASH_CHILD_SEED", seed.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the child starts");
    let stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");
    let (lines, received) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if lines.send(line).is_err() {
                break;
            }
        }
    });
    let errors = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = std::io::Read::read_to_string(&mut stderr, &mut text);
        text
    });
    let mut lines: Vec<String> = Vec::new();
    match kill {
        Kill::AfterOpening(delay) => {
            if wait_for_line(&received, &mut lines, "opening") {
                std::thread::sleep(*delay);
            }
        }
        Kill::AtLine(end) => {
            wait_for_line(&received, &mut lines, end);
        }
    }
    let _ = child.kill();
    child.wait().expect("the child ends");
    reader.join().expect("the reader ends");
    let errors = errors.join().expect("the reader ends");
    lines.extend(received.try_iter());
    // A child that failed before the kill shows why.
    assert!(!errors.contains("panicked"), "the child failed: {errors}");
    let committed: Vec<&str> = lines
        .iter()
        .filter_map(|l| l.strip_prefix("committed "))
        .collect();
    Run {
        // The test harness prints the test's name on the same line first.
        started: lines.iter().any(|l| l.ends_with("opening")),
        opened: lines.iter().any(|l| l.ends_with("opened")),
        commits: committed.len(),
        last: committed.last().map(|&l| l.to_owned()),
    }
}

/// Opens the database after a kill and checks it whole.
fn check(
    dir: &Path,
    newest: u32,
    committed: Option<&str>,
    held_before: Option<&mut BTreeMap<Vec<u8>, Vec<u8>>>,
) {
    let db = open(&dir.join("db.sqlite"), &dir.join("devices"), newest)
        .unwrap_or_else(|e| panic!("the database opens after a kill: {e}"));
    let device = db.device_id();
    let held = db
        .version_vector()
        .expect("reads")
        .get(&device)
        .copied()
        .unwrap_or(0);
    let recorded = SystemPlatform::new(dir.join("devices"))
        .expect("a folder")
        .load_write_number(&device)
        .expect("reads");
    assert!(
        recorded.is_some_and(|r| r >= held),
        "the write-number record {recorded:?} is behind the device's {held} writes"
    );
    db.check_derived_tables()
        .unwrap_or_else(|e| panic!("the record tables equal the log after a kill: {e}"));
    let batches = db.find("batches", &all()).expect("reads").records;
    let mut counted = 0;
    for batch in &batches {
        let Some(Value::Integer(parts)) = batch.values.get("parts") else {
            panic!("batch {} has no parts", batch.key);
        };
        for part in 0..*parts {
            let key = format!("{}-{part}", batch.key);
            assert!(
                db.get("parts", &key).expect("reads").is_some(),
                "batch {} lacks part {key}: a transaction was kept in part",
                batch.key
            );
        }
        if batch.values.get("imported") != Some(&Value::Bool(true)) {
            counted += parts;
        }
    }
    let parts = db.count("parts", &all()).expect("counts");
    let expected: u64 = batches
        .iter()
        .map(|b| match b.values.get("parts") {
            Some(Value::Integer(n)) => u64::try_from(*n).expect("positive"),
            _ => 0,
        })
        .sum();
    assert_eq!(parts, expected, "parts without their batch");
    let total = db
        .get("totals", "all")
        .expect("reads")
        .and_then(|r| r.values.get("parts").cloned());
    let total = match total {
        Some(Value::Decimal(d)) => i64::try_from(d.units()).expect("small"),
        Some(Value::Integer(n)) => n,
        None => 0,
        Some(other) => panic!("a counter reads {other:?}"),
    };
    assert_eq!(
        total, counted,
        "the counter differs from the batches that added to it"
    );
    if let Some(id) = committed {
        assert!(
            db.get("batches", id).expect("reads").is_some(),
            "batch {id}, reported committed, is lost"
        );
    }
    if let Some(held_before) = held_before {
        check_log(&db, newest, held_before);
    }
    db.close().expect("closes");
}

/// Sends the database's change log to a new device, which must take it in whole and compute
/// the same records, and checks that no transaction held after an earlier kill changed.
fn check_log(db: &Database, newest: u32, held_before: &mut BTreeMap<Vec<u8>, Vec<u8>>) {
    let entries = db.entries_since(&BTreeMap::new()).expect("lists");
    for entry in &entries {
        let bytes = entry.as_bytes().to_vec();
        let id = transaction_id(&bytes);
        if let Some(before) = held_before.insert(id, bytes.clone()) {
            assert!(
                before == bytes,
                "a transaction changed under the same write ids"
            );
        }
    }
    let mut copy = Database::open(
        Location::Memory,
        "copy",
        &schemas(newest),
        Box::new(TestPlatform::new(1_000, 99)),
    )
    .expect("opens");
    let report = copy.apply(&entries).expect("applies");
    assert!(
        report.refused.is_empty(),
        "the log is refused: {:?}",
        report.refused
    );
    assert_eq!(report.held_back, 0, "the log lacks a transaction");
    for collection in ["items", "batches", "parts", "totals"] {
        assert_eq!(
            copy.find(collection, &all()).expect("reads").records,
            db.find(collection, &all()).expect("reads").records,
            "another device computes {collection} differently from the log"
        );
    }
}

#[test]
fn a_database_killed_at_any_moment_opens_whole() {
    if std::env::var_os("CAIRNDB_CRASH_CHILD").is_some() {
        return;
    }
    kill_runs(setting("CAIRNDB_CRASH_KILLS", 20), Mode::Plain);
}

/// The same, with the child compacting its log now and then: a kill part way through a
/// compaction leaves the database whole. The log is then not sent to a new device, since its
/// start is gone; the schema stays at version 1, where nothing is translated.
#[test]
fn a_database_killed_while_compacting_opens_whole() {
    if std::env::var_os("CAIRNDB_CRASH_CHILD").is_some() {
        return;
    }
    kill_runs(setting("CAIRNDB_CRASH_KILLS", 20) / 2, Mode::Compact);
}

/// The same, with the child starting again now and then from another device's snapshot while
/// it writes: a kill part way through leaves the database whole, holding that device's writes
/// whole or not at all. The schema stays at version 1, the snapshot's.
#[test]
fn a_database_killed_while_starting_again_from_a_snapshot_opens_whole() {
    if std::env::var_os("CAIRNDB_CRASH_CHILD").is_some() {
        return;
    }
    kill_runs(setting("CAIRNDB_CRASH_KILLS", 20) / 2, Mode::Restart);
}

/// What the child does besides writing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Plain,
    /// It compacts its log now and then.
    Compact,
    /// It starts again now and then from the snapshot in [`SNAPSHOT_FILE`].
    Restart,
}

/// The file, in the test's folder, of the snapshot's content the child starts again from.
const SNAPSHOT_FILE: &str = "snapshot.bin";

/// Writes the content of a snapshot of another device's whole log into the test's folder.
/// Returns that device's id and last write number.
fn make_snapshot(dir: &Path) -> (DeviceId, u64) {
    let mut other = Database::open(
        Location::Memory,
        "other",
        &schemas(1),
        Box::new(TestPlatform::new(1_000, 7)),
    )
    .expect("opens");
    for n in 0..5 {
        let item = record(&json!({ "id": format!("s{n}"), "name": "from the snapshot" }));
        other.insert("items", &item).expect("inserts");
    }
    let vector = other.version_vector().expect("reads");
    let mut content = Vec::new();
    other
        .export_snapshot(&vector, &mut content)
        .expect("exports");
    std::fs::write(dir.join(SNAPSHOT_FILE), content).expect("writes");
    let id = other.device_id();
    (id, vector[&id])
}

/// The database holds the other device's writes whole, or none of them.
fn check_restart(dir: &Path, (id, last): (DeviceId, u64)) -> bool {
    let db = open(&dir.join("db.sqlite"), &dir.join("devices"), 1).expect("opens");
    let held = db.version_vector().expect("reads").get(&id).copied();
    assert!(
        held.is_none() || held == Some(last),
        "the snapshot's writes are held in part: {held:?} of {last}"
    );
    for n in 0..5 {
        let item = db.get("items", &format!("s{n}")).expect("reads");
        assert_eq!(item.is_some(), held.is_some(), "item s{n} of the snapshot");
    }
    db.close().expect("closes");
    held.is_some()
}

fn kill_runs(kills: u64, mode: Mode) {
    let compact = mode == Mode::Compact;
    let mut random = Random(setting("CAIRNDB_CRASH_SEED", 0x5eed));
    let dir = std::env::temp_dir().join(format!(
        "cairndb-crash-{}-{}",
        std::process::id(),
        match mode {
            Mode::Plain => "plain",
            Mode::Compact => "compact",
            Mode::Restart => "restart",
        }
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a folder");
    let (mut before_open, mut while_opening, mut writing, mut commits) = (0, 0, 0, 0);
    let mut held_before = BTreeMap::new();
    let mut started_again = false;
    let other = (mode == Mode::Restart).then(|| make_snapshot(&dir));
    if compact {
        // One child runs until it compacted, so the database has something compacted whatever
        // the kills below land on; each later child compacts again as it starts.
        let run = run_child(&dir, 1, 1, &Kill::AtLine("compacted"), mode);
        assert!(run.opened, "the first child never opened");
        check(&dir, 1, run.last.as_deref(), None);
    }
    // Each kill waits for the child to start opening, so it lands while the child opens, moves
    // or writes. A kill before that, of a child that never printed its first line, counts for
    // nothing: run until `kills` kills landed after it.
    let mut run_number = 0_u64;
    while while_opening + writing < kills {
        assert!(
            run_number < 3 * kills,
            "too few kills land after the child starts"
        );
        // The newest version grows through the run, so that kills land in moves too.
        let done = (while_opening + writing).min(kills - 1);
        let newest = if mode == Mode::Plain {
            (1 + u32::try_from(done * u64::from(NEWEST) / kills).expect("small")).min(NEWEST)
        } else {
            1
        };
        let seed = random.next();
        let delay = Duration::from_millis(random.below(200));
        let run = run_child(&dir, newest, seed, &Kill::AfterOpening(delay), mode);
        match (run.started, run.opened) {
            (false, _) => before_open += 1,
            (true, false) => while_opening += 1,
            (true, true) => writing += 1,
        }
        commits += run.commits;
        // A start again makes the child's unsent writes again under the same write ids.
        let full = mode == Mode::Plain && run_number % 10 == 9;
        check(
            &dir,
            newest,
            run.last.as_deref(),
            full.then_some(&mut held_before),
        );
        if let Some(other) = other {
            started_again |= check_restart(&dir, other);
        }
        run_number += 1;
    }
    if let Some(other) = other.filter(|_| !started_again) {
        // On a busy machine every kill may land before the child started again: one more
        // child runs until it did, so the run checks at least one start whatever the timing.
        let run = run_child(&dir, 1, random.next(), &Kill::AtLine("started again"), mode);
        assert!(run.opened, "the last child never opened");
        writing += 1;
        commits += run.commits;
        check(&dir, 1, run.last.as_deref(), None);
        started_again = check_restart(&dir, other);
        run_number += 1;
    }
    eprintln!(
        "{run_number} kills: {before_open} before opening, {while_opening} while opening or moving, {writing} while writing; {commits} batches committed"
    );
    // The kills land while the database writes, and in a long run also while it opens (and
    // moves): few kills land there, so a short run may have none.
    assert!(writing > 0 && (kills < 100 || while_opening > 0));
    assert!(
        other.is_none() || started_again,
        "the child never started again from the snapshot"
    );
    if compact {
        let db = open(&dir.join("db.sqlite"), &dir.join("devices"), 1).expect("opens");
        assert!(
            !db.compacted().expect("reads").is_empty(),
            "the child never compacted anything"
        );
        db.close().expect("closes");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A database stopped after it recorded a transaction's write number and before the
/// transaction committed takes a new device id when it opens again (`spec/storage.md` section
/// 4.5), so its earlier writes are under an id that is no longer the current one. A start
/// again from a snapshot then cannot make them again in place: it needs a take's offset
/// (section 15.1), and with one it holds the snapshot's writes whole.
#[test]
fn a_database_that_took_a_new_id_after_a_stop_starts_again_from_a_snapshot() {
    if std::env::var_os("CAIRNDB_CRASH_CHILD").is_some() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("cairndb-crash-{}-new-id", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a folder");
    let other = make_snapshot(&dir);
    let (path, devices) = (dir.join("db.sqlite"), dir.join("devices"));
    let mut db = open(&path, &devices, 1).expect("opens");
    for n in 0..3 {
        let item = record(&json!({ "id": format!("k{n}"), "name": "before the stop" }));
        db.insert("items", &item).expect("inserts");
    }
    let first = db.device_id();
    let held = db.version_vector().expect("reads")[&first];
    db.close().expect("closes");
    // The stop: the record holds the next transaction's write number, the file does not.
    SystemPlatform::new(&devices)
        .expect("a folder")
        .store_write_number(&first, held + 1)
        .expect("writes");
    let mut db = open(&path, &devices, 1).expect("opens");
    assert_ne!(
        db.device_id(),
        first,
        "the database kept its id after the stop"
    );
    let mut load = SnapshotLoad::default();
    load.restart = true;
    let content = std::fs::read(dir.join(SNAPSHOT_FILE)).expect("reads");
    // Without an offset the start is refused before it changes anything.
    let refused = db
        .load_snapshot(&mut content.as_slice(), &load)
        .expect_err("a start under a new id without an offset");
    assert_eq!(refused.kind(), cairndb::ErrorKind::InvalidValue);
    db.close().expect("closes");
    assert!(
        !check_restart(&dir, other),
        "a refused start took writes in"
    );
    check(&dir, 1, None, None);
    let mut db = open(&path, &devices, 1).expect("opens");
    load.offset = TAKE_OFFSETS - 1;
    db.load_snapshot(&mut content.as_slice(), &load)
        .expect("starts again from the snapshot");
    db.close().expect("closes");
    assert!(check_restart(&dir, other), "the snapshot is not held");
    check(&dir, 1, None, None);
    let _ = std::fs::remove_dir_all(&dir);
}
