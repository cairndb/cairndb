//! Property test of convergence (`spec/merge-rules.md` section 1): random writes on 2 to 4
//! devices, exchanged in random orders and in random parts, end equal on every device once each
//! holds every write: values, conflicts, delete conflicts and history. Every device's record
//! tables must also equal what its log gives.
//!
//! A second property covers quarantine and take-back for sync (`spec/storage.md` section 5.7):
//! after random cut-offs and late frontiers, a device's records equal what a fresh device that
//! receives its log computes, and once every one is lifted they equal the other devices'.
//!
//! A third covers compaction (`spec/storage.md` section 5.8): a device compacted at a frontier
//! every device held shows what a device holding the same log uncompacted shows, before and
//! after the writes made since are exchanged.
//!
//! The number of cases and the seed come from `CAIRNDB_MERGE_CASES` (default 10 000) and
//! `CAIRNDB_MERGE_SEED` (default a fixed seed, so CI runs the same cases every time). A
//! failing case prints its own seed; `CAIRNDB_MERGE_CASE=<seed>` runs that case alone.

// The random source is shared with the property tests inside the crate.
#[path = "../src/test_random.rs"]
mod random;

use random::Random;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;

use cairndb_core::{
    CustomInput, Database, DeviceId, ErrorKind, Location, Schema, TestPlatform, Value,
};
use serde_json::json;

const KEYS: [&str; 2] = ["k1", "k2"];
const NAMES: [&str; 3] = ["Tea", "Coffee", "Cocoa"];
const TAGS: [&str; 3] = ["a", "b", "c"];

fn schema(on_delete: &str) -> Schema {
    schema_with(on_delete, &json!("forever"))
}

fn schema_with(on_delete: &str, history: &serde_json::Value) -> Schema {
    Schema::from_json(&json!({
        "version": 1,
        "collections": { "items": {
            "primaryKey": "id",
            "onDelete": on_delete,
            "history": history,
            "fields": {
                "id": { "type": "string" },
                "name": { "type": "string" },
                "price": { "type": "number", "conflicts": "lastWins" },
                "level": { "type": "integer", "conflicts": "custom:test.max" },
                "stock": { "type": "counter" },
                "tags": { "type": "array", "items": "string", "conflicts": "set" },
                "meta": { "type": "object", "fields": { "note": { "type": "string" } } }
            }
        } }
    }))
    .expect("the schema is valid")
}

fn test_max(input: &CustomInput<'_>) -> Result<Value, String> {
    input
        .versions
        .iter()
        .filter_map(|v| match v.value {
            Value::Integer(i) => Some(i),
            _ => None,
        })
        .max()
        .map_or(Ok(Value::Null), |i| Ok(Value::Integer(i)))
}

struct Device {
    db: Database,
    platform: Arc<TestPlatform>,
}

fn open(index: usize, schema: &Schema) -> Device {
    let letter = b"ABCDE"[index];
    let platform = Arc::new(TestPlatform::new(0, index as u64 + 1).with_device_byte(letter));
    let mut db = Database::open(
        Location::Memory,
        "test",
        std::slice::from_ref(schema),
        Box::new(Arc::clone(&platform)),
    )
    .expect("opens");
    db.register_rule("test.max", test_max).expect("registers");
    Device { db, platform }
}

fn values(pairs: &[(&str, Value)]) -> BTreeMap<String, Value> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), v.clone()))
        .collect()
}

fn maybe_name(random: &mut Random) -> Value {
    if random.chance(15) {
        Value::Null
    } else {
        Value::from(*random.pick(&NAMES))
    }
}

