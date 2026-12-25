//! Storage format upgrades (`spec/storage.md` section 4.6): a database written by the format-1
//! core opens, is upgraded to the current format, and holds the same records.
//!
//! `fixtures/format-1.sqlite` was written by the core at commit `4fcb520` (format 1): device A
//! (the file) inserted `tea`, `mug` and `gone`, deleted `gone`, and exchanged writes with an
//! in-memory device B, so that `price` of `tea` has a conflict (4.0 against 4.5), B subtracted
//! 0.50 from `tea`'s `stock` and added `kitchen` to `mug`'s `tags`. A second session moved the
//! file to version 2 (`name` renamed to `title`, a new `notes` collection) and inserted `n1`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use cairndb_core::{
    Database, Decimal, ErrorKind, Location, LogLevel, Logger, Schema, SyncChange, TestPlatform,
    Value,
};
use serde_json::{Value as JsonValue, json};

fn products(version: u32, title: &str, renamed: bool) -> JsonValue {
    let mut title_field = json!({ "type": "string", "required": true });
    if renamed {
        title_field["renamedFrom"] = json!("name");
    }
    let mut collection = json!({ "primaryKey": "id", "fields": {
        "id": { "type": "string" },
        title: title_field,
        "price": { "type": "number" },
        "qty": { "type": "integer", "default": 1 },
        "data": { "type": "bytes" },
        "tags": { "type": "array", "items": "string", "conflicts": "set" },
        "stock": { "type": "counter", "scale": 2 },
        "address": { "type": "object", "fields": { "city": { "type": "string" } } }
    } });
    if version > 1 {
        collection["indexes"] = json!([["title"]]);
    }
    collection
}

fn schemas() -> Vec<Schema> {
    let v1 = json!({ "version": 1, "collections": { "products": products(1, "name", false) } });
    let v2 = json!({ "version": 2, "collections": {
        "products": products(2, "title", true),
        "notes": { "primaryKey": "id", "fields": { "id": { "type": "string" }, "text": { "type": "string" } } }
    } });
    [v1, v2]
        .iter()
        .map(|s| Schema::from_json(s).unwrap())
        .collect()
}

/// Version 3 adds a local-only collection, which format 2 brings.
fn schemas_with_local() -> Vec<Schema> {
    let mut list = schemas();
    let v3 = json!({ "version": 3, "collections": {
        "products": products(3, "title", false),
        "notes": { "primaryKey": "id", "fields": { "id": { "type": "string" }, "text": { "type": "string" } } },
        "drafts": { "primaryKey": "id", "local": true, "fields": { "id": { "type": "string" }, "text": { "type": "string" } } }
    } });
    list.push(Schema::from_json(&v3).unwrap());
    list
}

fn copy_of_fixture(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "cairndb-format-upgrade-{}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("db.sqlite");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/format-1.sqlite"),
        &path,
    )
    .unwrap();
    path
}

fn meta_format(path: &Path) -> i64 {
    rusqlite::Connection::open(path)
        .unwrap()
        .query_row(
            "SELECT value FROM cairn_meta WHERE name = 'format'",
            [],
            |r| r.get(0),
        )
        .unwrap()
}

