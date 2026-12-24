//! Runs the storage test vectors of `spec/vectors/storage/` (described in `spec/vectors/README.md`).
//!
//! Each vector opens one device, as a database file, with its list of schema versions. The
//! runner checks the stored resolved forms, hashes and ids, then plays the steps: local
//! transactions whose log entries must be the vector's bytes, received entries that must be
//! taken in or refused as the vector says, exports that must be the vector's lines, and record
//! columns read from the file. After each step the record tables must equal what the change log
//! gives.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cairndb_core::{
    Database, DeviceId, Entry, ExportOptions, ImportOptions, Location, OnExisting, Schema,
    SnapshotLoad, SyncChange, TestPlatform, Transaction, Value,
};
use serde_json::Value as JsonValue;
use sha2::{Digest, Sha256};

fn vectors_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../spec/vectors/storage")
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).expect("hexadecimal"))
        .collect()
}

/// Bytes as the vectors write them: hexadecimal, or parts with runs of one byte.
fn bytes(json: &JsonValue) -> Vec<u8> {
    if let Some(text) = json.as_str() {
        return unhex(text);
    }
    let mut out = Vec::new();
    for part in json["parts"].as_array().expect("parts") {
        if let Some(text) = part.as_str() {
            out.extend(unhex(text));
        } else {
            let byte = unhex(part["byte"].as_str().expect("a byte"))[0];
            let times = usize::try_from(part["times"].as_u64().expect("times")).expect("fits");
            out.resize(out.len() + times, byte);
        }
    }
    out
}

/// A value as the vectors write it: `{"$bytes": hex}` for bytes and `{"$repeat": text, "times":
/// n}` for a long string; anything else as `Value::from_json` reads it.
fn value(json: &JsonValue) -> Value {
    match json {
        JsonValue::Object(map) if map.contains_key("$bytes") => {
            Value::Bytes(unhex(map["$bytes"].as_str().expect("hex")))
        }
        JsonValue::Object(map) if map.contains_key("$repeat") => {
            let times = usize::try_from(map["times"].as_u64().expect("times")).expect("fits");
            Value::String(map["$repeat"].as_str().expect("text").repeat(times))
        }
        JsonValue::Object(map) => {
            Value::Object(map.iter().map(|(k, v)| (k.clone(), value(v))).collect())
        }
        JsonValue::Array(items) => Value::Array(items.iter().map(value).collect()),
        other => Value::from_json(other),
    }
}

fn record(json: &JsonValue) -> BTreeMap<String, Value> {
    match value(json) {
        Value::Object(map) => map,
        other => panic!("expected an object, got {other:?}"),
    }
}

fn write(t: &mut Transaction<'_>, w: &JsonValue) -> cairndb_core::Result<()> {
    let s = |k: &str| w[k].as_str().unwrap_or_default().to_owned();
    let (collection, key, field) = (s("collection"), s("key"), s("field"));
    match w["op"].as_str().expect("an op") {
        "insert" => t.insert(&collection, &record(&w["values"])).map(|_| ()),
        "update" => t.update(&collection, &key, &record(&w["values"])),
        "delete" => t.delete(&collection, &key),
        "add" => t.add(&collection, &key, &field, &value(&w["amount"])),
        "setAdd" => t.set_add(&collection, &key, &field, &value(&w["value"])),
        "setRemove" => t.set_remove(&collection, &key, &field, &value(&w["value"])),
        "resolve" => t.resolve(&collection, &key, &field, &value(&w["value"])),
        "resolveDelete" => t.resolve_delete(&collection, &key, w["keep"].as_bool().expect("keep")),
        other => panic!("unknown write `{other}`"),
    }
}

/// The device of one vector: a database file, closed while the runner reads the file itself.
struct Device {
    path: PathBuf,
    platform: Arc<TestPlatform>,
    schemas: Vec<Schema>,
    db: Option<Database>,
}

impl Device {
    fn db(&mut self) -> &mut Database {
        self.db.as_mut().expect("open")
    }

