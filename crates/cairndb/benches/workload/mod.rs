//! What the benchmarks share: the schemas and records they write, temporary folders, databases
//! on disk and in memory, and a plain SQLite table that holds the same values.

#![allow(dead_code, reason = "each benchmark uses part of this module")]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use cairndb::TestPlatform;
use cairndb::{Database, Location, Schema, SystemPlatform, Value};
use rusqlite::{Connection, params};
use serde_json::{Value as JsonValue, json};

/// How many categories the records are spread over: a category holds 1 in 100 records.
pub const CATEGORIES: usize = 100;

/// Records written per transaction when a benchmark fills a database.
pub const FILL_BATCH: usize = 1_000;

/// A folder in the system's temporary folder, removed when dropped.
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "cairndb-bench-{}-{tag}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("creates a temporary folder");
        Self { path }
    }

    pub fn file(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn schema(json: &JsonValue) -> Schema {
    Schema::from_json(json).unwrap_or_else(|e| panic!("schema refused: {e}"))
}

fn items_collection(history: &str) -> JsonValue {
    json!({
        "primaryKey": "id",
        "history": history,
        "fields": {
            "id": { "type": "string" },
            "name": { "type": "string" },
            "category": { "type": "string" },
            "price": { "type": "number" },
            "stock": { "type": "integer" }
        },
        "indexes": [["category", "price"], ["price"]]
    })
}

/// Version 1 of the `items` collection, with the history setting `history` (`"forever"`,
/// `"off"`, ...).
pub fn items_v1(history: &str) -> Schema {
    schema(&json!({ "version": 1, "collections": { "items": items_collection(history) } }))
}

/// Version 2: version 1 and a new field with a default, which makes the move compute every
/// record again (`spec/storage.md` section 10).
pub fn items_v2_with_default() -> Schema {
    let mut collection = items_collection("forever");
    collection["fields"]["note"] = json!({ "type": "string", "default": "none" });
    schema(&json!({ "version": 2, "collections": { "items": collection } }))
}

/// The key of record `i`.
pub fn key(i: usize) -> String {
    format!("item{i:07}")
}

/// A price for record `i`, spread over 0.00 to 99.99 in an order unlike the keys'.
pub fn price(i: usize) -> f64 {
    let cents = u32::try_from((i * 7_919) % 10_000).expect("below 10,000");
    f64::from(cents) / 100.0
}

/// The category of record `i`.
pub fn category(i: usize) -> String {
    format!("c{}", i % CATEGORIES)
}

fn stock(i: usize) -> i64 {
    i64::try_from(i % 50).expect("below 50")
}

/// Record `i` of the `items` collection.
pub fn item(i: usize) -> BTreeMap<String, Value> {
    BTreeMap::from([
        ("id".to_owned(), Value::from(key(i).as_str())),
        ("name".to_owned(), Value::from(format!("Item {i}").as_str())),
        ("category".to_owned(), Value::from(category(i).as_str())),
        ("price".to_owned(), Value::Number(price(i))),
        ("stock".to_owned(), Value::Integer(stock(i))),
    ])
}

/// An update that sets `price`.
pub fn price_update(price: f64) -> BTreeMap<String, Value> {
    BTreeMap::from([("price".to_owned(), Value::Number(price))])
}

/// A database in a file of `dir`, on the platform apps use on this system: it keeps its
/// write-number record in a small file, written and synced on every commit.
pub fn open_file(dir: &TempDir, schemas: &[Schema]) -> Database {
    let platform = SystemPlatform::new(dir.file("platform")).expect("a platform");
    Database::open(
        Location::File(&dir.file("bench.cairn")),
        "bench",
        schemas,
        Box::new(platform),
    )
    .expect("opens")
}

/// A database in a file of `dir`, on the test platform: no write-number file. It shows what
/// the core costs without the platform's own disk writes.
pub fn open_file_test_platform(dir: &TempDir, schemas: &[Schema]) -> Database {
    Database::open(
        Location::File(&dir.file("bench.cairn")),
        "bench",
        schemas,
        Box::new(TestPlatform::new(1_000, 1)),
    )
    .expect("opens")
}

/// A database in memory on the test platform, as device `device`: the cost of the core's own
/// work, without the disk.
pub fn open_memory(device: u8, schemas: &[Schema]) -> Database {
    let platform = TestPlatform::new(1_000, u64::from(device)).with_device_byte(device);
    Database::open(Location::Memory, "bench", schemas, Box::new(platform)).expect("opens")
}

/// Inserts records `from..to` into `items`, [`FILL_BATCH`] per transaction.
pub fn fill(db: &mut Database, from: usize, to: usize) {
    let mut start = from;
    while start < to {
        let end = (start + FILL_BATCH).min(to);
        let records: Vec<_> = (start..end).map(item).collect();
        for result in db.bulk_insert("items", &records).expect("inserts") {
            result.expect("each record is inserted");
        }
        start = end;
    }
}

/// A plain SQLite database in `path` with the settings CairnDB uses (exclusive locking, WAL)
/// and an `items` table shaped like CairnDB's record table, with the same two indexes.
pub fn plain_open(path: &Path) -> Connection {
    let conn = Connection::open(path).expect("opens");
    conn.query_row("PRAGMA locking_mode = EXCLUSIVE", [], |_| Ok(()))
        .expect("locking mode");
    conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
        .expect("journal mode");
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS items (
           key TEXT PRIMARY KEY, name TEXT, category TEXT, price REAL, stock INTEGER
         ) STRICT, WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS items_category_price ON items (category, price, key);
         CREATE INDEX IF NOT EXISTS items_price ON items (price, key);",
    )
    .expect("creates the table");
    conn
}

/// Inserts record `i` into the plain table.
pub fn plain_insert(conn: &Connection, i: usize) {
    conn.prepare_cached(
        "INSERT INTO items (key, name, category, price, stock) VALUES (?1, ?2, ?3, ?4, ?5)",
    )
    .expect("prepares")
    .execute(params![
        key(i),
        format!("Item {i}"),
        category(i),
        price(i),
        stock(i)
    ])
    .expect("inserts");
}

/// Inserts records `from..to` into the plain table, [`FILL_BATCH`] per transaction.
pub fn plain_fill(conn: &mut Connection, from: usize, to: usize) {
    let mut start = from;
    while start < to {
        let end = (start + FILL_BATCH).min(to);
        let tx = conn.transaction().expect("begins");
        for i in start..end {
            plain_insert(&tx, i);
        }
        tx.commit().expect("commits");
        start = end;
    }
}

/// A row of the plain table, read whole as a query result would be.
pub type PlainRow = (String, String, String, f64, i64);

/// Runs a query on the plain table and reads every row.
pub fn plain_rows(conn: &Connection, sql: &str, args: &[&dyn rusqlite::ToSql]) -> Vec<PlainRow> {
    conn.prepare_cached(sql)
        .expect("prepares")
        .query_map(args, |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .expect("runs")
        .collect::<rusqlite::Result<Vec<_>>>()
        .expect("reads")
}
