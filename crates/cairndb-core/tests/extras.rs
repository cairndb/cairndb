//! Upserts and bulk writes, local-only collections, several databases and deleting one, copies
//! of one file on one machine, logging, and the exactness fixes for JSON numbers.

#![allow(
    clippy::too_many_lines,
    reason = "scenario tests check many steps in a row"
)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use cairndb_core::{
    Database, ErrorKind, Location, LogLevel, Logger, Platform, Query, Schema, TestPlatform, Value,
};
use serde_json::{Value as Json, json};

fn schema(json: &Json) -> Schema {
    Schema::from_json(json).unwrap_or_else(|e| panic!("schema refused: {e}"))
}

/// Version 1: `items` (synced) and `settings` (local-only).
fn v1() -> Schema {
    schema(&json!({ "version": 1, "collections": {
        "items": { "primaryKey": "id", "fields": {
            "id": { "type": "string" },
            "name": { "type": "string", "required": true },
            "price": { "type": "number" },
            "stock": { "type": "counter" },
            "tags": { "type": "array", "items": "string", "conflicts": "set" }
        } },
        "settings": { "primaryKey": "id", "local": true, "fields": {
            "id": { "type": "string" },
            "value": { "type": "string" },
            "opened": { "type": "counter" }
        } }
    } }))
}

fn record(json: &Json) -> BTreeMap<String, Value> {
    match Value::from_json(json) {
        Value::Object(map) => map,
        _ => panic!("a record is an object"),
    }
}

fn open_with(platform: &Arc<TestPlatform>, location: Location<'_>) -> Database {
    Database::open(location, "test", &[v1()], Box::new(Arc::clone(platform))).expect("opens")
}

fn open() -> (Database, Arc<TestPlatform>) {
    let platform = Arc::new(TestPlatform::new(1_000, 1));
    (open_with(&platform, Location::Memory), platform)
}

fn kind<T: std::fmt::Debug>(result: cairndb_core::Result<T>) -> ErrorKind {
    result.expect_err("should fail").kind()
}