/// One random write. It may fail with an error a real app can meet (the record exists, is not
/// there, or has no conflict); a failed write writes nothing.
fn random_write(random: &mut Random, device: &mut Device) {
    let key = *random.pick(&KEYS);
    let db = &mut device.db;
    let level = i64::try_from(random.below(5)).expect("small");
    // Mostly inserts where the device has no record, and edits where it has one; deletes are
    // rarer, so that edits can compete with them.
    let exists = db.get("items", key).expect("reads").is_some();
    let choice = if exists {
        if random.below(12) == 0 {
            5
        } else {
            *random.pick(&[2, 3, 4, 6, 7, 8, 9, 10])
        }
    } else if random.chance(70) {
        0
    } else {
        2 + random.below(9)
    };
    let result = match choice {
        0 | 1 => db
            .insert(
                "items",
                &values(&[
                    ("id", Value::from(key)),
                    ("name", maybe_name(random)),
                    ("price", Value::Integer(level)),
                    ("level", Value::Integer(level)),
                    ("stock", Value::Integer(level)),
                    ("tags", Value::Array(vec![Value::from(*random.pick(&TAGS))])),
                ]),
            )
            .map(|_| ()),
        2 => db.update("items", key, &values(&[("name", maybe_name(random))])),
        3 => db.update(
            "items",
            key,
            &values(&[
                ("price", Value::Integer(level)),
                ("meta.note", maybe_name(random)),
            ]),
        ),
        4 => db.update("items", key, &values(&[("level", Value::Integer(level))])),
        5 => db.delete("items", key),
        6 => db.add("items", key, "stock", &Value::Integer(level - 2)),
        7 => db.set_add("items", key, "tags", &Value::from(*random.pick(&TAGS))),
        8 => db.set_remove("items", key, "tags", &Value::from(*random.pick(&TAGS))),
        9 => {
            let field = *random.pick(&["name", "meta.note", "level"]);
            db.resolve("items", key, field, &maybe_name(random))
                .or_else(|e| {
                    // `level` takes integers: resolve it with one.
                    if e.kind() == ErrorKind::InvalidValue {
                        db.resolve("items", key, field, &Value::Integer(level))
                    } else {
                        Err(e)
                    }
                })
        }
        _ => db.resolve_delete("items", key, random.chance(50)),
    };
    if let Err(e) = result {
        assert!(
            matches!(
                e.kind(),
                ErrorKind::Exists | ErrorKind::NotFound | ErrorKind::NoConflict
            ),
            "unexpected error {e}"
        );
    }
}

/// Sends some of the entries `from` holds that `to` lacks, in a random order.
fn random_send(random: &mut Random, devices: &mut [Device], from: usize, to: usize) -> usize {
    // Sometimes everything from the start, so the receiver also gets entries it holds.
    let vector = if random.chance(20) {
        BTreeMap::new()
    } else {
        devices[to].db.version_vector().expect("a vector")
    };
    let mut entries = devices[from].db.entries_since(&vector).expect("entries");
    random.shuffle(&mut entries);
    if random.chance(50) {
        let keep = random.below(entries.len() + 1);
        entries.truncate(keep);
    }
    let report = devices[to].db.apply(&entries).expect("applies");
    assert!(report.refused.is_empty(), "refused: {report:?}");
    report.held_back
}

/// Exchanges entries until every device holds every write.
fn sync_all(devices: &mut [Device]) {
    loop {
        let mut moved = false;
        for from in 0..devices.len() {
            for to in 0..devices.len() {
                if from == to {
                    continue;
                }
                let vector = devices[to].db.version_vector().expect("a vector");
                let entries = devices[from].db.entries_since(&vector).expect("entries");
                let report = devices[to].db.apply(&entries).expect("applies");
                assert!(
                    report.refused.is_empty() && report.held_back == 0,
                    "{report:?}"
                );
                moved |= report.applied > 0;
            }
        }
        if !moved {
            return;
        }
    }
}

/// Everything a device shows for the records of the case.
fn state(db: &Database) -> String {
    let mut out = String::new();
    for key in KEYS {
        let _ = write!(
            out,
            "{key}: {:?}\n  conflicts: {:?}\n  history: {:?}\n",
            db.get("items", key).expect("reads"),
            db.conflicts("items", key).expect("reads conflicts"),
            db.history("items", key).expect("reads history"),
        );
    }
    out
}

/// What the cases reached, to show the property test covers the interesting states.
#[derive(Default)]
struct Reached {
    field_conflicts: usize,
    delete_conflicts: usize,
    deleted: usize,
    held_back: usize,
}

