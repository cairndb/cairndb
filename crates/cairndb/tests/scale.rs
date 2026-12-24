//! Scale test: 1,000,000 records in a database file and 100,000 changes on one set of 1,000 of
//! them, then the time to open the database, to query it with and without an index, to export
//! and import it, and the memory the process used. It checks that each step works at this size
//! and prints what it measured; `crates/cairndb/benches/README.md` holds the numbers.
//!
//! Ignored in normal test runs (it takes several minutes). Run it with `scripts/scale.sh`, or
//! `cargo test --release -p cairndb --test scale -- --ignored --nocapture`.
//! `CAIRNDB_SCALE_RECORDS` and `CAIRNDB_SCALE_CHANGES` change the sizes.

use std::collections::BTreeMap;
use std::io::{BufReader, BufWriter};
use std::path::Path;
use std::time::{Duration, Instant};

use cairndb::serde_json::json;
use cairndb::{Database, Location, Query, Schema, SystemPlatform, Value};

/// How many records each transaction of the setup writes.
const BATCH: u64 = 10_000;
/// The set of records the changes go to.
const CHANGED: u64 = 1_000;
/// How many changes each transaction of the setup writes.
const CHANGES_PER_TRANSACTION: u64 = 100;

fn schema() -> Schema {
    Schema::from_json(&json!({ "version": 1, "collections": { "items": {
        "primaryKey": "id",
        "fields": {
            "id": { "type": "string" },
            "name": { "type": "string" },
            "category": { "type": "integer" },
            "price": { "type": "number" },
            "note": { "type": "string" },
            "stock": { "type": "counter" }
        },
        "indexes": [["category", "price"]]
    } } }))
    .expect("the schema is valid")
}

fn open(path: &Path, devices: &Path) -> Database {
    Database::open(
        Location::File(path),
        "scale",
        &[schema()],
        Box::new(SystemPlatform::new(devices).expect("a folder")),
    )
    .expect("opens")
}

fn record(i: u64) -> BTreeMap<String, Value> {
    BTreeMap::from([
        ("id".to_owned(), Value::from(format!("r{i:07}"))),
        ("name".to_owned(), Value::from(format!("item {i}"))),
        (
            "category".to_owned(),
            Value::Integer(i64::try_from(i % 1_000).expect("small")),
        ),
        (
            "price".to_owned(),
            Value::Number(f64::from(u32::try_from(i % 10_000).expect("small")) / 100.0),
        ),
        (
            "note".to_owned(),
            Value::from(format!("note {}", i % 5_000)),
        ),
    ])
}

fn query(text: &str) -> Query {
    Query::parse(text).expect("a query")
}

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Runs `f` and prints how long it took.
fn timed<T>(what: &str, f: impl FnOnce() -> T) -> (T, Duration) {
    let start = Instant::now();
    let out = f();
    let took = start.elapsed();
    println!("{what}: {took:.2?}");
    (out, took)
}

/// The median time of `runs` runs of `f`, printed.
fn median(what: &str, runs: usize, mut f: impl FnMut()) {
    let mut times: Vec<Duration> = (0..runs)
        .map(|_| {
            let start = Instant::now();
            f();
            start.elapsed()
        })
        .collect();
    times.sort();
    println!("{what}: {:.2?} (median of {runs})", times[runs / 2]);
}

#[allow(clippy::cast_precision_loss, reason = "a size printed to one decimal")]
fn to_megabytes(bytes: u64) -> f64 {
    bytes as f64 / 1_000_000.0
}

fn megabytes(path: &Path) -> f64 {
    let size = |p: &Path| std::fs::metadata(p).map_or(0, |m| m.len());
    let wal = path.with_file_name(format!(
        "{}-wal",
        path.file_name().expect("a file").to_string_lossy()
    ));
    to_megabytes(size(path) + size(&wal))
}

/// The most memory the process has used, in megabytes, where the system says.
fn peak_memory() -> Option<f64> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let line = status.lines().find(|l| l.starts_with("VmHWM:"))?;
        let kb: f64 = line.split_whitespace().nth(1)?.parse().ok()?;
        Some(kb / 1_000.0)
    }
    #[cfg(windows)]
    {
        let out = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!("(Get-Process -Id {}).PeakWorkingSet64", std::process::id()),
            ])
            .output()
            .ok()?;
        let bytes: f64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
        Some(bytes / 1_000_000.0)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        None
    }
}