#[test]
fn a_format_1_database_is_upgraded_and_keeps_its_records() {
    let path = copy_of_fixture("upgrade");
    assert_eq!(meta_format(&path), 1);
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    let logger = Logger::new(LogLevel::Info, move |entry| {
        sink.lock().unwrap().push(entry.event);
    });
    let platform = Arc::new(TestPlatform::new(10_000, 9).with_logger(logger));
    let open = |schemas: &[Schema]| {
        Database::open(
            Location::File(&path),
            "fixture",
            schemas,
            Box::new(Arc::clone(&platform)),
        )
        .unwrap()
    };
    let mut db = open(&schemas());
    assert!(events.lock().unwrap().contains(&"formatUpgraded"));
    assert_eq!(db.schema_version(), 2);
    db.check_derived_tables().unwrap();

    let tea = db.get("products", "tea").unwrap().unwrap();
    assert_eq!(tea.values["title"], Value::from("Green tea"));
    assert_eq!(
        tea.values["stock"],
        Value::Decimal(Decimal::new(1200, 2).unwrap())
    );
    assert_eq!(
        tea.values["tags"],
        Value::Array(vec![Value::from("drink"), Value::from("hot")])
    );
    assert_eq!(
        tea.values["address"],
        Value::Object(BTreeMap::from([("city".to_owned(), Value::from("Leeds"))]))
    );
    let price = &tea.conflicts.as_ref().unwrap().fields["price"];
    let versions: Vec<_> = price.versions.iter().map(|v| v.value.clone()).collect();
    assert_eq!(versions, [Value::Number(4.0), Value::Number(4.5)]);
    let mug = db.get("products", "mug").unwrap().unwrap();
    assert_eq!(mug.values["data"], Value::Bytes(vec![0, 1, 2, 255]));
    assert_eq!(
        mug.values["tags"],
        Value::Array(vec![Value::from("kitchen")])
    );
    assert!(db.get("products", "gone").unwrap().is_none());
    assert_eq!(
        db.get("notes", "n1").unwrap().unwrap().values["text"],
        Value::from("hello")
    );
    // The fixture's two devices, and none of this machine's yet: the file was copied here.
    let vector = db.version_vector().unwrap();
    assert_eq!(vector.len(), 2);
    assert!(!vector.contains_key(&db.device_id()));
    let entries = db.entries_since(&BTreeMap::new()).unwrap();

    // Writes go on, and a local-only collection can be added.
    db.update(
        "products",
        "tea",
        &BTreeMap::from([("price".to_owned(), Value::Number(5.0))]),
    )
    .unwrap();
    db.migrate(&schemas_with_local()).unwrap();
    db.insert(
        "drafts",
        &BTreeMap::from([
            ("id".to_owned(), Value::from("d1")),
            ("text".to_owned(), Value::from("unsent")),
        ]),
    )
    .unwrap();
    assert_eq!(
        db.entries_since(&BTreeMap::new()).unwrap().len(),
        entries.len() + 1
    );
    db.check_derived_tables().unwrap();
    db.close().unwrap();
    assert_eq!(meta_format(&path), 2);

    // Opening again does not upgrade again.
    events.lock().unwrap().clear();
    let db = open(&schemas_with_local());
    assert!(!events.lock().unwrap().contains(&"formatUpgraded"));
    assert!(db.get("drafts", "d1").unwrap().is_some());
    db.check_derived_tables().unwrap();
}

#[test]
fn a_newer_format_is_refused_untouched() {
    let path = copy_of_fixture("newer");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute("UPDATE cairn_meta SET value = 3 WHERE name = 'format'", [])
        .unwrap();
    let before = std::fs::read(&path).unwrap();
    let result = Database::open(
        Location::File(&path),
        "fixture",
        &schemas(),
        Box::new(TestPlatform::new(10_000, 9)),
    );
    assert_eq!(result.unwrap_err().kind(), ErrorKind::FormatTooNew);
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn a_failed_upgrade_leaves_format_1() {
    let path = copy_of_fixture("failed");
    // A trigger makes the step's second statement fail, after its first added the column.
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER no_new_devices BEFORE INSERT ON cairn_devices
             BEGIN SELECT RAISE(ABORT, 'no new devices'); END",
        )
        .unwrap();
    let result = Database::open(
        Location::File(&path),
        "fixture",
        &schemas(),
        Box::new(TestPlatform::new(10_000, 9)),
    );
    let error = result.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Storage);
    assert!(error.message().contains("no new devices"), "{error}");
    assert_eq!(meta_format(&path), 1);
    let columns: i64 = rusqlite::Connection::open(&path)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM pragma_table_info('cairn_devices') WHERE name = 'local'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(columns, 0, "the added column was rolled back");
}

/// The tables and indexes of a database file, with their columns, as SQLite reports them.
fn layout(path: &Path) -> Vec<(String, Vec<String>)> {
    let conn = rusqlite::Connection::open(path).unwrap();
    let mut statement = conn
        .prepare(
            "SELECT name FROM sqlite_master WHERE name LIKE 'cairn_%' AND type IN ('table', 'index')
             ORDER BY name",
        )
        .unwrap();
    let names: Vec<String> = statement
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    names
        .into_iter()
        .map(|name| {
            let mut columns = conn
                .prepare("SELECT name, type, \"notnull\", pk FROM pragma_table_xinfo(?1)")
                .unwrap();
            let columns: Vec<String> = columns
                .query_map([&name], |r| {
                    Ok(format!(
                        "{} {} {} {}",
                        r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?
                    ))
                })
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            (name, columns)
        })
        .collect()
}