fn run_case(seed: u64, reached: &mut Reached) {
    let mut random = Random(seed);
    let on_delete = *random.pick(&["keepBoth", "editWins", "deleteWins"]);
    let schema = schema(on_delete);
    let count = 2 + random.below(3);
    let mut devices: Vec<Device> = (0..count).map(|i| open(i, &schema)).collect();
    let steps = 6 + random.below(16);
    for _ in 0..steps {
        if random.chance(35) {
            let from = random.below(count);
            let to = (from + 1 + random.below(count - 1)) % count;
            reached.held_back += random_send(&mut random, &mut devices, from, to);
        } else {
            let index = random.below(count);
            let time = 1000 + i64::try_from(random.below(40)).expect("small") * 100;
            devices[index].platform.set_time(time);
            random_write(&mut random, &mut devices[index]);
        }
    }
    sync_all(&mut devices);
    for key in KEYS {
        match devices[0].db.conflicts("items", key).expect("reads") {
            None => reached.deleted += 1,
            Some(c) => {
                reached.field_conflicts += usize::from(!c.fields.is_empty());
                reached.delete_conflicts += usize::from(c.delete.is_some());
            }
        }
    }
    let first = state(&devices[0].db);
    for (index, device) in devices.iter().enumerate() {
        device
            .db
            .check_derived_tables()
            .unwrap_or_else(|e| panic!("seed {seed}: device {index}: {e}"));
        let shown = state(&device.db);
        assert_eq!(
            shown, first,
            "seed {seed}: device {index} differs from device 0"
        );
        assert!(
            device.db.take_rule_failures().is_empty(),
            "seed {seed}: test.max failed"
        );
    }
}

/// The random cases, in parts that a test runner runs side by side.
mod devices_that_hold_the_same_writes_show_the_same_data {
    use super::run_part;

    #[test]
    fn part_one() {
        run_part(0);
    }

    #[test]
    fn part_two() {
        run_part(1);
    }

    #[test]
    fn part_three() {
        run_part(2);
    }

    #[test]
    fn part_four() {
        run_part(3);
    }

    #[test]
    fn part_five() {
        run_part(4);
    }

    #[test]
    fn part_six() {
        run_part(5);
    }

    #[test]
    fn part_seven() {
        run_part(6);
    }

    #[test]
    fn part_eight() {
        run_part(7);
    }
}

const PARTS: u64 = 8;

/// Runs one part of the cases; a single case asked for runs in the first part.
fn run_part(part: u64) {
    if let Some(case) = random::optional_setting("MERGE", "CASE") {
        if part == 0 {
            run_case(case, &mut Reached::default());
        }
        return;
    }
    let cases: u64 = random::setting("MERGE", "CASES", 10_000);
    let seed: u64 = random::setting("MERGE", "SEED", 0x00ca_1d0b);
    let mut reached = Reached::default();
    for case_seed in random::part_of_cases(seed, cases, part, PARTS) {
        run_case(case_seed, &mut reached);
    }
    println!("convergence: {cases} random cases, part {part} of {PARTS}, passed (seed {seed})");
    println!(
        "records at the end: {} with field conflicts, {} with delete conflicts, {} deleted or never made; {} entries held back on the way",
        reached.field_conflicts, reached.delete_conflicts, reached.deleted, reached.held_back
    );
    if cases >= 1000 {
        assert!(
            reached.field_conflicts > 0
                && reached.delete_conflicts > 0
                && reached.deleted > 0
                && reached.held_back > 0,
            "the cases no longer reach every interesting state"
        );
    }
}