    /// Closes the database, runs `read` on its file, and opens it again.
    fn read_file<T>(&mut self, read: impl FnOnce(&rusqlite::Connection) -> T) -> T {
        self.db.take().expect("open").close().expect("closes");
        let conn = rusqlite::Connection::open(&self.path).expect("opens with SQLite");
        let out = read(&conn);
        drop(conn);
        self.db = Some(open(&self.path, &self.platform, &self.schemas).expect("opens again"));
        out
    }
}

fn open(
    path: &Path,
    platform: &Arc<TestPlatform>,
    schemas: &[Schema],
) -> cairndb_core::Result<Database> {
    Database::open(
        Location::File(path),
        "test",
        schemas,
        Box::new(Arc::clone(platform)),
    )
}

fn temp_path(id: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "cairndb-core-test-{}-storage-{id}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir.join("db.sqlite")
}

fn check_forms(id: &str, device: &mut Device, vector: &JsonValue) {
    if let Some(forms) = vector["forms"].as_array() {
        let stored: Vec<(i64, String, Vec<u8>)> = device.read_file(|conn| {
            conn.prepare("SELECT version, schema, hash FROM cairn_schemas ORDER BY version")
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        });
        assert_eq!(stored.len(), forms.len(), "{id}: schema versions stored");
        let mut chained: Vec<u8> = Vec::new();
        for ((version, resolved, hash), form) in stored.iter().zip(forms) {
            // The vector's `hashed` is what the hash is made of: the previous hash, then it.
            let hashed = form["hashed"].as_str().expect("hashed");
            chained = Sha256::digest([chained.as_slice(), hashed.as_bytes()].concat()).to_vec();
            assert_eq!(
                hex(&chained),
                form["hash"].as_str().unwrap(),
                "{id}: the vector's hash of version {version} from `hashed`"
            );
            let mut without: JsonValue = serde_json::from_str(resolved).expect("resolved JSON");
            if let Some(collections) = without["collections"].as_object_mut() {
                for c in collections
                    .values_mut()
                    .filter_map(JsonValue::as_object_mut)
                {
                    c.remove("history");
                    c.remove("indexes");
                }
            }
            let hashed_json: JsonValue = serde_json::from_str(hashed).expect("hashed JSON");
            assert_eq!(
                without, hashed_json,
                "{id}: `hashed` of version {version} is the resolved form without history and indexes"
            );
            assert_eq!(Some(*version), form["version"].as_i64(), "{id}");
            assert_eq!(
                resolved, &form["resolved"],
                "{id}: resolved form of version {version}"
            );
            assert_eq!(
                hex(hash),
                form["hash"].as_str().unwrap(),
                "{id}: hash of version {version}"
            );
        }
    }
    if let Some(ids) = vector["ids"].as_object() {
        let stored = device.read_file(|conn| {
            let mut out = BTreeMap::new();
            let collections: Vec<(i64, String)> = conn
                .prepare("SELECT collection, name FROM cairn_collections WHERE removed IS NULL")
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            for (collection, name) in collections {
                let fields: BTreeMap<String, i64> = conn
                    .prepare(
                        "SELECT path, field FROM cairn_fields
                         WHERE collection = ?1 AND removed IS NULL",
                    )
                    .unwrap()
                    .query_map([collection], |r| Ok((r.get(0)?, r.get(1)?)))
                    .unwrap()
                    .collect::<rusqlite::Result<_>>()
                    .unwrap();
                out.insert(
                    name,
                    serde_json::json!({ "id": collection, "fields": fields }),
                );
            }
            out
        });
        let expected: BTreeMap<String, JsonValue> =
            ids.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        assert_eq!(stored, expected, "{id}: collection and field ids");
    }
}

