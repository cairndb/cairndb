//! Property test of data migrations (`spec/migrations.md`): random writes on 2 or 3 devices
//! across three schema versions, with built-in and custom steps, value and delete steps, and a
//! step that fails for some inputs. Devices move up at random times and exchange entries in
//! random orders and parts. Once every device runs the newest version and holds every write,
//! each shows the same values, conflicts and history, and each device's derived tables,
//! translations included, equal a fresh translation of its log.
//!
//! The number of cases and the seed come from `CAIRNDB_MIGRATE_CASES` (default 1000) and
//! `CAIRNDB_PROPERTY_SEED` (default a fixed seed). A failing case prints its own seed;
//! `CAIRNDB_PROPERTY_CASE=<seed>` runs that case alone.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;

use cairndb_core::{
    Database, ErrorKind, Location, Migrations, OpenOptions, Schema, TestPlatform, Value,
};
use serde_json::json;

/// splitmix64, as in the merge property test.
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
const WORDS: [&str; 4] = ["Ada", "Bo", "Fail", "Cy"];
const STATUSES: [&str; 3] = ["live", "gone", "old"];

/// Version 1: a person's name in two fields.
fn v1(on_delete: &str) -> serde_json::Value {
    json!({
        "version": 1,
        "collections": { "items": {
            "primaryKey": "id",
            "onDelete": on_delete,
            "history": "forever",
            "fields": {
                "id": { "type": "string" },
                "first": { "type": "string" },
                "last": { "type": "string" },
                "price": { "type": "integer", "conflicts": "lastWins" },
                "status": { "type": "string" }
            }
        } }
    })
}

/// Version 2: the two fields joined into one; records whose status is `gone` deleted.
fn v2(on_delete: &str) -> serde_json::Value {
    json!({
        "version": 2,
        "collections": { "items": {
            "primaryKey": "id",
            "onDelete": on_delete,
            "history": "forever",
            "fields": {
                "id": { "type": "string" },
                "name": { "type": "string" },
                "price": { "type": "integer", "conflicts": "lastWins" },
                "status": { "type": "string" }
            },
            "migrate": [
                { "from": ["first", "last"], "set": { "name": { "join": ["first", "last"], "by": " " } } },
                { "from": ["status"], "deleteIf": { "status": "gone" } }
            ]
        } }
    })
}

/// Version 3: a title from a custom function that fails for some names; old free records
/// deleted by a custom function.
fn v3(on_delete: &str) -> serde_json::Value {
    json!({
        "version": 3,
        "collections": { "items": {
            "primaryKey": "id",
            "onDelete": on_delete,
            "history": "forever",
            "fields": {
                "id": { "type": "string" },
                "name": { "type": "string" },
                "title": { "type": "string" },
                "price": { "type": "integer", "conflicts": "lastWins" },
                "status": { "type": "string" }
            },
            "migrate": [
                { "from": ["name"], "to": ["title"], "run": "test.shout",
                  "examples": [ { "input": { "name": "Ada Bo" }, "output": { "title": "ADA BO!" } } ] },
                { "from": ["price", "status"], "delete": "test.oldFree",
                  "examples": [
                    { "input": { "price": 0, "status": "old" }, "output": true },
                    { "input": { "price": 1, "status": "old" }, "output": false }
                  ] }
            ]
        } }
    })
}

fn schemas(on_delete: &str) -> Vec<Schema> {
    [v1(on_delete), v2(on_delete), v3(on_delete)]
        .iter()
        .map(|j| Schema::from_json(j).expect("the schema is valid"))
        .collect()
}

fn migrations() -> Migrations {
    Migrations::new()
        .with("test.shout", |input| match input.get("name") {
            None => Ok(Value::Object(BTreeMap::new())),
            Some(Value::String(name)) if name.contains("Fail") => {
                Err("names with Fail fail".to_owned())
            }
            Some(Value::String(name)) => Ok(Value::Object(BTreeMap::from([(
                "title".to_owned(),
                Value::String(format!("{}!", name.to_uppercase())),
            )]))),
            Some(other) => Err(format!("not a string: {other:?}")),
        })
        .with("test.oldFree", |input| {
            let free = matches!(input.get("price"), Some(Value::Integer(0)));
            let old = matches!(input.get("status"), Some(Value::String(s)) if s == "old");
            Ok(Value::Bool(free && old))
        })
}

struct Device {
    db: Database,
    platform: Arc<TestPlatform>,
    version: usize,
}

fn open(index: usize, schemas: &[Schema], version: usize) -> Device {
    let letter = b"ABC"[index];
    let platform = Arc::new(TestPlatform::new(0, index as u64 + 1).with_device_byte(letter));
    let db = Database::open_with(
        Location::Memory,
        "test",
        &schemas[..version],
        Box::new(Arc::clone(&platform)),
        OpenOptions {
            migrations: migrations(),
            batch_writes: 3,
            ..OpenOptions::default()
        },
    )
    .expect("opens");
    Device {
        db,
        platform,
        version,
    }
}

fn values(pairs: &[(&str, Value)]) -> BTreeMap<String, Value> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), v.clone()))
        .collect()
}

fn maybe(random: &mut Random, items: &[&str]) -> Value {
    if random.chance(10) {
        Value::Null
    } else {
        Value::from(*random.pick(items))
    }
}