#[test]
fn an_upgraded_database_has_the_tables_of_a_new_one_and_translates_old_writes() {
    let path = copy_of_fixture("tables");
    let platform = Arc::new(TestPlatform::new(10_000, 9));
    // Version 3 copies each note's text into a new field with a migration step.
    let mut list = schemas();
    let v3 = json!({ "version": 3, "collections": {
        "products": products(3, "title", false),
        "notes": { "primaryKey": "id", "fields": {
            "id": { "type": "string" }, "text": { "type": "string" }, "loud": { "type": "string" }
        }, "migrate": [ { "from": ["text"], "set": { "loud": { "upper": "text" } } } ] }
    } });
    list.push(Schema::from_json(&v3).unwrap());
    let db = Database::open(
        Location::File(&path),
        "fixture",
        &list,
        Box::new(Arc::clone(&platform)),
    )
    .unwrap();
    assert_eq!(
        db.get("notes", "n1").unwrap().unwrap().values["loud"],
        Value::from("HELLO")
    );
    db.check_derived_tables().unwrap();
    db.close().unwrap();

    let fresh = std::env::temp_dir().join(format!(
        "cairndb-format-upgrade-{}-fresh.sqlite",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&fresh);
    Database::open(
        Location::File(&fresh),
        "fresh",
        &list,
        Box::new(TestPlatform::new(10_000, 9)),
    )
    .unwrap()
    .close()
    .unwrap();
    assert_eq!(layout(&path), layout(&fresh));
    // Computed versions of migration steps fit in the upgraded cairn_conflicts.
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "INSERT INTO cairn_conflicts (collection, key, field, role, dev, number, value)
             VALUES (1, 'x', 1, 4, 1, 1, x'f6')",
            [],
        )
        .unwrap();
    let _ = std::fs::remove_file(&fresh);
}

#[test]
fn a_format_2_file_with_the_first_indexes_gets_todays_on_open() {
    let path = std::env::temp_dir().join(format!(
        "cairndb-format-upgrade-{}-no-index.sqlite",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let platform = Arc::new(TestPlatform::new(10_000, 9));
    let open = || {
        Database::open(
            Location::File(&path),
            "early",
            &schemas(),
            Box::new(Arc::clone(&platform)),
        )
        .unwrap()
    };
    let mut db = open();
    db.insert(
        "notes",
        &BTreeMap::from([
            ("id".to_owned(), Value::from("n1")),
            ("text".to_owned(), Value::from("hello")),
        ]),
    )
    .unwrap();
    db.close().unwrap();
    let indexes = || -> Vec<String> {
        rusqlite::Connection::open(&path)
            .unwrap()
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'index'
                 AND tbl_name = 'cairn_writes' AND sql IS NOT NULL ORDER BY name",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    let today = ["cairn_writes_deletes", "cairn_writes_record"];
    assert_eq!(indexes(), today, "a new file");
    // Files as the format 2 cores before the first release made them.
    for before in [
        "DROP INDEX cairn_writes_deletes;",
        "CREATE INDEX cairn_writes_txn ON cairn_writes (txn, number);",
    ] {
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(before)
            .unwrap();
        assert_ne!(indexes(), today);
        let db = open();
        assert_eq!(db.entries_since(&BTreeMap::new()).unwrap().len(), 1);
        db.check_derived_tables().unwrap();
        db.close().unwrap();
        assert_eq!(meta_format(&path), 2);
        assert_eq!(indexes(), today, "after {before}");
    }
    let _ = std::fs::remove_file(&path);
}

/// A format 2 file whose sync tables a build before the first release made: a snapshot's row
/// had one more column, which nothing fills any more. It goes when the file is opened, and the
/// rows and later ones stay readable.
#[test]
fn a_column_of_an_earlier_snapshot_table_goes() {
    let path = copy_of_fixture("snapshot-column");
    let open = |seed| {
        Database::open(
            Location::File(&path),
            "fixture",
            &schemas(),
            Box::new(TestPlatform::new(10_000, seed)),
        )
        .unwrap()
    };
    open(9).close().unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "DROP TABLE cairn_snapshots;
         CREATE TABLE cairn_snapshots (
           id      BLOB PRIMARY KEY,
           header  BLOB NOT NULL,
           counted INTEGER NOT NULL
         ) STRICT, WITHOUT ROWID;
         INSERT INTO cairn_snapshots VALUES (zeroblob(16), x'01', 3);
         ALTER TABLE cairn_devices DROP COLUMN brought;
         ALTER TABLE cairn_devices DROP COLUMN dropped;
         ALTER TABLE cairn_devices DROP COLUMN moved;",
    )
    .unwrap();
    conn.close().unwrap();
    let mut db = open(11);
    assert_eq!(db.read_sync().unwrap().snapshots, [vec![1]]);
    let headers = [([1; 16], vec![2]), ([2; 16], vec![3])];
    db.write_sync(&[SyncChange::Snapshots(&headers)]).unwrap();
    assert_eq!(db.read_sync().unwrap().snapshots.len(), 2);
    db.close().unwrap();
}
