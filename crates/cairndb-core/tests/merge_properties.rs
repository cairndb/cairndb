//! Property test of convergence (`spec/merge-rules.md` section 1): random writes on 2 to 4
//! devices, exchanged in random orders and in random parts, end equal on every device once each
//! holds every write: values, conflicts, delete conflicts and history. Every device's record
//! tables must also equal what its log gives.
//!
//! The number of cases and the seed come from `CAIRNDB_PROPERTY_CASES` (default 10 000) and
//! `CAIRNDB_PROPERTY_SEED` (default a fixed seed, so CI runs the same cases every time). A
//! failing case prints its own seed; `CAIRNDB_PROPERTY_CASE=<seed>` runs that case alone.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;

use cairndb_core::{CustomInput, Database, ErrorKind, Location, Schema, TestPlatform, Value};
use serde_json::json;

/// splitmix64: a small, seeded random source, so a case can be run again from its seed.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % n as u64).expect("small")
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            items.swap(i, self.below(i + 1));
        }
    }
}

const KEYS: [&str; 2] = ["k1", "k2"];
const NAMES: [&str; 3] = ["Tea", "Coffee", "Cocoa"];
const TAGS: [&str; 3] = ["a", "b", "c"];

fn schema(on_delete: &str) -> Schema {
    Schema::from_json(&json!({
        "version": 1,
        "collections": { "items": {
            "primaryKey": "id",
            "onDelete": on_delete,
            "history": "forever",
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
    let letter = b"ABCD"[index];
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

#[test]
fn devices_that_hold_the_same_writes_show_the_same_data() {
    if let Some(case) = std::env::var("CAIRNDB_PROPERTY_CASE")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        run_case(case, &mut Reached::default());
        return;
    }
    let cases: u64 = std::env::var("CAIRNDB_PROPERTY_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10_000);
    let seed: u64 = std::env::var("CAIRNDB_PROPERTY_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0x00ca_1d0b);
    let mut seeds = Random(seed);
    let mut reached = Reached::default();
    for _ in 0..cases {
        let case_seed = seeds.next();
        run_case(case_seed, &mut reached);
    }
    println!("convergence: {cases} random cases passed (seed {seed})");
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