/// One random write in the shape of the device's version.
fn random_write(random: &mut Random, device: &mut Device) {
    let key = *random.pick(&KEYS);
    let version = device.version;
    let db = &mut device.db;
    let price = Value::Integer(i64::try_from(random.below(3)).expect("small"));
    let exists = db.get("items", key).expect("reads").is_some();
    let name_fields: Vec<(&str, Value)> = if version == 1 {
        vec![
            ("first", maybe(random, &WORDS)),
            ("last", maybe(random, &WORDS)),
        ]
    } else {
        vec![("name", maybe(random, &WORDS))]
    };
    let choice = if exists {
        random.below(10)
    } else if random.chance(75) {
        10
    } else {
        random.below(10)
    };
    let result = match choice {
        0..=2 => {
            let mut changes = name_fields.clone();
            if random.chance(50) {
                changes.truncate(1);
            }
            db.update("items", key, &values(&changes))
        }
        3 | 4 => db.update(
            "items",
            key,
            &values(&[("status", maybe(random, &STATUSES))]),
        ),
        5 | 6 => db.update("items", key, &values(&[("price", price)])),
        7 => db.delete("items", key),
        8 => {
            let field = if version == 1 { "first" } else { "name" };
            db.resolve("items", key, field, &maybe(random, &WORDS))
        }
        9 if version == 3 && random.chance(30) => {
            db.update("items", key, &values(&[("title", maybe(random, &WORDS))]))
        }
        9 => db.resolve_delete("items", key, random.chance(50)),
        _ => {
            let mut fields = name_fields;
            fields.push(("id", Value::from(key)));
            fields.push(("price", price));
            fields.push(("status", maybe(random, &STATUSES)));
            db.insert("items", &values(&fields)).map(|_| ())
        }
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
fn random_send(random: &mut Random, devices: &mut [Device], from: usize, to: usize) {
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

#[derive(Default)]
struct Reached {
    titled: usize,
    failed: usize,
    deleted: usize,
    conflicts: usize,
}

fn run_case(seed: u64, reached: &mut Reached) {
    let mut random = Random(seed);
    let on_delete = *random.pick(&["keepBoth", "editWins", "deleteWins"]);
    let schemas = schemas(on_delete);
    let count = 2 + random.below(2);
    let mut devices: Vec<Device> = (0..count)
        .map(|i| open(i, &schemas, 1 + usize::from(random.chance(20))))
        .collect();
    let steps = 8 + random.below(20);
    for _ in 0..steps {
        let roll = random.below(100);
        if roll < 30 {
            let from = random.below(count);
            let to = (from + 1 + random.below(count - 1)) % count;
            random_send(&mut random, &mut devices, from, to);
        } else if roll < 40 {
            let index = random.below(count);
            let device = &mut devices[index];
            if device.version < 3 {
                device.version += 1;
                device
                    .db
                    .migrate(&schemas[..device.version])
                    .unwrap_or_else(|e| panic!("seed {seed}: moves up: {e}"));
            }
        } else {
            let index = random.below(count);
            let time = 1000 + i64::try_from(random.below(40)).expect("small") * 100;
            devices[index].platform.set_time(time);
            random_write(&mut random, &mut devices[index]);
        }
    }
    for device in &mut devices {
        if device.version < 3 {
            device.version = 3;
            device
                .db
                .migrate(&schemas)
                .unwrap_or_else(|e| panic!("seed {seed}: moves up: {e}"));
        }
    }
    sync_all(&mut devices);
    let first = state(&devices[0].db);
    for (index, device) in devices.iter().enumerate() {
        device
            .db
            .check_derived_tables()
            .unwrap_or_else(|e| panic!("seed {seed}: device {index}: {e}\n{first}"));
        let shown = state(&device.db);
        assert_eq!(
            shown, first,
            "seed {seed}: device {index} differs from device 0"
        );
        reached.failed += usize::from(!device.db.take_migration_failures().is_empty());
    }
    for key in KEYS {
        match devices[0].db.conflicts("items", key).expect("reads") {
            None => reached.deleted += 1,
            Some(c) => {
                reached.conflicts += usize::from(!c.fields.is_empty() || c.delete.is_some());
                reached.titled += usize::from(
                    devices[0]
                        .db
                        .get("items", key)
                        .expect("reads")
                        .is_some_and(|r| r.values.contains_key("title")),
                );
            }
        }
    }
}

#[test]
fn devices_that_hold_the_same_writes_translate_them_the_same() {
    if let Some(case) = std::env::var("CAIRNDB_PROPERTY_CASE")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        run_case(case, &mut Reached::default());
        return;
    }
    let cases: u64 = std::env::var("CAIRNDB_MIGRATE_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1000);
    let seed: u64 = std::env::var("CAIRNDB_PROPERTY_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0x00ca_1d0b);
    let mut seeds = Random(seed);
    let mut reached = Reached::default();
    for _ in 0..cases {
        run_case(seeds.next(), &mut reached);
    }
    println!("migrations: {cases} random cases passed (seed {seed})");
    println!(
        "records at the end: {} with a title, {} with conflicts, {} deleted or never made; {} devices told of failures",
        reached.titled, reached.conflicts, reached.deleted, reached.failed
    );
    if cases >= 200 {
        assert!(
            reached.titled > 0
                && reached.failed > 0
                && reached.deleted > 0
                && reached.conflicts > 0,
            "the cases no longer reach every interesting state"
        );
    }
}