fn temp_dir(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("cairndb-core-extras-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn sync(from: &Database, to: &mut Database) {
    let entries = from.entries_since(&to.version_vector().unwrap()).unwrap();
    let report = to.apply(&entries).unwrap();
    assert!(report.refused.is_empty(), "{:?}", report.refused);
    assert_eq!(report.held_back, 0);
}

#[test]
fn upsert_inserts_then_changes_only_the_given_fields() {
    let (mut db, _) = open();
    let key = db
        .upsert(
            "items",
            &record(&json!({ "id": "a", "name": "Tea", "price": 2.5, "stock": 3 })),
        )
        .unwrap();
    assert_eq!(key, "a");
    db.upsert("items", &record(&json!({ "id": "a", "price": 3.0 })))
        .unwrap();
    let values = db.get("items", "a").unwrap().unwrap().values;
    assert_eq!(values["name"], Value::from("Tea"));
    assert_eq!(values["price"], Value::Number(3.0));
    // A key alone changes nothing and makes no write.
    let before = db.version_vector().unwrap();
    db.upsert("items", &record(&json!({ "id": "a" }))).unwrap();
    assert_eq!(db.version_vector().unwrap(), before);
    // An existing record's counter changes only by additions.
    assert_eq!(
        kind(db.upsert("items", &record(&json!({ "id": "a", "stock": 5 })))),
        ErrorKind::InvalidValue
    );
    assert_eq!(
        kind(db.upsert("items", &record(&json!({ "name": "no key" })))),
        ErrorKind::InvalidValue
    );
    // A deleted record is inserted again.
    db.delete("items", "a").unwrap();
    db.upsert("items", &record(&json!({ "id": "a", "name": "Again" })))
        .unwrap();
    let values = db.get("items", "a").unwrap().unwrap().values;
    assert_eq!(values["name"], Value::from("Again"));
    assert!(!values.contains_key("price"));
    db.check_derived_tables().unwrap();
}

#[test]
fn bulk_writes_give_a_result_per_record_in_one_transaction() {
    let (mut db, _) = open();
    db.insert("items", &record(&json!({ "id": "taken", "name": "Old" })))
        .unwrap();
    let before = db.entries_since(&BTreeMap::new()).unwrap().len();
    let results = db
        .bulk_insert(
            "items",
            &[
                record(&json!({ "id": "a", "name": "A" })),
                record(&json!({ "id": "taken", "name": "Twice" })),
                record(&json!({ "id": "b" })),
                record(&json!({ "id": "c", "name": "C", "price": "cheap" })),
                record(&json!({ "id": "d", "name": "D", "stock": 4 })),
                record(&json!({ "id": "a", "name": "A again" })),
            ],
        )
        .unwrap();
    let kinds: Vec<_> = results
        .iter()
        .map(|r| {
            r.as_ref()
                .map(String::as_str)
                .map_err(cairndb_core::Error::kind)
        })
        .collect();
    assert_eq!(
        kinds,
        [
            Ok("a"),
            Err(ErrorKind::Exists),
            Err(ErrorKind::Required),
            Err(ErrorKind::InvalidValue),
            Ok("d"),
            Err(ErrorKind::Exists),
        ]
    );
    // The two that passed are one transaction.
    assert_eq!(
        db.entries_since(&BTreeMap::new()).unwrap().len(),
        before + 1
    );
    assert_eq!(
        db.get("items", "taken").unwrap().unwrap().values["name"],
        Value::from("Old")
    );

    let results = db
        .bulk_upsert(
            "items",
            &[
                record(&json!({ "id": "a", "price": 1.5 })),
                record(&json!({ "id": "e", "name": "E" })),
                record(&json!({ "id": "f" })),
            ],
        )
        .unwrap();
    assert!(results[0].is_ok() && results[1].is_ok());
    assert_eq!(results[2].as_ref().unwrap_err().kind(), ErrorKind::Required);
    assert_eq!(
        db.get("items", "a").unwrap().unwrap().values["price"],
        Value::Number(1.5)
    );

    let results = db.bulk_delete("items", &["a", "nope", "e"]).unwrap();
    assert!(results[0].is_ok() && results[2].is_ok());
    assert_eq!(results[1].as_ref().unwrap_err().kind(), ErrorKind::NotFound);
    assert!(db.get("items", "a").unwrap().is_none());

    // Inside a larger transaction, a record's failure does not stop the others from committing.
    db.write(|tx| {
        tx.insert("items", &record(&json!({ "id": "g", "name": "G" })))?;
        let results = tx.bulk_insert("items", &[record(&json!({ "id": "g", "name": "G" }))])?;
        assert_eq!(results[0].as_ref().unwrap_err().kind(), ErrorKind::Exists);
        Ok(())
    })
    .unwrap();
    assert!(db.get("items", "g").unwrap().is_some());
    db.check_derived_tables().unwrap();
}

#[test]
fn local_only_collections_never_leave_the_device() {
    let platform_a = Arc::new(TestPlatform::new(1_000, 1).with_device_byte(1));
    let platform_b = Arc::new(TestPlatform::new(1_000, 2).with_device_byte(2));
    let mut a = open_with(&platform_a, Location::Memory);
    let mut b = open_with(&platform_b, Location::Memory);
    let vector = a.version_vector().unwrap();
    let recorded = platform_a.load_write_number(&a.device_id()).unwrap();
    a.insert(
        "settings",
        &record(&json!({ "id": "theme", "value": "dark" })),
    )
    .unwrap();
    a.add("settings", "theme", "opened", &Value::Integer(2))
        .unwrap();
    // No entry to send, no change to the version vector or the write-number record.
    assert_eq!(a.entries_since(&BTreeMap::new()).unwrap().len(), 0);
    assert_eq!(a.version_vector().unwrap(), vector);
    assert_eq!(
        platform_a.load_write_number(&a.device_id()).unwrap(),
        recorded
    );
    // One transaction can write both kinds: both commit; only the shared write is sent.
    a.write(|tx| {
        tx.insert("items", &record(&json!({ "id": "x", "name": "X" })))?;
        tx.update("settings", "theme", &record(&json!({ "value": "light" })))?;
        Ok(())
    })
    .unwrap();
    assert_eq!(a.entries_since(&BTreeMap::new()).unwrap().len(), 1);
    sync(&a, &mut b);
    assert!(b.get("items", "x").unwrap().is_some());
    assert!(b.get("settings", "theme").unwrap().is_none());
    // A failed transaction stores neither part.
    let failed = a.write(|tx| {
        tx.update("settings", "theme", &record(&json!({ "value": "blue" })))?;
        tx.insert("items", &record(&json!({ "id": "x", "name": "again" })))?;
        Ok(())
    });
    assert_eq!(kind(failed), ErrorKind::Exists);
    let theme = a.get("settings", "theme").unwrap().unwrap();
    assert_eq!(theme.values["value"], Value::from("light"));
    assert_eq!(
        theme.values["opened"],
        Value::Decimal(cairndb_core::Decimal::new(2, 0).unwrap())
    );
    // A transaction under the local id, which a faulty peer could learn from history, is
    // refused: B's first entry with its device id replaced.
    let local_id = a.history("settings", "theme").unwrap()[0].device;
    b.insert("items", &record(&json!({ "id": "z", "name": "Z" })))
        .unwrap();
    let mut forged = b
        .entries_since(&BTreeMap::new())
        .unwrap()
        .into_iter()
        .map(cairndb_core::Entry::into_bytes)
        .find(|bytes| bytes.windows(16).any(|w| w == b.device_id()))
        .unwrap();
    let at = forged.windows(16).position(|w| w == b.device_id()).unwrap();
    forged[at..at + 16].copy_from_slice(&local_id);
    let report = a.apply(&[cairndb_core::Entry::from_bytes(forged)]).unwrap();
    assert_eq!(report.refused.len(), 1);
    assert_eq!(report.refused[0].1.kind(), ErrorKind::WriteIdReused);
    // History and queries work on local records too.
    assert_eq!(a.history("settings", "theme").unwrap().len(), 3);
    let found = a
        .find(
            "settings",
            &Query::parse(r#"{"where": {"value": "light"}}"#).unwrap(),
        )
        .unwrap();
    assert_eq!(found.records.len(), 1);
    // B's own writes still go to A, after A's local writes.
    b.insert("items", &record(&json!({ "id": "y", "name": "Y" })))
        .unwrap();
    sync(&b, &mut a);
    assert!(a.get("items", "y").unwrap().is_some());
    a.check_derived_tables().unwrap();
    b.check_derived_tables().unwrap();
}

#[test]
fn local_cannot_change_between_versions() {
    let platform = Arc::new(TestPlatform::new(1_000, 1));
    let mut db = open_with(&platform, Location::Memory);
    let mut v2 = serde_json::to_value(json!({ "version": 2, "collections": {
        "items": { "primaryKey": "id", "fields": {
            "id": { "type": "string" },
            "name": { "type": "string", "required": true },
            "price": { "type": "number" },
            "stock": { "type": "counter" },
            "tags": { "type": "array", "items": "string", "conflicts": "set" }
        } },
        "settings": { "primaryKey": "id", "fields": {
            "id": { "type": "string" },
            "value": { "type": "string" },
            "opened": { "type": "counter" }
        } }
    } }))
    .unwrap();
    assert_eq!(
        kind(db.migrate(&[v1(), schema(&v2)])),
        ErrorKind::SchemaChangeNotAllowed
    );
    v2["collections"]["settings"]["local"] = json!(true);
    db.migrate(&[v1(), schema(&v2)]).unwrap();
    v2["collections"]["settings"]["local"] = json!("yes");
    assert_eq!(kind(Schema::from_json(&v2)), ErrorKind::InvalidSchema);
}

#[test]
fn copies_of_one_file_on_one_machine_move_to_a_new_id() {
    let dir = temp_dir("copies");
    let first = dir.join("a.sqlite");
    let second = dir.join("b.sqlite");
    let platform = Arc::new(TestPlatform::new(1_000, 3));
    let mut a = open_with(&platform, Location::File(&first));
    a.insert("items", &record(&json!({ "id": "one", "name": "One" })))
        .unwrap();
    a.close().unwrap();
    std::fs::copy(&first, &second).unwrap();
    let mut a = open_with(&platform, Location::File(&first));
    let mut b = open_with(&platform, Location::File(&second));
    // Both copies pass the check at opening: the record holds their `held`.
    assert_eq!(a.device_id(), b.device_id());
    let shared = a.device_id();
    a.insert("items", &record(&json!({ "id": "two", "name": "Two" })))
        .unwrap();
    // B's transaction finds the record changed and moves to a new id before it commits.
    b.write(|tx| {
        tx.insert("items", &record(&json!({ "id": "three", "name": "Three" })))?;
        tx.add("items", "one", "stock", &Value::Integer(5))?;
        Ok(())
    })
    .unwrap();
    assert_eq!(a.device_id(), shared);
    assert_ne!(b.device_id(), shared);
    assert_eq!(b.version_vector().unwrap()[&b.device_id()], 2);
    assert_eq!(platform.load_write_number(&b.device_id()).unwrap(), Some(2));
    b.check_derived_tables().unwrap();
    // The two copies exchange their writes with no reused write id.
    sync(&a, &mut b);
    sync(&b, &mut a);
    for db in [&a, &b] {
        for key in ["one", "two", "three"] {
            assert!(db.get("items", key).unwrap().is_some(), "{key}");
        }
        assert_eq!(
            db.get("items", "one").unwrap().unwrap().values["stock"],
            Value::Decimal(cairndb_core::Decimal::new(5, 0).unwrap())
        );
        db.check_derived_tables().unwrap();
    }
    assert_eq!(a.version_vector().unwrap(), b.version_vector().unwrap());
    // B goes on under its new id.
    b.insert("items", &record(&json!({ "id": "four", "name": "Four" })))
        .unwrap();
    assert_eq!(b.version_vector().unwrap()[&b.device_id()], 3);
    sync(&b, &mut a);
}

#[test]
fn several_databases_open_at_once_each_with_its_own_id() {
    let dir = temp_dir("several");
    let platform = Arc::new(TestPlatform::new(1_000, 4));
    let mut one = open_with(&platform, Location::File(&dir.join("one.sqlite")));
    let mut two = open_with(&platform, Location::File(&dir.join("two.sqlite")));
    let three = open_with(&platform, Location::Memory);
    assert_ne!(one.device_id(), two.device_id());
    assert_ne!(two.device_id(), three.device_id());
    one.insert("items", &record(&json!({ "id": "a", "name": "A" })))
        .unwrap();
    two.insert("items", &record(&json!({ "id": "b", "name": "B" })))
        .unwrap();
    assert!(one.get("items", "b").unwrap().is_none());
    assert!(two.get("items", "a").unwrap().is_none());
    // One file is open once at a time.
    let again = Database::open(
        Location::File(&dir.join("one.sqlite")),
        "test",
        &[v1()],
        Box::new(Arc::clone(&platform)),
    );
    assert_eq!(kind(again), ErrorKind::DatabaseLocked);
    one.close().unwrap();
    let one = open_with(&platform, Location::File(&dir.join("one.sqlite")));
    assert!(one.get("items", "a").unwrap().is_some());
}

/// Removes a file for the test platform, as a native platform does.
fn remove_file(path: &Path) -> cairndb_core::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(cairndb_core::Error::new(
            ErrorKind::Storage,
            format!("cannot remove {}: {e}", path.display()),
        )),
    }
}