fn local_step(id: &str, device: &mut Device, own: &[u8], step: &JsonValue) {
    device
        .platform
        .set_time(step["time"].as_i64().expect("a time"));
    let before = device
        .db()
        .entries_since(&BTreeMap::new())
        .expect("entries");
    let writes = step["transaction"].as_array().expect("writes");
    let result = device
        .db()
        .write(|t| writes.iter().try_for_each(|w| write(t, w)));
    let after = device
        .db()
        .entries_since(&BTreeMap::new())
        .expect("entries");
    let note = step["note"].as_str().unwrap_or_default();
    if let Some(error) = step["expect"]["error"].as_str() {
        let e = result.expect_err(&format!("{id}: {note}: the transaction must fail"));
        assert_eq!(e.kind().name(), error, "{id}: {note}: {e}");
        assert_eq!(
            after, before,
            "{id}: {note}: a refused transaction writes nothing"
        );
        return;
    }
    result.unwrap_or_else(|e| panic!("{id}: {note}: {e}"));
    assert_eq!(after.len(), before.len() + 1, "{id}: {note}: one new entry");
    let mut entry = after.last().expect("an entry").as_bytes().to_vec();
    // The device's own id stands in the vector as `device`: an array of six, then a byte
    // string of 16 bytes.
    assert_eq!(entry[..2], [0x86, 0x50], "{id}: {note}: the entry's head");
    assert_eq!(
        entry[2..18],
        device.db().device_id(),
        "{id}: {note}: the device id"
    );
    entry[2..18].copy_from_slice(own);
    let expected = bytes(&step["expect"]["entry"]);
    if entry != expected {
        let at = entry.iter().zip(&expected).position(|(a, b)| a != b);
        panic!(
            "{id}: {note}: the entry differs (lengths {} and {}, first difference at {at:?})\n got: {}\nwant: {}",
            entry.len(),
            expected.len(),
            hex(&entry[..entry.len().min(4096)]),
            hex(&expected[..expected.len().min(4096)])
        );
    }
    assert_eq!(
        hex(&Sha256::digest(&expected)),
        step["expect"]["digest"].as_str().unwrap(),
        "{id}: {note}: the vector's digest"
    );
}

fn receive_step(id: &str, device: &mut Device, step: &JsonValue) {
    let entries: Vec<Entry> = step["receive"]
        .as_array()
        .expect("entries")
        .iter()
        .map(|e| Entry::from_bytes(bytes(e)))
        .collect();
    let before = held(device);
    let report = device.db().apply(&entries).expect("applying entries");
    let after = held(device);
    let note = step["note"].as_str().unwrap_or_default();
    let expect = &step["expect"];
    let refused: Vec<(usize, &str, &str)> = report
        .refused
        .iter()
        .map(|(i, e)| (*i, e.name(), e.message()))
        .collect();
    let want: Vec<(usize, &str)> = expect["refused"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                usize::try_from(r["index"].as_u64().unwrap()).unwrap(),
                r["error"].as_str().unwrap(),
            )
        })
        .collect();
    let got: Vec<(usize, &str)> = refused.iter().map(|(i, e, _)| (*i, *e)).collect();
    let counts = (report.applied, report.already_held, report.held_back);
    let want_counts = (
        usize::try_from(expect["applied"].as_u64().unwrap()).unwrap(),
        usize::try_from(expect["alreadyHeld"].as_u64().unwrap()).unwrap(),
        usize::try_from(expect["heldBack"].as_u64().unwrap()).unwrap(),
    );
    assert!(
        got == want && counts == want_counts,
        "{id}: {note}: got applied, held, held back {counts:?} and refused {refused:?}; want {want_counts:?} and {want:?}"
    );
    // What was taken in is held byte for byte as it arrived, and nothing else was stored.
    let sent: BTreeSet<Vec<u8>> = entries.iter().map(|e| e.as_bytes().to_vec()).collect();
    let new: Vec<&Vec<u8>> = after.difference(&before).collect();
    assert!(
        new.iter().all(|e| sent.contains(*e)) && new.len() == report.applied,
        "{id}: {note}: {} new entries held, {} applied; each must be one of the entries sent, unchanged",
        new.len(),
        report.applied
    );
}

/// Every entry the device would send: its own and those it took in, local-only collections left out.
fn held(device: &mut Device) -> BTreeSet<Vec<u8>> {
    device
        .db()
        .entries_since(&BTreeMap::new())
        .expect("entries")
        .iter()
        .map(|e| e.as_bytes().to_vec())
        .collect()
}

