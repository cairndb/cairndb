//! Tests: every write path on a full storage (`spec/storage.md` section 4.8).
//!
//! Each write path runs with SQLite allowed a few more pages than the database has (its
//! `max_page_count`), from none to enough. This fails the writes of a statement; a full disk
//! during a COMMIT or a WAL write is not reached this way (the JavaScript package's Node tests
//! fail the file system's writes instead). Each time it fails, it fails with `storageFull` and
//! leaves every table as it was, and the device's id, `held` and clock as they were; with room
//! again, the same write works. The same holds when the platform's storage, which keeps the
//! write-number record, is full.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rusqlite::types::Value as SqlValue;

use crate::error::{Error, ErrorKind, Result};
use crate::platform::{DeviceId, Platform};
use crate::{Database, Location, Schema, TestPlatform, Value};

/// A test platform whose write-number record can be made to fail as a full disk.
#[derive(Debug)]
struct FullPlatform {
    inner: TestPlatform,
    full: AtomicBool,
}

impl FullPlatform {
    fn check(&self) -> Result<()> {
        if self.full.load(Ordering::SeqCst) {
            Err(Error::new(
                ErrorKind::StorageFull,
                "the platform's storage is full",
            ))
        } else {
            Ok(())
        }
    }
}

impl Platform for FullPlatform {
    fn now(&self) -> i64 {
        self.inner.now()
    }

    fn fill_random(&self, bytes: &mut [u8]) -> Result<()> {
        self.inner.fill_random(bytes)
    }

    fn load_write_number(&self, device: &DeviceId) -> Result<Option<u64>> {
        self.inner.load_write_number(device)
    }

    fn store_write_number(&self, device: &DeviceId, number: u64) -> Result<()> {
        self.check()?;
        self.inner.store_write_number(device, number)
    }

    fn compare_and_set_write_number(
        &self,
        device: &DeviceId,
        expected: u64,
        number: u64,
    ) -> Result<bool> {
        self.check()?;
        self.inner
            .compare_and_set_write_number(device, expected, number)
    }

    fn create_write_number(&self, device: &DeviceId, number: u64) -> Result<bool> {
        self.check()?;
        self.inner.create_write_number(device, number)
    }

    fn remove_file(&self, path: &std::path::Path) -> Result<()> {
        self.inner.remove_file(path)
    }

    fn file_exists(&self, path: &std::path::Path) -> Result<bool> {
        self.inner.file_exists(path)
    }
}

fn schema(version: u32) -> Schema {
    let mut json = serde_json::json!({ "version": version, "collections": { "items": {
        "primaryKey": "id",
        "onDelete": "keepBoth",
        "history": "forever",
        "indexes": [["name"]],
        "fields": {
            "id": { "type": "string" },
            "name": { "type": "string" },
            "text": { "type": "string" },
            "stock": { "type": "counter" },
            "tags": { "type": "array", "items": "string", "conflicts": "set" }
        }
    } } });
    if version == 2 {
        json["collections"]["items"]["fields"]["upper"] = serde_json::json!({ "type": "string" });
        json["collections"]["items"]["migrate"] =
            serde_json::json!([{ "from": ["name"], "set": { "upper": { "upper": "name" } } }]);
    }
    Schema::from_json(&json).unwrap()
}

fn record(id: &str, name: &str, text_len: usize) -> BTreeMap<String, Value> {
    BTreeMap::from([
        ("id".to_owned(), Value::from(id)),
        ("name".to_owned(), Value::from(name)),
        ("text".to_owned(), Value::from("x".repeat(text_len))),
    ])
}

/// An update of a record's name and text.
fn changes(name: &str, text_len: usize) -> BTreeMap<String, Value> {
    BTreeMap::from([
        ("name".to_owned(), Value::from(name)),
        ("text".to_owned(), Value::from("x".repeat(text_len))),
    ])
}

fn open(platform: Arc<FullPlatform>) -> Database {
    Database::open(Location::Memory, "full", &[schema(1)], Box::new(platform)).unwrap()
}

fn platform(seed: u64) -> Arc<FullPlatform> {
    Arc::new(FullPlatform {
        inner: TestPlatform::new(1_000, seed),
        full: AtomicBool::new(false),
    })
}