fn exists(path: &Path) -> bool {
    std::fs::metadata(path).is_ok()
}

/// A test platform that removes files, recording each, and tells whether one is there.
fn recording_platform() -> (TestPlatform, Arc<Mutex<Vec<PathBuf>>>) {
    let removed: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
    let record_removal = Arc::clone(&removed);
    let platform = TestPlatform::new(1_000, 5)
        .with_file_remover(move |file: &Path| {
            record_removal.lock().unwrap().push(file.to_owned());
            remove_file(file)
        })
        .with_file_checker(|file: &Path| Ok(std::fs::symlink_metadata(file).is_ok()));
    (platform, removed)
}

/// Deleting at `path`, where something is that SQLite cannot open, fails with `storage` and
/// removes nothing, the log beside it included.
fn deleting_is_refused_and_removes_nothing(dir: &Path, path: &Path) {
    let log = PathBuf::from(format!("{}-wal", path.display()));
    std::fs::write(&log, b"another app's log").unwrap();
    let (platform, removed) = recording_platform();
    let error = Database::delete_database_file(path, &platform).expect_err("refused");
    assert_eq!(error.kind(), ErrorKind::Storage);
    assert!(error.to_string().contains("left as it is"), "{error}");
    assert!(removed.lock().unwrap().is_empty());
    assert_eq!(std::fs::read(&log).unwrap(), b"another app's log");
    assert!(exists(dir));
}