fn export_step(id: &str, device: &mut Device, step: &JsonValue) {
    let mut options = ExportOptions::default()
        .with_conflicts(step["export"]["conflicts"].as_bool().unwrap_or(false));
    if let Some(list) = step["export"]["collections"].as_array() {
        options = options.with_collections(list.iter().map(|n| n.as_str().unwrap()));
    }
    let mut out = Vec::new();
    device
        .db()
        .export_with(&options, &mut out)
        .unwrap_or_else(|e| panic!("{id}: export: {e}"));
    let text = String::from_utf8(out).expect("UTF-8");
    let expected: String = step["expect"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|line| [line.as_str().unwrap(), "\n"])
        .collect();
    assert_eq!(text, expected, "{id}: export");
}

/// Imports the step's lines, joined by line feeds, with its `onExisting`; the report or the
/// error, with the line it names, must be the step's.
fn import_step(id: &str, device: &mut Device, step: &JsonValue) {
    let on_existing = match step["import"]["onExisting"].as_str() {
        None | Some("fail") => OnExisting::Fail,
        Some("skip") => OnExisting::Skip,
        Some("replace") => OnExisting::Replace,
        Some(other) => panic!("{id}: onExisting {other}"),
    };
    let text: String = match step["import"]["text"].as_str() {
        Some(text) => text.to_owned(),
        None => step["import"]["lines"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|line| [line.as_str().unwrap(), "\n"])
            .collect(),
    };
    let mut options = ImportOptions::default().with_on_existing(on_existing);
    if let Some(bytes) = step["import"]["maxLineBytes"].as_u64() {
        options = options.with_max_line_bytes(usize::try_from(bytes).unwrap());
    }
    let result = device.db().import_with(&options, &mut text.as_bytes());
    let expect = &step["expect"];
    match (result, expect["error"].as_str()) {
        (Ok(report), None) => {
            let got = [report.records, report.replaced, report.skipped];
            let want = ["records", "replaced", "skipped"].map(|k| expect[k].as_u64().unwrap());
            assert_eq!(
                got, want,
                "{id}: import report (records, replaced, skipped)"
            );
        }
        (Err(e), Some(error)) => {
            assert_eq!(e.name(), error, "{id}: {e}");
            let line = format!("line {}: ", expect["line"].as_u64().unwrap());
            assert!(e.message().starts_with(&line), "{id}: {e} must name {line}");
        }
        (got, _) => panic!("{id}: import gave {got:?}; want {expect}"),
    }
}

fn frontier(json: &JsonValue) -> BTreeMap<DeviceId, u64> {
    json.as_object()
        .expect("a frontier")
        .iter()
        .map(|(id, n)| {
            let id: DeviceId = unhex(id).try_into().expect("a 16-byte id");
            (id, n.as_u64().expect("a write number"))
        })
        .collect()
}

/// A new, empty database with the device's schemas, in memory.
fn empty(device: &Device) -> Database {
    let platform = TestPlatform::new(0, 2).with_device_byte(b'L');
    Database::open(
        Location::Memory,
        "test",
        &device.schemas,
        Box::new(platform),
    )
    .expect("opens")
}

/// Every record, as an export writes them.
fn records(db: &Database) -> String {
    let mut out = Vec::new();
    db.export(None, &mut out).expect("exports");
    String::from_utf8(out).expect("UTF-8")
}

/// The content of a snapshot must be the vector's bytes, and an empty database that loads it
/// must show the same records and hold the frontier.
fn snapshot_step(id: &str, device: &mut Device, step: &JsonValue) {
    let at = frontier(&step["snapshot"]);
    let mut content = Vec::new();
    device
        .db()
        .export_snapshot(&at, &mut content)
        .unwrap_or_else(|e| panic!("{id}: snapshot: {e}"));
    assert_eq!(
        hex(&content),
        hex(&bytes(&step["expect"]["content"])),
        "{id}: the content"
    );
    let mut loaded = empty(device);
    loaded
        .load_snapshot(&mut content.as_slice(), &SnapshotLoad::default())
        .unwrap_or_else(|e| panic!("{id}: load: {e}"));
    assert_eq!(loaded.version_vector().unwrap(), at, "{id}: the frontier");
    assert_eq!(records(&loaded), records(device.db()), "{id}: the records");
    loaded.check_derived_tables().expect("derived tables");
}

