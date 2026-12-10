//! A property test of live queries (`spec/query.md` section 11): random transactions on two
//! devices, with random live queries on both, over plain and nested object fields.
//!
//! After every step (a transaction, a failed transaction, or receiving the other device's
//! entries) each subscriber must have received at most one update; each update must differ
//! from the one before; its changes must turn the previous result into it; and the last result
//! delivered must equal a fresh run of the query. So no update is missed, none is empty, and
//! the results settle. Cases vary the delete rule, move devices to a schema version with
//! another delete rule part way, and resolve delete conflicts.
//!
//! `CAIRNDB_LIVE_CASES` sets the number of cases (default 200) and `CAIRNDB_LIVE_SEED` the seed.

#![allow(
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    reason = "random numbers below 10 become values"
)]

// The random source is shared with the property tests inside the crate.
#[path = "../src/test_random.rs"]
mod random;

use random::Random;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::mpsc::Receiver;

use cairndb_core::{
    Database, LiveChange, LiveEvent, LiveResult, Location, Query, Read, Record, Result, Schema,
    TestPlatform, Value,
};
use serde_json::{Value as JsonValue, json};

const KEYS: [&str; 8] = ["k0", "k1", "k2", "k3", "k4", "k5", "k6", "k7"];
const CATEGORIES: [&str; 3] = ["a", "b", "c"];

const COLOURS: [&str; 2] = ["red", "blue"];

/// A value of the nested object `box`, with one or both of its fields.
fn random_box(rng: &mut Random) -> Value {
    let mut fields = BTreeMap::new();
    if rng.chance(70) {
        fields.insert("size".to_owned(), Value::Integer(rng.below(3) as i64));
    }
    if rng.chance(70) {
        fields.insert("colour".to_owned(), Value::from(*rng.pick(&COLOURS)));
    }
    Value::Object(fields)
}

const DELETE_RULES: [&str; 3] = ["keepBoth", "editWins", "deleteWins"];

/// Schema version `version` with the delete rule `on_delete`.
fn schema(version: u32, on_delete: &str) -> Schema {
    Schema::from_json(&json!({ "version": version, "collections": { "items": {
        "primaryKey": "id",
        "onDelete": on_delete,
        "fields": {
            "id": { "type": "string" },
            "cat": { "type": "string" },
            "n": { "type": "integer", "conflicts": "lastWins" },
            "price": { "type": "number" },
            "stock": { "type": "counter" },
            "tags": { "type": "array", "items": "string", "conflicts": "set" },
            "box": { "type": "object", "fields": {
                "size": { "type": "integer" },
                "colour": { "type": "string" }
            } }
        },
        "indexes": [["cat", "n"]]
    } } }))
    .expect("the schema")
}

struct Device {
    db: Database,
    platform: Arc<TestPlatform>,
}

fn open(letter: u8, seed: u64, v1: &Schema) -> Device {
    let platform = Arc::new(TestPlatform::new(1000, seed).with_device_byte(letter));
    let db = Database::open(
        Location::Memory,
        "test",
        std::slice::from_ref(v1),
        Box::new(Arc::clone(&platform)),
    )
    .expect("opens");
    Device { db, platform }
}

/// A random condition on one field.
fn condition(rng: &mut Random) -> JsonValue {
    match rng.below(9) {
        0 => json!({ "cat": rng.pick(&CATEGORIES) }),
        1 => json!({ "cat": { "$in": [rng.pick(&CATEGORIES), rng.pick(&CATEGORIES)] } }),
        2 => json!({ "n": { "$gte": rng.below(5) } }),
        3 => json!({ "price": { "$lt": rng.below(10) } }),
        4 => json!({ "tags": { "$has": rng.pick(&["x", "y"]) } }),
        5 => json!({ "stock": { "$gt": 0 } }),
        6 => json!({ "box.size": { "$gte": rng.below(3) } }),
        7 => json!({ "box.colour": rng.pick(&COLOURS) }),
        _ => json!({ "$not": { "cat": rng.pick(&CATEGORIES) } }),
    }
}

/// A random read and query.
fn live_query(rng: &mut Random) -> (Read, JsonValue) {
    let read = *rng.pick(&[Read::Find, Read::Find, Read::FindOne, Read::Count]);
    let mut query = serde_json::Map::new();
    if rng.chance(70) {
        let mut parts: Vec<JsonValue> = (0..=rng.below(2)).map(|_| condition(rng)).collect();
        let filter = if parts.len() == 1 {
            parts.remove(0)
        } else if rng.chance(50) {
            json!({ "$or": parts })
        } else {
            json!({ "$and": parts })
        };
        query.insert("where".into(), filter);
    }
    if rng.chance(15) {
        query.insert("hasConflicts".into(), JsonValue::Bool(rng.chance(50)));
    }
    if read != Read::Count {
        if rng.chance(70) {
            let field = rng.pick(&["n", "price", "cat", "stock", "box.size"]);
            let order = rng.pick(&["asc", "desc"]);
            query.insert("sort".into(), json!([{ *field: order }]));
        }
        if rng.chance(40) {
            query.insert("limit".into(), JsonValue::from(1 + rng.below(3)));
        }
        if rng.chance(20) {
            query.insert("skip".into(), JsonValue::from(rng.below(2)));
        }
        if rng.chance(40) {
            let mut fields: Vec<&str> = ["cat", "n", "price", "stock", "tags", "box", "box.colour"]
                .into_iter()
                .filter(|_| rng.chance(40))
                .collect();
            if fields.is_empty() {
                fields.push("cat");
            }
            query.insert("select".into(), json!(fields));
        }
    }
    (read, JsonValue::Object(query))
}