#[test]
fn deleting_at_a_folder_fails_and_removes_nothing() {
    let dir = temp_dir("delete-folder");
    let path = dir.join("folder.sqlite");
    std::fs::create_dir(&path).unwrap();
    deleting_is_refused_and_removes_nothing(&dir, &path);
    assert!(path.is_dir());
}

#[cfg(unix)]
#[test]
fn deleting_a_file_this_device_may_not_read_fails_and_removes_nothing() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = temp_dir("delete-unreadable");
    let path = dir.join("unreadable.sqlite");
    std::fs::write(&path, b"SQLite format 3\0").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&path).is_ok() {
        // Run as a user that reads every file: nothing here cannot be opened.
        return;
    }
    deleting_is_refused_and_removes_nothing(&dir, &path);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"SQLite format 3\0");
}

#[test]
fn deleting_where_there_is_no_database_removes_the_files_a_crash_left() {
    let dir = temp_dir("delete-leftovers");
    let path = dir.join("gone.sqlite");
    for suffix in ["-wal", "-shm", "-journal"] {
        std::fs::write(format!("{}{suffix}", path.display()), b"old").unwrap();
    }
    let (platform, removed) = recording_platform();
    Database::delete_database_file(&path, &platform).unwrap();
    assert_eq!(removed.lock().unwrap().len(), 3);
    assert!(!removed.lock().unwrap().contains(&path));
    for suffix in ["-wal", "-shm", "-journal"] {
        assert!(!exists(Path::new(&format!("{}{suffix}", path.display()))));
    }
}