/// Random cut-offs and late frontiers on device 0, after every device holds every write.
fn run_take_back_case(seed: u64, reached: &mut (usize, usize)) {
    let mut random = Random(seed);
    let schema = schema(random.pick(&["keepBoth", "editWins", "deleteWins"]));
    let count = 2 + random.below(3);
    let mut devices: Vec<Device> = (0..count).map(|i| open(i, &schema)).collect();
    for _ in 0..4 + random.below(12) {
        if random.chance(30) {
            let from = random.below(count);
            let to = (from + 1 + random.below(count - 1)) % count;
            random_send(&mut random, &mut devices, from, to);
        } else {
            let index = random.below(count);
            let time = 1000 + i64::try_from(random.below(40)).expect("small") * 100;
            devices[index].platform.set_time(time);
            random_write(&mut random, &mut devices[index]);
        }
    }
    sync_all(&mut devices);
    let ids: Vec<_> = devices.iter().map(|d| d.db.device_id()).collect();
    let held = devices[0].db.version_vector().expect("a vector");
    // A write number from 0 to one past the last held of `id`.
    let number = |random: &mut Random, id: DeviceId| -> u64 {
        let top = held.get(&id).copied().unwrap_or(0);
        random.next() % (top + 2)
    };
    for _ in 0..=random.below(5) {
        let report = if random.chance(50) {
            let id = ids[1 + random.below(count - 1)];
            let last = if random.chance(25) {
                None
            } else {
                Some(number(&mut random, id))
            };
            devices[0].db.cutoff(id, last).expect("cut-off")
        } else {
            let mut frontiers = Vec::new();
            for _ in 0..random.below(3) {
                let mut frontier = BTreeMap::new();
                for _ in 0..=random.below(2) {
                    let id = *random.pick(&ids);
                    frontier.insert(id, number(&mut random, id));
                }
                frontiers.push(frontier);
            }
            devices[0].db.late(&frontiers).expect("late")
        };
        reached.0 += report.quarantined;
        reached.1 += report.taken_back;
        let db = &devices[0].db;
        db.check_derived_tables()
            .unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        let mut fresh = open(4, &schema);
        let log = db.entries_since(&BTreeMap::new()).expect("entries");
        let applied = fresh.db.apply(&log).expect("applies");
        assert!(
            applied.refused.is_empty() && applied.held_back == 0,
            "seed {seed}: the log is not whole: {applied:?}"
        );
        assert_eq!(
            state(&fresh.db),
            state(db),
            "seed {seed}: differs from its log"
        );
    }
    for id in &ids[1..] {
        devices[0].db.cutoff(*id, None).expect("cut-off");
    }
    devices[0].db.late(&[]).expect("late");
    assert_eq!(
        state(&devices[0].db),
        state(&devices[1].db),
        "seed {seed}: differs once every rule is lifted"
    );
}

#[test]
fn taking_transactions_back_gives_what_receiving_them_gives() {
    if let Some(case) = random::optional_setting("TAKEBACK", "CASE") {
        run_take_back_case(case, &mut (0, 0));
        return;
    }
    let cases: u64 = random::setting("TAKEBACK", "CASES", 300);
    let seed: u64 = random::setting("TAKEBACK", "SEED", 0x00ca_1d0c);
    let mut seeds = Random(seed);
    let mut reached = (0, 0);
    for _ in 0..cases {
        run_take_back_case(seeds.next(), &mut reached);
    }
    println!(
        "take-back: {cases} random cases passed (seed {seed}); {} transactions quarantined, {} taken back",
        reached.0, reached.1
    );
    if cases >= 100 {
        assert!(
            reached.0 > 0 && reached.1 > 0,
            "the cases no longer quarantine and take back"
        );
    }
}

/// What every device holds now: every write made from here on saw it.
fn held_by_all(devices: &[Device]) -> BTreeMap<DeviceId, u64> {
    let vectors: Vec<_> = devices
        .iter()
        .map(|d| d.db.version_vector().expect("a vector"))
        .collect();
    let mut frontier = BTreeMap::new();
    for id in vectors.iter().flat_map(BTreeMap::keys) {
        let low = vectors
            .iter()
            .map(|v| v.get(id).copied().unwrap_or(0))
            .min()
            .unwrap_or(0);
        if low > 0 {
            frontier.insert(*id, low);
        }
    }
    frontier
}

/// The entries a device with `vector` lacks, in byte order: devices that took the same
/// entries in another order list them in another order.
fn sorted_entries(db: &Database, vector: &BTreeMap<DeviceId, u64>) -> Vec<Vec<u8>> {
    let mut entries: Vec<Vec<u8>> = db
        .entries_since(vector)
        .expect("entries")
        .into_iter()
        .map(cairndb_core::Entry::into_bytes)
        .collect();
    entries.sort();
    entries
}

/// Device 0, its twin and device 1 show the same once the twin took in the later writes.
fn the_same_after_later_writes(seed: u64, devices: &[Device], twin: &mut Device) {
    for from in [1, 0] {
        let vector = twin.db.version_vector().expect("a vector");
        let entries = devices[from].db.entries_since(&vector).expect("entries");
        twin.db.apply(&entries).expect("applies");
    }
    devices[0]
        .db
        .check_derived_tables()
        .unwrap_or_else(|e| panic!("seed {seed}: {e}"));
    assert_eq!(
        state(&devices[0].db),
        state(&twin.db),
        "seed {seed}: differs after later writes"
    );
    assert_eq!(
        state(&devices[0].db),
        state(&devices[1].db),
        "seed {seed}: differs from the other devices"
    );
}