/// One planned write.
enum Write {
    Insert(BTreeMap<String, Value>),
    Update(&'static str, BTreeMap<String, Value>),
    Delete(&'static str),
    ResolveDelete(&'static str, bool),
    Add(&'static str, i64),
    SetAdd(&'static str, &'static str),
    SetRemove(&'static str, &'static str),
}

/// A random write, chosen by whether its record exists before the transaction, so that most
/// transactions commit. One in ten writes is chosen to fail (an insert of a key in use or a
/// write to a missing record), which rolls its whole transaction back.
fn random_write(rng: &mut Random, db: &Database) -> Write {
    let key = *rng.pick(&KEYS);
    let exists = db.get("items", key).expect("reads").is_some();
    let insert = if rng.chance(10) { exists } else { !exists };
    if insert {
        let mut values = BTreeMap::from([
            ("id".to_owned(), Value::from(key)),
            ("cat".to_owned(), Value::from(*rng.pick(&CATEGORIES))),
            ("n".to_owned(), Value::Integer(rng.below(5) as i64)),
        ]);
        if rng.chance(70) {
            values.insert("price".into(), Value::Number(rng.below(10) as f64));
        }
        if rng.chance(50) {
            values.insert("box".into(), random_box(rng));
        }
        return Write::Insert(values);
    }
    match rng.below(10) {
        0..=5 => {
            let (field, value) = match rng.below(8) {
                0 => ("cat", Value::from(*rng.pick(&CATEGORIES))),
                1 => ("n", Value::Integer(rng.below(5) as i64)),
                2 => ("price", Value::Number(rng.below(10) as f64)),
                3 => ("price", Value::Null),
                4 => ("box.size", Value::Integer(rng.below(3) as i64)),
                5 => ("box.colour", Value::from(*rng.pick(&COLOURS))),
                6 => ("box", random_box(rng)),
                _ => ("box", Value::Null),
            };
            Write::Update(key, BTreeMap::from([(field.to_owned(), value)]))
        }
        6 if rng.chance(30) => Write::ResolveDelete(key, rng.chance(50)),
        6 => Write::Delete(key),
        7 => Write::Add(key, rng.below(5) as i64 - 2),
        8 => Write::SetAdd(key, rng.pick(&["x", "y"])),
        _ => Write::SetRemove(key, rng.pick(&["x", "y"])),
    }
}

fn run_write(tx: &mut cairndb_core::Transaction<'_>, write: &Write) -> Result<()> {
    match write {
        Write::Insert(values) => tx.insert("items", values).map(|_| ()),
        Write::Update(key, values) => tx.update("items", key, values),
        Write::Delete(key) => tx.delete("items", key),
        Write::ResolveDelete(key, keep) => tx.resolve_delete("items", key, *keep),
        Write::Add(key, amount) => tx.add("items", key, "stock", &Value::Integer(*amount)),
        Write::SetAdd(key, item) => tx.set_add("items", key, "tags", &Value::from(*item)),
        Write::SetRemove(key, item) => tx.set_remove("items", key, "tags", &Value::from(*item)),
    }
}

/// A fresh run of a live query.
fn fresh(db: &Database, read: Read, query: &Query) -> LiveResult {
    match read {
        Read::Find => LiveResult::Records(db.find("items", query).expect("finds").records),
        Read::FindOne => LiveResult::Records(
            db.find_one("items", query)
                .expect("finds")
                .into_iter()
                .collect(),
        ),
        Read::Count => LiveResult::Count(db.count("items", query).expect("counts")),
    }
}

/// Applies an update's changes to the previous records, by the steps `LiveChange` describes.
fn apply_changes(old: &[Record], changes: &[LiveChange]) -> Vec<Record> {
    let mut out = BTreeSet::new();
    let mut inserts = Vec::new();
    for change in changes {
        match change {
            LiveChange::Removed { key, .. } => {
                out.insert(key.clone());
            }
            LiveChange::Moved { key, from, to } => {
                out.insert(key.clone());
                inserts.push((*to, old[*from].clone()));
            }
            LiveChange::Added { index, record } => inserts.push((*index, record.clone())),
            LiveChange::Changed { .. } => {}
        }
    }
    let mut list: Vec<Record> = old
        .iter()
        .filter(|r| !out.contains(&r.key))
        .cloned()
        .collect();
    inserts.sort_by_key(|(index, _)| *index);
    for (index, record) in inserts {
        list.insert(index, record);
    }
    for change in changes {
        if let LiveChange::Changed { index, record } = change {
            list[*index] = record.clone();
        }
    }
    list
}

struct Live {
    device: usize,
    read: Read,
    query: Query,
    events: Receiver<LiveEvent>,
    last: LiveResult,
}

#[derive(Default)]
struct Tally {
    updates: u64,
    quiet: u64,
    moved: u64,
    conflicts: u64,
    rolled_back: u64,
    migrated: u64,
}

/// Checks what one live query received since the last step.
fn check(live: &mut Live, db: &Database, tally: &mut Tally, at: &str) {
    let mut received = 0;
    while let Ok(event) = live.events.try_recv() {
        let LiveEvent::Update(update) = event else {
            panic!("{at}: the live query ended: {event:?}");
        };
        received += 1;
        assert_ne!(
            update.result, live.last,
            "{at}: an update equal to the one before"
        );
        if let (LiveResult::Records(old), LiveResult::Records(new)) = (&live.last, &update.result) {
            assert_eq!(&apply_changes(old, &update.changes), new, "{at}: changes");
            tally.moved += u64::from(
                update
                    .changes
                    .iter()
                    .any(|c| matches!(c, LiveChange::Moved { .. })),
            );
            tally.conflicts += u64::from(new.iter().any(|r| r.in_conflict));
        } else {
            assert!(update.changes.is_empty(), "{at}: a count has no changes");
        }
        live.last = update.result;
    }
    assert!(received <= 1, "{at}: {received} updates for one step");
    if received == 0 {
        tally.quiet += 1;
    }
    tally.updates += received;
    assert_eq!(
        live.last,
        fresh(db, live.read, &live.query),
        "{at}: the last result delivered is not a fresh run of {:?}",
        live.query
    );
}

fn run_case(seed: u64, tally: &mut Tally) {
    let mut rng = Random(seed);
    // Each case has its own delete rules, and a device may move to version 2 part way, where
    // the rule can differ: then a local edit can decide an open delete differently.
    let v1 = schema(1, rng.pick(&DELETE_RULES));
    let v2 = schema(2, rng.pick(&DELETE_RULES));
    let mut devices = [open(b'A', seed, &v1), open(b'B', seed ^ 1, &v1)];
    let mut lives = Vec::new();
    for _ in 0..6 {
        let device = rng.below(2);
        let (read, json) = live_query(&mut rng);
        let query = Query::from_json(&json).expect("a valid query");
        let (_, events) = devices[device]
            .db
            .subscribe_channel("items", &query, read)
            .unwrap_or_else(|e| panic!("seed {seed}: {json}: {e}"));
        let first = match events.try_recv() {
            Ok(LiveEvent::Update(update)) => update.result,
            other => panic!("seed {seed}: no first result: {other:?}"),
        };
        lives.push(Live {
            device,
            read,
            query,
            events,
            last: first,
        });
    }
    for step in 0..40 {
        let at = format!("seed {seed}, step {step}");
        let device = rng.below(2);
        devices[device].platform.set_time(2000 + step * 100);
        if rng.chance(3) && devices[device].db.schema_version() == 1 {
            devices[device]
                .db
                .migrate(&[v1.clone(), v2.clone()])
                .expect("moves to version 2");
            tally.migrated += 1;
        } else if rng.chance(25) {
            let other = 1 - device;
            let entries = devices[other]
                .db
                .entries_since(&devices[device].db.version_vector().expect("vector"))
                .expect("entries");
            devices[device].db.apply(&entries).expect("applies");
        } else {
            let writes: Vec<Write> = (0..=rng.below(3))
                .map(|_| random_write(&mut rng, &devices[device].db))
                .collect();
            let committed = devices[device].db.write(|tx| {
                for write in &writes {
                    run_write(tx, write)?;
                }
                Ok(())
            });
            tally.rolled_back += u64::from(committed.is_err());
        }
        for live in &mut lives {
            check(live, &devices[live.device].db, tally, &at);
        }
    }
}

#[test]
fn live_results_equal_fresh_runs_after_every_transaction() {
    let cases: u64 = random::setting("LIVE", "CASES", 200);
    let seed: u64 = random::setting("LIVE", "SEED", 20_261_209);
    let mut tally = Tally::default();
    for case in 0..cases {
        run_case(seed.wrapping_add(case), &mut tally);
    }
    println!(
        "live property test: {cases} cases from seed {seed}; {} updates, {} quiet checks, {} with moves, {} with records in conflict, {} transactions rolled back, {} schema moves",
        tally.updates, tally.quiet, tally.moved, tally.conflicts, tally.rolled_back, tally.migrated
    );
    // The test must reach the interesting states, not only pass.
    assert!(tally.updates > cases && tally.quiet > cases);
    assert!(tally.moved > 0 && tally.conflicts > 0 && tally.rolled_back > 0 && tally.migrated > 0);
}
