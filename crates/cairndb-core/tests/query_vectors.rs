//! Runs the query test vectors of `spec/vectors/query/` (described in `spec/vectors/README.md`).
//!
//! A vector sets up a device in memory, from a dataset or from steps, runs one read and checks
//! its result. For every read that an index is usable for (`spec/query.md` section 10.2), the
//! runner also checks with `EXPLAIN QUERY PLAN` that SQLite really uses an index.
//!
//! - Vectors with more than one device open one database per device; a `sync` step exchanges
//!   change log entries between the listed devices until none lacks any. The read runs on the
//!   first device. Every record returned in conflict must carry its conflicts (`spec/query.md`
//!   section 9).
//! - Live vectors subscribe to their query. The first result delivered must be the vector's
//!   `expect`. After each step, the subscriber must have received nothing if the step gives no
//!   update, else exactly one update, equal to the step's; every update must differ from the one
//!   before it, its changes must turn the previous result into it, and the last result
//!   delivered must equal a fresh run of the query.
//! - `text` fields are not offered yet (`spec/data-model.md` section 6.2). The products
//!   dataset has one, read only through `$contains`; the runner declares it a `string`, which
//!   queries the same way.

#![allow(
    clippy::too_many_lines,
    clippy::cast_possible_wrap,
    reason = "one runner plays a whole vector; dataset sizes are small"
)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use cairndb_core::{
    Database, LiveChange, LiveEvent, LiveResult, Location, Query, QueryOptions, Read, Record,
    Schema, TestPlatform, Value,
};
use serde_json::Value as JsonValue;

fn vectors_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../spec/vectors/query")
}

fn read_json(path: &PathBuf) -> JsonValue {
    serde_json::from_str(&std::fs::read_to_string(path).expect("readable")).expect("JSON")
}

/// Declares `text` fields as `string`; returns whether there was one.
fn text_as_string(json: &mut JsonValue) -> bool {
    match json {
        JsonValue::Object(map) => {
            let mut found = false;
            if map.get("type").and_then(JsonValue::as_str) == Some("text") {
                map.insert("type".into(), JsonValue::from("string"));
                found = true;
            }
            for value in map.values_mut() {
                found |= text_as_string(value);
            }
            found
        }
        JsonValue::Array(items) => items
            .iter_mut()
            .map(text_as_string)
            .collect::<Vec<_>>()
            .contains(&true),
        _ => false,
    }
}

fn map(json: &JsonValue) -> BTreeMap<String, Value> {
    match Value::from_json(json) {
        Value::Object(map) => map,
        other => panic!("expected an object, got {other:?}"),
    }
}

/// A value as the vectors write it: scaled counters as decimal strings.
fn to_json(value: &Value) -> JsonValue {
    match value {
        Value::Null => JsonValue::Null,
        Value::Bool(b) => JsonValue::Bool(*b),
        Value::Integer(i) => JsonValue::from(*i),
        Value::Number(n) => JsonValue::from(*n),
        Value::String(s) => JsonValue::String(s.clone()),
        Value::Bytes(b) => JsonValue::Array(b.iter().map(|&x| JsonValue::from(x)).collect()),
        Value::Array(items) => JsonValue::Array(items.iter().map(to_json).collect()),
        Value::Object(map) => {
            JsonValue::Object(map.iter().map(|(k, v)| (k.clone(), to_json(v))).collect())
        }
        Value::Decimal(d) if d.scale() == 0 => {
            JsonValue::from(i64::try_from(d.units()).expect("a counter in 64 bits"))
        }
        Value::Decimal(d) => JsonValue::String(d.to_string()),
    }
}

fn record_json(record: &Record) -> JsonValue {
    JsonValue::Object(
        record
            .values
            .iter()
            .map(|(k, v)| (k.clone(), to_json(v)))
            .collect(),
    )
}

/// JSON equality with numbers compared by value, so `12` equals `12.0`.
fn same(a: &JsonValue, b: &JsonValue) -> bool {
    match (a, b) {
        (JsonValue::Number(x), JsonValue::Number(y)) => x.as_f64() == y.as_f64(),
        (JsonValue::Array(x), JsonValue::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(a, b)| same(a, b))
        }
        (JsonValue::Object(x), JsonValue::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| same(v, w)))
        }
        _ => a == b,
    }
}

struct Device {
    db: Database,
    platform: Arc<TestPlatform>,
}