/// A random history; device 0 compacts at a frontier every device held part way, and must
/// show what a twin holding its log uncompacted shows, before and after more writes.
fn run_compaction_case(seed: u64, removed: &mut u64) {
    let mut random = Random(seed);
    let history = random
        .pick(&[
            json!("off"),
            json!({ "changes": 1 }),
            json!({ "changes": 3 }),
        ])
        .clone();
    let schema = schema_with(
        random.pick(&["keepBoth", "editWins", "deleteWins"]),
        &history,
    );
    let count = 2 + random.below(3);
    let mut devices: Vec<Device> = (0..count).map(|i| open(i, &schema)).collect();
    let steps = 12 + random.below(24);
    let at = steps / 2 + random.below(steps / 2);
    let mut frontier: BTreeMap<DeviceId, u64> = BTreeMap::new();
    // Sometimes one device makes most writes before the frontier, so that runs of updates
    // replace each other; device 0 sends nothing once compacted (its log no longer starts at
    // the beginning), and later writes reach it by `sync_all`.
    let writer = random.chance(50).then(|| random.below(count));
    let step = |random: &mut Random, devices: &mut Vec<Device>, sends: bool| {
        if sends && random.chance(35) {
            let from = random.below(count);
            let to = (from + 1 + random.below(count - 1)) % count;
            random_send(random, devices, from, to);
        } else {
            let index = match writer {
                Some(w) if sends && random.chance(80) => w,
                _ => random.below(count),
            };
            let time = 1000 + i64::try_from(random.below(40)).expect("small") * 100;
            devices[index].platform.set_time(time);
            random_write(random, &mut devices[index]);
        }
    };
    for s in 0..steps {
        if s == at {
            // Sometimes every device first takes in every write.
            if random.chance(70) {
                sync_all(&mut devices);
            }
            frontier = held_by_all(&devices);
        }
        step(&mut random, &mut devices, true);
    }
    let mut twin = open(4, &schema);
    let log = devices[0]
        .db
        .entries_since(&BTreeMap::new())
        .expect("entries");
    twin.db.apply(&log).expect("applies");
    let report = devices[0].db.compact_to(&frontier).expect("compacts");
    *removed += report.writes;
    let db = &devices[0].db;
    db.check_derived_tables()
        .unwrap_or_else(|e| panic!("seed {seed}: {e}"));
    assert_eq!(
        state(db),
        state(&twin.db),
        "seed {seed}: compaction changed what the device shows"
    );
    for (id, last) in db.compacted().expect("reads") {
        assert!(
            frontier.get(&id).is_some_and(|&f| last <= f),
            "seed {seed}: removed above the frontier"
        );
    }
    // The start of the log is refused once anything went.
    let whole = db.entries_since(&BTreeMap::new()).map_err(|e| e.kind());
    assert_eq!(
        whole.err(),
        (report.transactions > 0).then_some(ErrorKind::InvalidValue)
    );
    // A vector at the frontier still gets what it lacks, as from the twin.
    assert!(
        sorted_entries(&devices[0].db, &frontier) == sorted_entries(&twin.db, &frontier),
        "seed {seed}: gives other entries above the frontier"
    );
    // Entries sent again are known by their kept transaction rows.
    let again = devices[1]
        .db
        .entries_since(&BTreeMap::new())
        .expect("entries");
    let report = devices[0].db.apply(&again).expect("applies");
    assert!(report.refused.is_empty(), "seed {seed}: {report:?}");
    for _ in 0..random.below(10) {
        step(&mut random, &mut devices, false);
    }
    sync_all(&mut devices);
    the_same_after_later_writes(seed, &devices, &mut twin);
}

#[test]
fn a_compacted_log_shows_what_the_whole_log_shows() {
    if let Some(case) = random::optional_setting("COMPACT", "CASE") {
        run_compaction_case(case, &mut 0);
        return;
    }
    let cases: u64 = random::setting("COMPACT", "CASES", 500);
    let seed: u64 = random::setting("COMPACT", "SEED", 0x00ca_1d0e);
    let mut seeds = Random(seed);
    let mut removed = 0;
    for _ in 0..cases {
        run_compaction_case(seeds.next(), &mut removed);
    }
    println!("compaction: {cases} random cases passed (seed {seed}); {removed} writes removed");
    if cases >= 100 {
        assert!(removed > 0, "the cases no longer remove anything");
    }
}