#[test]
fn deleting_where_the_platform_cannot_say_what_is_there_removes_nothing() {
    let dir = temp_dir("delete-no-checker");
    let path = dir.join("unknown.sqlite");
    std::fs::write(dir.join("unknown.sqlite-wal"), b"old").unwrap();
    let removed: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
    let record_removal = Arc::clone(&removed);
    let platform = TestPlatform::new(1_000, 5).with_file_remover(move |file: &Path| {
        record_removal.lock().unwrap().push(file.to_owned());
        remove_file(file)
    });
    let error = Database::delete_database_file(&path, &platform).expect_err("refused");
    assert_eq!(error.kind(), ErrorKind::NotSupported);
    assert!(removed.lock().unwrap().is_empty());
    assert!(exists(&dir.join("unknown.sqlite-wal")));
}

#[test]
fn deleting_where_a_database_is_made_meanwhile_says_so() {
    let dir = temp_dir("delete-race");
    let path = dir.join("new.sqlite");
    // Nothing is there when asked first; a database is there by the second time.
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&asked);
    let platform = TestPlatform::new(1_000, 5)
        .with_file_remover(remove_file)
        .with_file_checker(move |_: &Path| {
            Ok(counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0)
        });
    let error = Database::delete_database_file(&path, &platform).expect_err("refused");
    assert_eq!(error.kind(), ErrorKind::Storage);
    assert!(error.to_string().contains("made at the path"), "{error}");
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[test]
fn deleting_a_database_removes_its_files_and_record() {
    let dir = temp_dir("delete");
    let path = dir.join("doomed.sqlite");
    // The platform records the order it removes files in.
    let (platform, removed) = recording_platform();
    let platform = Arc::new(platform);
    let mut db = open_with(&platform, Location::File(&path));
    db.insert("items", &record(&json!({ "id": "a", "name": "A" })))
        .unwrap();
    let device = db.device_id();
    assert_eq!(
        kind(Database::delete_database_file(&path, platform.as_ref())),
        ErrorKind::DatabaseLocked
    );
    db.delete_database().unwrap();
    assert!(!exists(&path));
    assert!(!exists(&dir.join("doomed.sqlite-wal")));
    // The journal files go first: a journal left after a failed removal must not sit beside
    // a new database made at the path.
    assert_eq!(removed.lock().unwrap().last(), Some(&path));
    assert_eq!(removed.lock().unwrap().len(), 4);
    assert_eq!(platform.load_write_number(&device).unwrap(), None);
    // Opening the path again makes a new, empty database.
    let db = open_with(&platform, Location::File(&path));
    assert_ne!(db.device_id(), device);
    assert!(db.get("items", "a").unwrap().is_none());
    let device = db.device_id();
    db.close().unwrap();
    // A closed database is deleted by its path.
    Database::delete_database_file(&path, platform.as_ref()).unwrap();
    assert!(!exists(&path));
    assert_eq!(platform.load_write_number(&device).unwrap(), None);
    // No file is nothing to do; a file that is not a CairnDB database is left alone.
    Database::delete_database_file(&path, platform.as_ref()).unwrap();
    let other = dir.join("other.sqlite");
    let conn = rusqlite::Connection::open(&other).unwrap();
    conn.execute_batch("CREATE TABLE t (x)").unwrap();
    drop(conn);
    assert_eq!(
        kind(Database::delete_database_file(&other, platform.as_ref())),
        ErrorKind::InvalidValue
    );
    assert!(exists(&other));
    // Opening it is refused too, and adds nothing to it: deleting the database would
    // otherwise delete the other app's tables.
    assert_eq!(
        kind(Database::open(
            Location::File(&other),
            "test",
            &[v1()],
            Box::new(Arc::clone(&platform)),
        )),
        ErrorKind::InvalidValue
    );
    let conn = rusqlite::Connection::open(&other).unwrap();
    let tables: i64 = conn
        .query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))
        .unwrap();
    let journal: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    drop(conn);
    assert_eq!((tables, journal.as_str()), (1, "delete"));
    let text = dir.join("notes.txt");
    std::fs::write(&text, "not a database at all, just some words in a file").unwrap();
    assert_eq!(
        kind(Database::delete_database_file(&text, platform.as_ref())),
        ErrorKind::InvalidValue
    );
    assert!(exists(&text));
    assert_eq!(
        kind(Database::open(
            Location::File(&text),
            "test",
            &[v1()],
            Box::new(Arc::clone(&platform)),
        )),
        ErrorKind::InvalidValue
    );
    // A database in memory is just closed.
    let (db, _) = open();
    db.delete_database().unwrap();
}