/// Device A with records, a field conflict, a delete conflict and history; and entries of
/// device B that A has not taken in, with conflicts of their own.
fn setup() -> (Database, Arc<FullPlatform>, Vec<crate::Entry>) {
    let pa = platform(1);
    let mut a = open(Arc::clone(&pa));
    let mut b = open(platform(2));
    for i in 0..20 {
        a.insert("items", &record(&format!("k{i}"), "a", 100))
            .unwrap();
    }
    a.add("items", "k0", "stock", &Value::Integer(3)).unwrap();
    a.set_add("items", "k0", "tags", &Value::from("t")).unwrap();
    let entries = a.entries_since(&b.version_vector().unwrap()).unwrap();
    b.apply(&entries).unwrap();
    a.update("items", "k1", &changes("from a", 10)).unwrap();
    b.update("items", "k1", &changes("from b", 10)).unwrap();
    a.update("items", "k2", &changes("edit", 10)).unwrap();
    b.delete("items", "k2").unwrap();
    let entries = b.entries_since(&a.version_vector().unwrap()).unwrap();
    a.apply(&entries).unwrap();
    assert!(a.get("items", "k1").unwrap().unwrap().in_conflict);
    for i in 0..30 {
        b.insert("items", &record(&format!("b{i}"), "b", 300))
            .unwrap();
    }
    b.update("items", "k3", &changes("from b", 500)).unwrap();
    a.update("items", "k3", &changes("from a", 500)).unwrap();
    let later = b.entries_since(&a.version_vector().unwrap()).unwrap();
    (a, pa, later)
}