/// Times queries with and without an index.
fn queries(db: &Database, records: u64) {
    let by_index = query(r#"{"where": {"category": 7}, "sort": [{"price": "asc"}], "limit": 20}"#);
    let no_index = query(r#"{"where": {"note": "note 7"}, "limit": 20}"#);
    let count_by_index = query(r#"{"where": {"category": 7}}"#);
    let count_no_index = query(r#"{"where": {"note": "note 7"}}"#);
    assert_eq!(
        db.find("items", &by_index).expect("finds").records.len(),
        20
    );
    assert_eq!(
        db.count("items", &count_by_index).expect("counts"),
        records / 1_000
    );
    median("find 20 of a category, by index", 21, || {
        db.find("items", &by_index).expect("finds");
    });
    median("count a category, by index", 21, || {
        db.count("items", &count_by_index).expect("counts");
    });
    median("find 20 by a field with no index", 5, || {
        db.find("items", &no_index).expect("finds");
    });
    median("count by a field with no index", 5, || {
        db.count("items", &count_no_index).expect("counts");
    });
}

#[test]
#[ignore = "takes minutes: run with scripts/scale.sh"]
fn a_million_records() {
    let records = setting("CAIRNDB_SCALE_RECORDS", 1_000_000);
    let changes = setting("CAIRNDB_SCALE_CHANGES", 100_000);
    let dir = std::env::temp_dir().join(format!("cairndb-scale-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a folder");
    let (path, devices) = (dir.join("scale.sqlite"), dir.join("devices"));

    let mut db = open(&path, &devices);
    timed(
        &format!("insert {records} records, {BATCH} per transaction"),
        || {
            for start in (0..records).step_by(usize::try_from(BATCH).expect("small")) {
                let batch: Vec<_> = (start..(start + BATCH).min(records)).map(record).collect();
                db.write(|tx| tx.bulk_insert("items", &batch).map(|_| ()))
                    .expect("inserts");
            }
        },
    );
    timed(
        &format!(
            "{changes} changes on {CHANGED} records, {CHANGES_PER_TRANSACTION} per transaction"
        ),
        || {
            for start in
                (0..changes).step_by(usize::try_from(CHANGES_PER_TRANSACTION).expect("small"))
            {
                db.write(|tx| {
                    for change in start..(start + CHANGES_PER_TRANSACTION).min(changes) {
                        let key = format!("r{:07}", change % CHANGED);
                        if change % 2 == 0 {
                            let values = BTreeMap::from([(
                                "note".to_owned(),
                                Value::from(format!("changed {change}")),
                            )]);
                            tx.update("items", &key, &values)?;
                        } else {
                            tx.add("items", &key, "stock", &Value::Integer(1))?;
                        }
                    }
                    Ok(())
                })
                .expect("changes");
            }
        },
    );
    median(
        "one more change on a record of the set, in its own transaction",
        21,
        || {
            let values = BTreeMap::from([("note".to_owned(), Value::from("one more"))]);
            db.update("items", "r0000001", &values).expect("changes");
        },
    );
    db.close().expect("closes");
    println!("size on disk: {:.1} MB", megabytes(&path));

    let (db, _) = timed("open", || open(&path, &devices));
    queries(&db, records);
    let one = db.get("items", "r0000001").expect("reads").expect("exists");
    assert_eq!(one.values["note"], Value::from("one more"));

    let export = dir.join("export.jsonl");
    let (exported, _) = timed("export", || {
        let mut out = BufWriter::new(std::fs::File::create(&export).expect("a file"));
        db.export(None, &mut out).expect("exports").records
    });
    assert_eq!(exported, records);
    println!(
        "export size: {:.1} MB",
        to_megabytes(std::fs::metadata(&export).expect("exists").len())
    );
    db.close().expect("closes");

    let imported_path = dir.join("imported.sqlite");
    let mut imported = open(&imported_path, &devices);
    let (report, _) = timed("import", || {
        let mut input = BufReader::new(std::fs::File::open(&export).expect("exists"));
        imported.import(&mut input).expect("imports")
    });
    assert_eq!(report.records, records);
    assert_eq!(
        imported.count("items", &query("{}")).expect("counts"),
        records
    );
    imported.close().expect("closes");
    println!("imported size on disk: {:.1} MB", megabytes(&imported_path));

    match peak_memory() {
        Some(mb) => println!("peak memory of the process: {mb:.0} MB"),
        None => println!("peak memory of the process: not known on this system"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}