#[test]
fn json_whole_numbers_beyond_64_bits_are_refused_not_rounded() {
    let (mut db, _) = open();
    // 2^63 has an exact float: a number field takes it, a counter does not.
    let big: Json =
        serde_json::from_str(r#"{"id": "a", "name": "A", "price": 9223372036854775808}"#).unwrap();
    db.insert("items", &record(&big)).unwrap();
    let mut too_big = record(&big);
    too_big.insert("id".into(), Value::from("a2"));
    let amount = too_big.remove("price").unwrap();
    too_big.insert("stock".into(), amount);
    assert_eq!(kind(db.insert("items", &too_big)), ErrorKind::InvalidValue);
    let query = Query::parse(r#"{"where": {"price": 18446744073709551615}}"#).unwrap();
    assert_eq!(kind(db.find("items", &query)), ErrorKind::InvalidQuery);
    let beyond: Json =
        serde_json::from_str(r#"{"id": "c", "name": "C", "price": 18446744073709551617}"#).unwrap();
    assert_eq!(
        kind(db.insert("items", &record(&beyond))),
        ErrorKind::InvalidValue
    );
    // 2^64 has an exact float, so a number field takes it.
    let exact: Json =
        serde_json::from_str(r#"{"id": "d", "name": "D", "price": 18446744073709551616}"#).unwrap();
    db.insert("items", &record(&exact)).unwrap();
    assert_eq!(
        db.get("items", "d").unwrap().unwrap().values["price"],
        Value::Number(18_446_744_073_709_551_616.0)
    );
    // A whole float is a counter value in queries, as in writes.
    db.insert(
        "items",
        &record(&json!({ "id": "b", "name": "B", "stock": 12.0 })),
    )
    .unwrap();
    let query = Query::parse(r#"{"where": {"stock": 12.0}}"#).unwrap();
    assert_eq!(db.find("items", &query).unwrap().records.len(), 1);
}

#[test]
fn logs_say_what_happened_without_record_data() {
    let entries = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&entries);
    let logger = Logger::new(LogLevel::Debug, move |entry| {
        sink.lock().unwrap().push(format!(
            "{} {} {} {}",
            entry.level.name(),
            entry.database,
            entry.event,
            entry.message
        ));
    });
    let platform = Arc::new(TestPlatform::new(1_000, 6).with_logger(logger));
    let mut db = open_with(&platform, Location::Memory);
    db.insert(
        "items",
        &record(&json!({ "id": "secret-key", "name": "secret-value" })),
    )
    .unwrap();
    let _ = db.insert(
        "items",
        &record(&json!({ "id": "secret-key", "name": "secret-value" })),
    );
    let lines = entries.lock().unwrap().clone();
    assert!(
        lines.iter().any(|l| l.starts_with("info test opened")),
        "{lines:?}"
    );
    assert!(
        lines.iter().any(|l| l.starts_with("debug test committed")),
        "{lines:?}"
    );
    assert!(lines.iter().all(|l| !l.contains("secret")), "{lines:?}");

    // At `Warn`, only warnings and errors come through.
    let count = Arc::new(Mutex::new(0));
    let counter = Arc::clone(&count);
    let quiet = Logger::new(LogLevel::Warn, move |_| *counter.lock().unwrap() += 1);
    assert!(!quiet.enabled(LogLevel::Info) && quiet.enabled(LogLevel::Error));
    let platform = Arc::new(TestPlatform::new(1_000, 7).with_logger(quiet));
    let mut db = open_with(&platform, Location::Memory);
    db.insert("items", &record(&json!({ "id": "a", "name": "A" })))
        .unwrap();
    assert_eq!(*count.lock().unwrap(), 0);
}

#[test]
fn slow_query_warnings_with_no_handler_go_to_the_logger() {
    let entries = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&entries);
    let logger = Logger::new(LogLevel::Warn, move |entry| {
        sink.lock()
            .unwrap()
            .push(format!("{} {}", entry.level.name(), entry.event));
    });
    let platform = Arc::new(TestPlatform::new(1_000, 8).with_logger(logger));
    let mut db = open_with(&platform, Location::Memory);
    db.set_query_options(cairndb_core::QueryOptions::default().with_development(true));
    let query = Query::parse(r#"{"where": {"name": "Tea"}}"#).unwrap();
    db.find("items", &query).unwrap();
    assert_eq!(*entries.lock().unwrap(), ["warn slowQuery"]);
}

/// Another app's SQLite database in WAL mode, with writes still in its log: the files of a
/// live database copied while it is open.
fn foreign_database_with_a_log(dir: &Path) -> PathBuf {
    let live = dir.join("live.sqlite");
    let conn = rusqlite::Connection::open(&live).unwrap();
    conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
        .unwrap();
    conn.execute_batch("PRAGMA wal_autocheckpoint = 0; CREATE TABLE notes (body TEXT);")
        .unwrap();
    conn.execute("INSERT INTO notes VALUES ('kept')", [])
        .unwrap();
    let copy = dir.join("other-app.sqlite");
    for suffix in ["", "-wal"] {
        std::fs::copy(
            format!("{}{suffix}", live.display()),
            format!("{}{suffix}", copy.display()),
        )
        .unwrap();
    }
    drop(conn);
    copy
}

#[test]
fn a_file_with_unusual_characters_in_its_path_is_checked_as_any_other() {
    let dir = temp_dir("unusual name");
    let shared = Arc::new(TestPlatform::new(1_000, 9));
    let platform = || Box::new(Arc::clone(&shared));
    // A CairnDB database opens again, which reads it as immutable first.
    let path = dir.join("a b#c%d&e=f;g.sqlite");
    for _ in 0..2 {
        let db = Database::open(Location::File(&path), "test", &[v1()], platform()).expect("opens");
        db.close().expect("closes");
    }
    // Another app's database there is refused as one, not as a file that could not be read.
    let foreign = foreign_database_with_a_log(&dir);
    let unusual = dir.join("other app #1.sqlite");
    std::fs::rename(&foreign, &unusual).unwrap();
    std::fs::rename(
        format!("{}-wal", foreign.display()),
        format!("{}-wal", unusual.display()),
    )
    .unwrap();
    let error =
        Database::open(Location::File(&unusual), "test", &[v1()], platform()).expect_err("refused");
    assert!(
        error.to_string().contains("is not a CairnDB database"),
        "{error}"
    );
    // A path a plain open reads as a URI, so it reaches a file the immutable read does not:
    // that file cannot be checked, and is refused, not opened.
    let plain = foreign_database_with_a_log(&temp_dir("as-uri"));
    let as_uri = PathBuf::from(format!("file:{}", plain.display()));
    let log = PathBuf::from(format!("{}-wal", plain.display()));
    let before = (std::fs::read(&plain).unwrap(), std::fs::read(&log).unwrap());
    for refused in [
        Database::open(Location::File(&as_uri), "test", &[v1()], platform()).map(drop),
        Database::delete_database_file(&as_uri, shared.as_ref()),
    ] {
        let error = refused.expect_err("refused");
        assert!(
            error.to_string().contains("could not be checked"),
            "{error}"
        );
    }
    let after = (std::fs::read(&plain).unwrap(), std::fs::read(&log).unwrap());
    assert!(after == before, "the file or its log was changed");
}

#[test]
fn another_apps_database_and_its_log_are_left_as_they_are() {
    let dir = temp_dir("foreign-wal");
    let path = foreign_database_with_a_log(&dir);
    let wal = dir.join("other-app.sqlite-wal");
    let listing = || {
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };
    let files_before = listing();
    let before = (std::fs::read(&path).unwrap(), std::fs::read(&wal).unwrap());
    assert!(!before.1.is_empty(), "the copy has writes in its log");
    let platform = Arc::new(
        TestPlatform::new(1_000, 9)
            .with_file_remover(remove_file)
            .with_file_checker(|file: &Path| Ok(std::fs::symlink_metadata(file).is_ok())),
    );
    assert_eq!(
        kind(Database::open(
            Location::File(&path),
            "test",
            &[v1()],
            Box::new(Arc::clone(&platform)),
        )),
        ErrorKind::InvalidValue
    );
    assert_eq!(
        kind(Database::delete_database_file(&path, platform.as_ref())),
        ErrorKind::InvalidValue
    );
    let after = (std::fs::read(&path).unwrap(), std::fs::read(&wal).unwrap());
    assert!(before == after, "the files were changed");
    assert_eq!(listing(), files_before, "files were added or removed");
    // An empty SQLite file that another app has marked as its own is not taken over either.
    for pragma in ["application_id = 7", "user_version = 3"] {
        let marked = dir.join(format!("marked-{}.sqlite", pragma.len()));
        let conn = rusqlite::Connection::open(&marked).unwrap();
        conn.execute_batch(&format!("PRAGMA {pragma}")).unwrap();
        drop(conn);
        assert_eq!(
            kind(Database::open(
                Location::File(&marked),
                "test",
                &[v1()],
                Box::new(Arc::clone(&platform)),
            )),
            ErrorKind::InvalidValue,
            "{pragma}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
