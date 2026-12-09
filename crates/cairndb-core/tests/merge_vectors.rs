//! Runs the merge test vectors of `spec/vectors/merge/` (described in `spec/vectors/README.md`).
//!
//! Each device is a database in memory. The runner plays the steps in order; a `sync` step
//! exchanges log entries between the listed devices until none of them lacks any. Every step
//! must behave as the vector says, and after each step the record tables must equal what the
//! change log gives. Vectors with `text` fields are skipped (decision 24).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use cairndb_core::{CustomInput, Database, ErrorKind, Location, Schema, TestPlatform, Value};
use serde_json::{Value as Json, json};

struct Device {
    db: Database,
    platform: Arc<TestPlatform>,
    schemas: Vec<Schema>,
}

enum Outcome {
    Passed,
    TextNotSupported,
    MigrationsNotSupported,
}

fn vectors_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../spec/vectors/merge")
}

fn map(json: &Json) -> BTreeMap<String, Value> {
    match Value::from_json(json) {
        Value::Object(map) => map,
        other => panic!("expected an object, got {other:?}"),
    }
}

/// A value as the vectors write it: scaled counters as decimal strings, others as JSON.
fn to_json(value: &Value) -> Json {
    match value {
        Value::Null => Json::Null,
        Value::Bool(b) => Json::Bool(*b),
        Value::Integer(i) => Json::from(*i),
        Value::Number(n) => Json::from(*n),
        Value::String(s) => Json::String(s.clone()),
        Value::Bytes(b) => Json::Array(b.iter().map(|&x| Json::from(x)).collect()),
        Value::Array(items) => Json::Array(items.iter().map(to_json).collect()),
        Value::Object(map) => {
            Json::Object(map.iter().map(|(k, v)| (k.clone(), to_json(v))).collect())
        }
        Value::Decimal(d) if d.scale() == 0 => {
            Json::from(i64::try_from(d.units()).expect("a counter in 64 bits"))
        }
        Value::Decimal(d) => Json::String(d.to_string()),
    }
}

/// JSON equality with numbers compared by value, so `12` equals `12.0`.
fn same(a: &Json, b: &Json) -> bool {
    match (a, b) {
        (Json::Number(x), Json::Number(y)) => {
            x.as_f64() == y.as_f64() && (x.as_i64() == y.as_i64() || x.is_f64() || y.is_f64())
        }
        (Json::Array(x), Json::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(a, b)| same(a, b))
        }
        (Json::Object(x), Json::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| same(v, w)))
        }
        _ => a == b,
    }
}

/// The device letter of a device id: the runner gives each device an id starting with its
/// letter.
fn letter(device: &[u8; 16]) -> String {
    char::from(device[0]).to_string()
}

/// A record's open conflicts in the vectors' form.
fn conflicts_json(db: &Database, collection: &str, key: &str) -> (Json, Json) {
    let conflicts = db
        .conflicts(collection, key)
        .expect("reading conflicts")
        .expect("the record exists");
    let fields: serde_json::Map<String, Json> = conflicts
        .fields
        .iter()
        .map(|(path, c)| {
            let versions: Vec<Json> = c
                .versions
                .iter()
                .map(|v| json!({ "value": to_json(&v.value), "device": letter(&v.device), "time": v.time }))
                .collect();
            (path.clone(), json!({ "base": to_json(&c.base), "versions": versions }))
        })
        .collect();
    let delete = conflicts.delete.as_ref().map_or(Json::Null, |d| {
        let last = d
            .deletes
            .last()
            .expect("a delete conflict lists its deletes");
        json!({ "device": letter(&last.device), "time": last.time })
    });
    (Json::Object(fields), delete)
}