/// Every row of every table, to compare the database before and after.
fn dump(db: &Database) -> Vec<(String, Vec<String>)> {
    let tables: Vec<String> = db
        .conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    tables
        .into_iter()
        .map(|table| {
            let mut statement = db
                .conn
                .prepare(&format!("SELECT * FROM \"{table}\""))
                .unwrap();
            let columns = statement.column_count();
            let mut rows: Vec<String> = statement
                .query_map([], |r| {
                    (0..columns)
                        .map(|i| r.get::<_, SqlValue>(i))
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .unwrap()
                .map(|row| format!("{:?}", row.unwrap()))
                .collect();
            rows.sort();
            (table, rows)
        })
        .collect()
}

/// What the database holds in memory besides its tables.
fn memory(db: &Database) -> (DeviceId, u64, (i64, i64), u64, u32) {
    (db.device, db.held, db.clock, db.local.held, db.version)
}

fn pages(db: &Database) -> i64 {
    db.conn
        .query_row("PRAGMA page_count", [], |r| r.get(0))
        .unwrap()
}

fn set_room(db: &Database, pages: i64) {
    db.conn
        .pragma_update(None, "max_page_count", pages)
        .unwrap();
}

/// A write path: what it does, and whether a failure may keep part of it (`apply` keeps the
/// entries before the one that failed; a move keeps its finished batches as pending).
struct WritePath {
    name: &'static str,
    keeps_part: bool,
    run: fn(&mut Database, &[crate::Entry]) -> Result<()>,
}

fn write_paths() -> Vec<WritePath> {
    fn path(
        name: &'static str,
        keeps_part: bool,
        run: fn(&mut Database, &[crate::Entry]) -> Result<()>,
    ) -> WritePath {
        WritePath {
            name,
            keeps_part,
            run,
        }
    }
    vec![
        path("insert", false, |db, _| {
            db.insert("items", &record("new", "n", 20_000)).map(|_| ())
        }),
        path("update", false, |db, _| {
            db.update("items", "k4", &changes("changed", 20_000))
        }),
        path("delete", false, |db, _| db.delete("items", "k5")),
        path("add", false, |db, _| {
            db.add("items", "k0", "stock", &Value::Integer(2))
        }),
        path("set add", false, |db, _| {
            db.set_add("items", "k0", "tags", &Value::from("u".repeat(5_000)))
        }),
        path("set remove", false, |db, _| {
            db.set_remove("items", "k0", "tags", &Value::from("t"))
        }),
        path("transaction", false, |db, _| {
            db.write(|tx| {
                for i in 0..20 {
                    tx.insert("items", &record(&format!("t{i}"), "t", 2_000))?;
                }
                tx.delete("items", "k6")
            })
        }),
        path("bulk insert", false, |db, _| {
            let records: Vec<_> = (0..40)
                .map(|i| record(&format!("bulk{i}"), "b", 1_000))
                .collect();
            db.bulk_insert("items", &records).map(|_| ())
        }),
        path("import", false, |db, _| {
            let mut source = open(platform(3));
            for i in 0..40 {
                source.insert("items", &record(&format!("imp{i}"), "i", 1_000))?;
            }
            let mut export = Vec::new();
            source.export(None, &mut export)?;
            db.import(&mut export.as_slice()).map(|_| ())
        }),
        path("resolve", false, |db, _| {
            db.resolve("items", "k1", "name", &Value::from("chosen"))
        }),
        path("resolve delete", false, |db, _| {
            db.resolve_delete("items", "k2", true)
        }),
        path("restore", false, |db, _| {
            let history = db.history("items", "k4")?;
            let first = history.first().expect("history").write;
            db.restore("items", "k4", "name", first)
        }),
        path("apply", true, |db, entries| db.apply(entries).map(|_| ())),
        path("register rule", false, |db, _| {
            db.register_rule("test.any", |_| Ok(Value::Null))
        }),
        path("move to a new version", true, |db, _| {
            db.migrate(&[schema(1), schema(2)])
        }),
    ]
}

/// Runs `path` with room for `extra` more pages; returns whether it succeeded.
fn try_with_room(path: &WritePath, extra: i64) -> bool {
    let (mut db, _platform, entries) = setup();
    let before = dump(&db);
    let in_memory = memory(&db);
    set_room(&db, pages(&db) + extra);
    match (path.run)(&mut db, &entries) {
        Ok(()) => {
            db.check_derived_tables()
                .unwrap_or_else(|e| panic!("{} with {extra} pages: {e}", path.name));
            true
        }
        Err(error) => {
            let what = format!("{} with {extra} pages", path.name);
            assert_eq!(error.kind(), ErrorKind::StorageFull, "{what}: {error}");
            assert!(
                db.conn.is_autocommit(),
                "{what}: a transaction is left open"
            );
            if !path.keeps_part {
                assert!(dump(&db) == before, "{what}: the tables changed");
                assert_eq!(memory(&db), in_memory, "{what}: the device's state changed");
            }
            db.check_derived_tables()
                .unwrap_or_else(|e| panic!("{what}: {e}"));
            // With room again, the same write works, under the same device id.
            set_room(&db, 1_000_000);
            (path.run)(&mut db, &entries).unwrap_or_else(|e| panic!("{what}, then room: {e}"));
            db.check_derived_tables()
                .unwrap_or_else(|e| panic!("{what}, then room: {e}"));
            assert_eq!(
                db.device, in_memory.0,
                "{what}: the device moved to a new id"
            );
            false
        }
    }
}

#[test]
fn every_write_path_fails_cleanly_on_a_full_storage_and_works_with_room() {
    for path in write_paths() {
        // Every page count at first, where the write fails at its start; then every fourth, to
        // keep the test short.
        let mut extra = 0;
        while !try_with_room(&path, extra) {
            extra += if extra < 8 { 1 } else { 4 };
            assert!(extra < 200, "{} never fits", path.name);
        }
    }
}

#[test]
fn every_write_path_fails_cleanly_when_the_platform_storage_is_full() {
    for path in write_paths() {
        let (mut db, platform, entries) = setup();
        let before = dump(&db);
        let in_memory = memory(&db);
        platform.full.store(true, Ordering::SeqCst);
        // Only the paths that record no write number of this device (taking in another
        // device's entries, registering a rule, a move) work without the platform's storage.
        let needs_record = !matches!(
            path.name,
            "apply" | "register rule" | "move to a new version"
        );
        match (path.run)(&mut db, &entries) {
            Ok(()) => assert!(
                !needs_record,
                "{} wrote without its write number",
                path.name
            ),
            Err(error) => {
                assert_eq!(
                    error.kind(),
                    ErrorKind::StorageFull,
                    "{}: {error}",
                    path.name
                );
                assert!(dump(&db) == before, "{}: the tables changed", path.name);
                assert_eq!(
                    memory(&db),
                    in_memory,
                    "{}: the device's state changed",
                    path.name
                );
                platform.full.store(false, Ordering::SeqCst);
                (path.run)(&mut db, &entries)
                    .unwrap_or_else(|e| panic!("{}, then room: {e}", path.name));
                assert_eq!(db.device, in_memory.0, "{}: a new device id", path.name);
            }
        }
        platform.full.store(false, Ordering::SeqCst);
        db.check_derived_tables()
            .unwrap_or_else(|e| panic!("{}: {e}", path.name));
    }
}