/// One database per device, each with a device id starting with its letter.
fn open_all(schema: &Schema, names: &[String]) -> BTreeMap<String, Device> {
    names
        .iter()
        .enumerate()
        .map(|(i, name)| (name.clone(), open(schema, name.as_bytes()[0], i as u64 + 1)))
        .collect()
}

fn open(schema: &Schema, letter: u8, seed: u64) -> Device {
    let platform = Arc::new(TestPlatform::new(0, seed).with_device_byte(letter));
    let db = Database::open(
        Location::Memory,
        "test",
        std::slice::from_ref(schema),
        Box::new(Arc::clone(&platform)),
    )
    .expect("the device opens");
    Device { db, platform }
}

/// Exchanges entries between the listed devices until none of them lacks any.
fn sync(devices: &mut BTreeMap<String, Device>, names: &[String]) {
    loop {
        let mut moved = false;
        for from in names {
            for to in names.iter().filter(|n| *n != from) {
                let vector = devices[to].db.version_vector().expect("a version vector");
                let entries = devices[from].db.entries_since(&vector).expect("entries");
                let report = devices
                    .get_mut(to)
                    .expect("a device")
                    .db
                    .apply(&entries)
                    .expect("applying entries");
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

/// Runs one step: a write on its device, or a sync.
fn run_step(devices: &mut BTreeMap<String, Device>, step: &JsonValue) {
    if let Some(names) = step.get("sync").and_then(JsonValue::as_array) {
        let names: Vec<String> = names
            .iter()
            .map(|n| n.as_str().expect("a device").to_owned())
            .collect();
        sync(devices, &names);
        return;
    }
    let name = step["device"].as_str().unwrap_or("A");
    run_write(devices.get_mut(name).expect("a known device"), step);
}

fn run_write(device: &mut Device, step: &JsonValue) {
    device
        .platform
        .set_time(step["time"].as_i64().expect("a time"));
    let s = |k: &str| step[k].as_str().unwrap_or_default().to_owned();
    let (collection, key) = (s("collection"), s("key"));
    let db = &mut device.db;
    let result = match step["op"].as_str().expect("an op") {
        "insert" => db.insert(&collection, &map(&step["values"])).map(|_| ()),
        "update" => db.update(&collection, &key, &map(&step["values"])),
        "delete" => db.delete(&collection, &key),
        "add" => db.add(
            &collection,
            &key,
            &s("field"),
            &Value::from_json(&step["amount"]),
        ),
        "setAdd" => db.set_add(
            &collection,
            &key,
            &s("field"),
            &Value::from_json(&step["value"]),
        ),
        "setRemove" => db.set_remove(
            &collection,
            &key,
            &s("field"),
            &Value::from_json(&step["value"]),
        ),
        other => panic!("the step `{other}` is not a single-device write"),
    };
    result.expect("the step succeeds");
}

/// The result of a read in the vector form.
fn result(db: &Database, read: Read, collection: &str, query: &JsonValue) -> JsonValue {
    let query = match Query::from_json(query) {
        Ok(q) => q,
        Err(e) => return serde_json::json!({ "error": e.name() }),
    };
    let records = match read {
        Read::Count => {
            return match db.count(collection, &query) {
                Ok(n) => serde_json::json!({ "count": n }),
                Err(e) => serde_json::json!({ "error": e.name() }),
            };
        }
        Read::Find => db.find(collection, &query).map(|f| f.records),
        Read::FindOne => db
            .find_one(collection, &query)
            .map(|r| r.into_iter().collect()),
    };
    if let Ok(records) = &records {
        for record in records {
            assert_eq!(
                record.conflicts.is_some(),
                record.in_conflict,
                "`{}` in conflict must carry its conflicts",
                record.key
            );
        }
    }
    match records {
        Ok(records) => serde_json::json!({
            "keys": records.iter().map(|r| r.key.clone()).collect::<Vec<_>>(),
            "records": records.iter().map(record_json).collect::<Vec<_>>(),
        }),
        Err(e) => serde_json::json!({ "error": e.name() }),
    }
}

/// A live result in the vector form.
fn live_json(result: &LiveResult, read: Read) -> JsonValue {
    match result {
        LiveResult::Count(n) => serde_json::json!({ "count": n }),
        LiveResult::Records(records) => {
            assert!(read != Read::FindOne || records.len() <= 1);
            serde_json::json!({
                "keys": records.iter().map(|r| r.key.clone()).collect::<Vec<_>>(),
                "records": records.iter().map(record_json).collect::<Vec<_>>(),
            })
        }
        other => panic!("a result the vectors do not cover: {other:?}"),
    }
}

/// Applies an update's changes to the previous records, by the steps `LiveChange` describes.
fn apply_changes(old: &[Record], changes: &[LiveChange]) -> Vec<Record> {
    let mut out = std::collections::BTreeSet::new();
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

/// Takes the updates delivered so far, checking each against the one before it (`None` before
/// the first result).
fn take_updates(
    id: &str,
    events: &std::sync::mpsc::Receiver<LiveEvent>,
    previous: &mut Option<LiveResult>,
) -> Vec<LiveResult> {
    let mut updates = Vec::new();
    while let Ok(event) = events.try_recv() {
        let LiveEvent::Update(update) = event else {
            panic!("{id}: the live query ended: {event:?}");
        };
        assert_ne!(
            Some(&update.result),
            previous.as_ref(),
            "{id}: an update equal to the one before"
        );
        let old = match &*previous {
            Some(LiveResult::Records(old)) => old.as_slice(),
            _ => &[],
        };
        if let LiveResult::Records(new) = &update.result {
            assert_eq!(&apply_changes(old, &update.changes), new, "{id}: changes");
        }
        *previous = Some(update.result.clone());
        updates.push(update.result);
    }
    updates
}

fn matches(actual: &JsonValue, expect: &JsonValue) -> bool {
    expect
        .as_object()
        .expect("an expected result is an object")
        .iter()
        .all(|(k, v)| actual.get(k).is_some_and(|a| same(a, v)))
}

/// Whether SQLite's plan reads the record table through an index: it searches an index (or
/// several, for an `$or`), or, for a query sorted on an index's first field, it scans in that
/// order and needs no sorting by the first sort entry.
fn plan_uses_index(plan: &[String], sorted: bool) -> bool {
    let searches = plan
        .iter()
        .any(|line| line.starts_with("SEARCH ") || line == "MULTI-INDEX OR");
    let scans_in_order = sorted
        && plan
            .iter()
            .any(|line| line.starts_with("SCAN r USING ") || line == "SCAN r")
        && !plan
            .iter()
            .any(|line| line == "USE TEMP B-TREE FOR ORDER BY");
    searches || scans_in_order
}

enum Outcome {
    Passed { index_checked: bool },
    LivePassed,
}

fn run_vector(
    vector: &JsonValue,
    datasets: &BTreeMap<String, JsonValue>,
    text: &mut Vec<String>,
) -> Outcome {
    let id = vector["id"].as_str().expect("an id");
    let mut steps: Vec<JsonValue> = vector
        .get("steps")
        .and_then(JsonValue::as_array)
        .cloned()
        .unwrap_or_default();
    let names: Vec<String> = vector
        .get("devices")
        .and_then(JsonValue::as_array)
        .map_or_else(
            || vec!["A".to_owned()],
            |d| {
                d.iter()
                    .map(|n| n.as_str().expect("a device").to_owned())
                    .collect()
            },
        );
    let mut devices = if let Some(name) = vector.get("dataset").and_then(JsonValue::as_str) {
        let dataset = &datasets[name];
        let mut schema_json = dataset["schema"].clone();
        if text_as_string(&mut schema_json) {
            text.push(id.to_owned());
        }
        let schema = Schema::from_json(&schema_json).expect("the dataset schema");
        let mut devices = open_all(&schema, &names);
        let device = devices.get_mut("A").expect("device A");
        for (collection, records) in dataset["records"].as_object().expect("records") {
            for (i, record) in records.as_array().expect("a list").iter().enumerate() {
                device.platform.set_time(1000 * (i as i64 + 1));
                device
                    .db
                    .insert(collection, &map(record))
                    .unwrap_or_else(|e| panic!("{id}: inserting {record}: {e}"));
            }
        }
        sync(&mut devices, &names);
        devices
    } else {
        let schema = Schema::from_json(&vector["schema"]).expect("the vector schema");
        open_all(&schema, &names)
    };
    let first = names[0].clone();
    if let Some(options) = vector.get("options") {
        devices
            .get_mut(&first)
            .expect("the first device")
            .db
            .set_query_options(
                QueryOptions::default()
                    .with_require_index(options["requireIndex"].as_bool().unwrap_or(false)),
            );
    }
    for step in steps.drain(..) {
        run_step(&mut devices, &step);
    }
    let read = match vector["read"].as_str().expect("a read") {
        "find" => Read::Find,
        "findOne" => Read::FindOne,
        _ => Read::Count,
    };
    let collection = vector["collection"].as_str().expect("a collection");
    let query = &vector["query"];
    let actual = result(&devices[&first].db, read, collection, query);
    assert!(
        matches(&actual, &vector["expect"]),
        "{id}: got {actual}, expected {}",
        vector["expect"]
    );
    let mut index_checked = false;
    if actual.get("error").is_none() {
        let parsed = Query::from_json(query).expect("valid");
        let explained = devices[&first]
            .db
            .explain(collection, &parsed, read)
            .expect("explain");
        if std::env::var_os("CAIRNDB_PRINT_PLANS").is_some() {
            println!(
                "{id}: usable {} plan {:?}",
                explained.index_usable, explained.plan
            );
        }
        if explained.needs_index && explained.index_usable {
            index_checked = true;
            assert!(
                plan_uses_index(&explained.plan, query.get("sort").is_some()),
                "{id}: an index is usable, but SQLite's plan reads no index: {:?}\n{}",
                explained.plan,
                explained.sql
            );
        }
    }
    let Some(live) = vector.get("live").and_then(JsonValue::as_array) else {
        return Outcome::Passed { index_checked };
    };
    let parsed = Query::from_json(query).expect("a live query is valid");
    let (_, events) = devices
        .get_mut(&first)
        .expect("the first device")
        .db
        .subscribe_channel(collection, &parsed, read)
        .expect("subscribing");
    let mut previous = None;
    let firsts = take_updates(id, &events, &mut previous);
    assert_eq!(firsts.len(), 1, "{id}: one first result");
    let first_json = live_json(previous.as_ref().expect("a result delivered"), read);
    assert!(
        matches(&first_json, &vector["expect"]),
        "{id}: first result {first_json}"
    );
    for (i, entry) in live.iter().enumerate() {
        run_step(&mut devices, &entry["step"]);
        let updates = take_updates(id, &events, &mut previous);
        if entry["expect"].is_null() {
            assert!(
                updates.is_empty(),
                "{id}: after live step {i}: got {updates:?}"
            );
        } else {
            assert_eq!(updates.len(), 1, "{id}: after live step {i}: one update");
            let got = live_json(previous.as_ref().expect("a result delivered"), read);
            assert!(
                matches(&got, &entry["expect"]),
                "{id}: after live step {i}: got {got}, expected {}",
                entry["expect"]
            );
        }
        // Settling: the last result delivered equals a fresh run.
        let fresh = result(&devices[&first].db, read, collection, query);
        assert!(
            matches(
                &live_json(previous.as_ref().expect("a result delivered"), read),
                &fresh
            ),
            "{id}: after live step {i}: delivered {} but a fresh run gives {fresh}",
            live_json(previous.as_ref().expect("a result delivered"), read)
        );
    }
    Outcome::LivePassed
}

#[test]
fn query_vectors() {
    let dir = vectors_dir();
    let mut datasets = BTreeMap::new();
    for entry in std::fs::read_dir(dir.join("datasets")).expect("datasets") {
        let dataset = read_json(&entry.expect("an entry").path());
        datasets.insert(
            dataset["name"].as_str().expect("a name").to_owned(),
            dataset,
        );
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .expect("spec/vectors/query exists")
        .map(|entry| entry.expect("a directory entry").path())
        .filter(|path| path.extension().is_some_and(|e| e == "json"))
        .collect();
    files.sort();
    assert!(!files.is_empty(), "no query vectors found");
    let (mut passed, mut live, mut text, mut indexed) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for file in &files {
        let vector = read_json(file);
        let id = vector["id"].as_str().expect("an id").to_owned();
        match run_vector(&vector, &datasets, &mut text) {
            Outcome::Passed { index_checked } => {
                if index_checked {
                    indexed.push(id.clone());
                }
                passed.push(id);
            }
            Outcome::LivePassed => live.push(id),
        }
    }
    println!("query vectors: {} files", files.len());
    println!("passed: {}", passed.len());
    println!(
        "index-usable and served by an index in EXPLAIN QUERY PLAN: {} ({})",
        indexed.len(),
        indexed.join(", ")
    );
    println!(
        "live, delivered to a subscriber: {} ({})",
        live.len(),
        live.join(", ")
    );
    println!(
        "ran with the dataset's text field declared as string: {}",
        text.len()
    );
    assert_eq!(passed.len() + live.len(), files.len());
}