/// Checks a device against an expected state. Records it holds that are not listed are not
/// checked here: listing a collection's records arrives with queries.
fn check_state(id: &str, device: &str, db: &Database, expect: &Json) {
    for (collection, records) in expect.as_object().expect("a state is an object") {
        for (key, record) in records.as_object().expect("records are an object") {
            let actual = db.get(collection, key).expect("reading a record");
            let exists = record.get("exists").and_then(Json::as_bool).unwrap_or(true);
            match (exists, actual) {
                (false, None) => {}
                (false, Some(r)) => panic!(
                    "{id}: device {device}: `{key}` should not exist, holds {:?}",
                    r.values
                ),
                (true, None) => panic!("{id}: device {device}: `{key}` should exist"),
                (true, Some(r)) => {
                    let values = Json::Object(
                        r.values
                            .iter()
                            .map(|(k, v)| (k.clone(), to_json(v)))
                            .collect(),
                    );
                    let expected = record.get("values").expect("expected values");
                    assert!(
                        same(&values, expected),
                        "{id}: device {device}: `{key}` holds {values}, expected {expected}"
                    );
                    let (fields, delete) = conflicts_json(db, collection, key);
                    let expected_fields = record.get("conflicts").cloned().unwrap_or(json!({}));
                    assert!(
                        same(&fields, &expected_fields),
                        "{id}: device {device}: `{key}` has conflicts {fields}, expected {expected_fields}"
                    );
                    let expected_delete =
                        record.get("deleteConflict").cloned().unwrap_or(Json::Null);
                    assert!(
                        same(&delete, &expected_delete),
                        "{id}: device {device}: `{key}` has delete conflict {delete}, expected {expected_delete}"
                    );
                    let in_conflict =
                        record.get("conflicts").is_some() || record.get("deleteConflict").is_some();
                    assert_eq!(
                        r.in_conflict, in_conflict,
                        "{id}: device {device}: `{key}` in conflict"
                    );
                }
            }
        }
    }
}

/// `test.max`: the greatest of the versions' values (`spec/vectors/README.md`).
fn test_max(input: &CustomInput<'_>) -> Result<Value, String> {
    input
        .versions
        .iter()
        .filter_map(|v| match v.value {
            Value::Number(n) => Some(n),
            #[allow(clippy::cast_precision_loss, reason = "test values are small")]
            Value::Integer(i) => Some(i as f64),
            _ => None,
        })
        .reduce(f64::max)
        .map(Value::Number)
        .ok_or_else(|| "test.max needs numbers".to_owned())
}

/// Exchanges entries between the listed devices until none of them lacks any.
fn sync(id: &str, devices: &mut BTreeMap<String, Device>, names: &[String]) {
    loop {
        let mut moved = false;
        for from in names {
            for to in names.iter().filter(|n| *n != from) {
                let vector = devices[to].db.version_vector().expect("a version vector");
                let entries = devices[from].db.entries_since(&vector).expect("entries");
                let target = &mut devices.get_mut(to).expect("a device").db;
                let report = target.apply(&entries).expect("applying entries");
                assert!(
                    report.refused.is_empty() && report.held_back == 0,
                    "{id}: {from} to {to}: {report:?}"
                );
                moved |= report.applied > 0;
                target
                    .check_derived_tables()
                    .unwrap_or_else(|e| panic!("{id}: device {to} after sync: {e}"));
            }
        }
        if !moved {
            break;
        }
    }
}

fn run_write(device: &mut Device, step: &Json) -> cairndb_core::Result<()> {
    let s = |k: &str| step[k].as_str().unwrap_or_default().to_owned();
    let collection = s("collection");
    let key = s("key");
    let db = &mut device.db;
    match step["op"].as_str().expect("an op") {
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
        "resolve" => db.resolve(
            &collection,
            &key,
            &s("field"),
            &Value::from_json(&step["value"]),
        ),
        "resolveDelete" => {
            db.resolve_delete(&collection, &key, step["keep"].as_bool().expect("keep"))
        }
        other => panic!("the step `{other}` is not a single-device write"),
    }
}

/// Whether any schema in the vector declares data migrations (`spec/migrations.md`),
/// which the core does not run yet.
fn uses_migrations(vector: &Json) -> bool {
    let declares = |schema: &Json| {
        schema["collections"]
            .as_object()
            .is_some_and(|collections| collections.values().any(|c| c.get("migrate").is_some()))
    };
    declares(&vector["schema"])
        || vector["steps"]
            .as_array()
            .is_some_and(|steps| steps.iter().any(|step| declares(&step["schema"])))
}