/// An empty database refuses the content, and stays empty.
fn load_step(id: &str, device: &Device, step: &JsonValue) {
    let note = step["note"].as_str().unwrap_or_default();
    let mut db = empty(device);
    let error = db
        .load_snapshot(
            &mut bytes(&step["load"]).as_slice(),
            &SnapshotLoad::default(),
        )
        .expect_err(&format!("{id}: {note}: the content must be refused"));
    assert_eq!(
        error.name(),
        step["expect"]["error"].as_str().unwrap(),
        "{id}: {note}: {error}"
    );
    assert!(
        db.version_vector().unwrap().is_empty(),
        "{id}: {note}: nothing is kept"
    );
}

/// The device takes a new id, and the transactions above the numbers in `from` move under it.
fn take_step(id: &str, device: &mut Device, own: &[u8], step: &JsonValue) {
    let new: DeviceId = unhex(step["take"].as_str().expect("an id"))
        .try_into()
        .expect("a 16-byte id");
    let current = device.db().device_id();
    let from: Vec<(DeviceId, u64)> = frontier(&step["from"])
        .into_iter()
        .map(|(id, last)| (if id == *own { current } else { id }, last))
        .collect();
    let take = SyncChange::TakeDeviceId {
        id: new,
        from: &from,
        offset: 1,
    };
    device
        .db()
        .write_sync(&[take])
        .unwrap_or_else(|e| panic!("{id}: take: {e}"));
    assert_eq!(device.db().device_id(), new, "{id}: the device's id");
    check_own(id, device, (current, own), step);
}

/// The device starts again from the content.
fn restart_step(id: &str, device: &mut Device, own: &[u8], step: &JsonValue) {
    let mut options = SnapshotLoad::default();
    options.restart = true;
    device
        .db()
        .load_snapshot(&mut bytes(&step["restart"]).as_slice(), &options)
        .unwrap_or_else(|e| panic!("{id}: restart: {e}"));
    let current = device.db().device_id();
    check_own(id, device, (current, own), step);
}

/// The transactions under the device's current id must be the step's entries, with the id it had
/// (`was`) written as the vector's `device`, and an export with conflicts the step's lines.
fn check_own(id: &str, device: &mut Device, (was, own): (DeviceId, &[u8]), step: &JsonValue) {
    let mut others = device.db().version_vector().expect("a vector");
    others.remove(&device.db().device_id());
    let entries = device.db().entries_since(&others).expect("entries");
    let got: Vec<String> = entries
        .iter()
        .map(|entry| hex(entry.as_bytes()).replace(&hex(&was), &hex(own)))
        .collect();
    let mut out = Vec::new();
    let options = ExportOptions::default().with_conflicts(true);
    device
        .db()
        .export_with(&options, &mut out)
        .expect("exports");
    // An export names a write's device: the vector's `device` for this one.
    let lines = String::from_utf8(out).expect("UTF-8");
    let got = serde_json::json!({ "entries": got, "lines": lines.lines().collect::<Vec<_>>() });
    assert_eq!(got, step["expect"], "{id}: {got}");
}

fn column_step(id: &str, device: &mut Device, step: &JsonValue) {
    let c = &step["column"];
    let (collection, key, field) = (
        c["collection"].as_str().unwrap().to_owned(),
        c["key"].as_str().unwrap().to_owned(),
        c["field"].as_str().unwrap().to_owned(),
    );
    let cell: rusqlite::types::Value = device.read_file(|conn| {
        let cid: i64 = conn
            .query_row(
                "SELECT collection FROM cairn_collections WHERE name = ?1 AND removed IS NULL",
                [&collection],
                |r| r.get(0),
            )
            .unwrap();
        let fid: i64 = conn
            .query_row(
                "SELECT field FROM cairn_fields
                 WHERE collection = ?1 AND path = ?2 AND removed IS NULL",
                rusqlite::params![cid, field],
                |r| r.get(0),
            )
            .unwrap();
        conn.query_row(
            &format!("SELECT f{fid} FROM cairn_c{cid} WHERE key = ?1"),
            [&key],
            |r| r.get(0),
        )
        .unwrap()
    });
    let expect = &step["expect"];
    let what = format!("{id}: the column of {collection} {key} {field}");
    match cell {
        rusqlite::types::Value::Blob(b) => {
            assert_eq!(Some(hex(&b).as_str()), expect["blob"].as_str(), "{what}");
        }
        rusqlite::types::Value::Text(t) => {
            assert_eq!(Some(t.as_str()), expect["text"].as_str(), "{what}");
        }
        other => panic!("{what}: {other:?}"),
    }
}