fn run_vector(vector: &Json) -> Outcome {
    let id = vector["id"].as_str().expect("an id");
    if uses_migrations(vector) {
        return Outcome::MigrationsNotSupported;
    }
    let schema = match Schema::from_json(&vector["schema"]) {
        Ok(schema) => schema,
        Err(e) if e.kind() == ErrorKind::NotSupported => return Outcome::TextNotSupported,
        Err(e) => panic!("{id}: the schema is refused: {e}"),
    };
    let mut devices: BTreeMap<String, Device> = BTreeMap::new();
    for (index, name) in vector["devices"]
        .as_array()
        .expect("devices")
        .iter()
        .enumerate()
    {
        let name = name.as_str().expect("a device name");
        let platform =
            Arc::new(TestPlatform::new(0, index as u64 + 1).with_device_byte(name.as_bytes()[0]));
        let mut db = Database::open(
            Location::Memory,
            "test",
            std::slice::from_ref(&schema),
            Box::new(Arc::clone(&platform)),
        )
        .unwrap_or_else(|e| panic!("{id}: device {name} does not open: {e}"));
        db.register_rule("test.max", test_max)
            .expect("registering test.max");
        assert_eq!(
            db.device_id()[0],
            name.as_bytes()[0],
            "device ids sort as the letters"
        );
        devices.insert(
            name.to_owned(),
            Device {
                db,
                platform,
                schemas: vec![schema.clone()],
            },
        );
    }
    let steps = vector["steps"].as_array().expect("steps");
    for (index, step) in steps.iter().enumerate() {
        if let Some(names) = step.get("sync") {
            let names: Vec<String> = names
                .as_array()
                .expect("sync lists devices")
                .iter()
                .map(|n| n.as_str().expect("a device").to_owned())
                .collect();
            sync(id, &mut devices, &names);
            continue;
        }
        if let Some(names) = step.get("check") {
            for name in names.as_array().expect("check lists devices") {
                let name = name.as_str().expect("a device");
                check_state(id, name, &devices[name].db, &step["expect"]);
            }
            continue;
        }
        let name = step["device"].as_str().expect("a device");
        let device = devices.get_mut(name).expect("a known device");
        let result = if step["op"] == "migrate" {
            let next = Schema::from_json(&step["schema"])
                .unwrap_or_else(|e| panic!("{id}: step {index}: {e}"));
            device.schemas.push(next);
            device.db.migrate(&device.schemas)
        } else {
            device
                .platform
                .set_time(step["time"].as_i64().expect("a time"));
            run_write(device, step)
        };
        match (step.get("expectError").and_then(Json::as_str), result) {
            (None, Ok(())) => {}
            (Some(name), Err(e)) => assert_eq!(
                e.name(),
                name,
                "{id}: step {index} failed with another error"
            ),
            (None, Err(e)) => panic!("{id}: step {index} failed: {e}"),
            (Some(name), Ok(())) => panic!("{id}: step {index} should fail with {name}"),
        }
        device.db.check_derived_tables().unwrap_or_else(|e| {
            panic!("{id}: step {index}: derived tables differ from the log: {e}")
        });
    }
    for (name, device) in &devices {
        check_state(id, name, &device.db, &vector["expect"]);
    }
    Outcome::Passed
}

#[test]
fn merge_vectors() {
    let mut files: Vec<PathBuf> = std::fs::read_dir(vectors_dir())
        .expect("spec/vectors/merge exists")
        .map(|entry| entry.expect("a directory entry").path())
        .filter(|path| path.extension().is_some_and(|e| e == "json"))
        .collect();
    files.sort();
    assert!(!files.is_empty(), "no merge vectors found");
    let (mut passed, mut text, mut migrations) = (Vec::new(), Vec::new(), Vec::new());
    for file in &files {
        let vector: Json =
            serde_json::from_str(&std::fs::read_to_string(file).expect("readable")).expect("JSON");
        let id = vector["id"].as_str().expect("an id").to_owned();
        match run_vector(&vector) {
            Outcome::Passed => passed.push(id),
            Outcome::TextNotSupported => text.push(id),
            Outcome::MigrationsNotSupported => migrations.push(id),
        }
    }
    println!("merge vectors: {} files", files.len());
    println!("passed: {}", passed.len());
    println!(
        "skipped, text fields not supported yet (decision 24): {}",
        text.join(", ")
    );
    println!(
        "skipped, data migrations not supported yet (core-extras): {}",
        migrations.len()
    );
    assert_eq!(passed.len() + text.len() + migrations.len(), files.len());
    assert_eq!(text.len(), 4, "only the four text vectors are skipped");
    assert!(
        migrations.iter().all(|id| id.starts_with("migrate-")),
        "only migration vectors are skipped for migrations: {migrations:?}"
    );
}