fn run_vector(vector: &JsonValue) {
    let id = vector["id"].as_str().expect("an id");
    let schemas: cairndb_core::Result<Vec<Schema>> = vector["schemas"]
        .as_array()
        .expect("schemas")
        .iter()
        .map(Schema::from_json)
        .collect();
    let platform = Arc::new(TestPlatform::new(0, 1).with_device_byte(b'A'));
    let path = temp_path(id);
    if let Some(error) = vector["open"]["error"].as_str() {
        let result = schemas.and_then(|s| open(&path, &platform, &s));
        let e = result
            .err()
            .unwrap_or_else(|| panic!("{id}: opening must fail"));
        assert_eq!(e.name(), error, "{id}: {e}");
        return;
    }
    let schemas = schemas.unwrap_or_else(|e| panic!("{id}: the schemas are refused: {e}"));
    let db = open(&path, &platform, &schemas).unwrap_or_else(|e| panic!("{id}: open: {e}"));
    let mut device = Device {
        path,
        platform,
        schemas,
        db: Some(db),
    };
    let own = unhex(vector["device"].as_str().expect("a device"));
    check_forms(id, &mut device, vector);
    for step in vector["steps"].as_array().map_or(&[][..], Vec::as_slice) {
        if step.get("transaction").is_some() {
            local_step(id, &mut device, &own, step);
        } else if step.get("receive").is_some() {
            receive_step(id, &mut device, step);
        } else if step.get("export").is_some() {
            export_step(id, &mut device, step);
        } else if step.get("import").is_some() {
            import_step(id, &mut device, step);
        } else if step.get("snapshot").is_some() {
            snapshot_step(id, &mut device, step);
        } else if step.get("load").is_some() {
            load_step(id, &device, step);
        } else if step.get("take").is_some() {
            take_step(id, &mut device, &own, step);
        } else if step.get("restart").is_some() {
            restart_step(id, &mut device, &own, step);
        } else if step.get("column").is_some() {
            column_step(id, &mut device, step);
        } else {
            panic!("{id}: unknown step {step}");
        }
        device
            .db()
            .check_derived_tables()
            .unwrap_or_else(|e| panic!("{id}: after a step: {e}"));
    }
    let dir = device.path.parent().expect("a folder").to_owned();
    device.db.take().expect("open").close().expect("closes");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn storage_vectors() {
    let mut files: Vec<PathBuf> = std::fs::read_dir(vectors_dir())
        .expect("spec/vectors/storage")
        .map(|e| e.expect("an entry").path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    files.sort();
    assert!(files.len() >= 18, "found {} storage vectors", files.len());
    let mut failed = Vec::new();
    for file in &files {
        let text = std::fs::read_to_string(file).expect("a vector");
        let vector: JsonValue = serde_json::from_str(&text).expect("JSON");
        let id = vector["id"].as_str().unwrap_or_default().to_owned();
        if let Err(panic) = std::panic::catch_unwind(|| run_vector(&vector)) {
            let message = panic
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                .unwrap_or_default();
            failed.push(format!("{id}: {message}"));
        }
    }
    println!(
        "storage vectors: {} files; passed {}, failed {}",
        files.len(),
        files.len() - failed.len(),
        failed.len()
    );
    assert!(failed.is_empty(), "failed:\n{}", failed.join("\n\n"));
}
