//! What encryption at rest costs (`spec/encryption.md` section 5): the same writes and reads on
//! a plain database file and on an encrypted one, both on `SystemPlatform`.
//!
//! - A write: one record per transaction, each commit sealing its WAL frames.
//! - A cold read: a query over an index of a database just opened, so every page it touches is
//!   read from the file and opened (the operating system's own cache stays warm).
//!
//! Run: `cargo bench -p cairndb --bench encryption`. See `benches/README.md`.

mod workload;

use std::hint::black_box;
use std::time::Duration;

use cairndb::encryption::{Encryption, Key, Unlock};
use cairndb::{Database, Location, OpenOptions, Query, SystemPlatform};
use criterion::{BatchSize, Criterion, criterion_group, criterion_main};

use workload::{TempDir, fill, item, items_v1};

/// Records in the database the cold reads query.
const READ_RECORDS: usize = 10_000;

fn open(dir: &TempDir, encrypted: bool) -> Database {
    let mut options = OpenOptions::default();
    if encrypted {
        let unlock = Unlock::app_key("bench", Key::from_bytes([7; 32]));
        options = options.with_file_layer(Box::new(Encryption::new(unlock)));
    }
    Database::open_with(
        Location::File(&dir.file("bench.cairn")),
        "bench",
        &[items_v1("forever")],
        Box::new(SystemPlatform::new(dir.file("platform")).expect("a platform")),
        options,
    )
    .expect("opens")
}

fn kind(encrypted: bool) -> &'static str {
    if encrypted { "encrypted" } else { "plain" }
}

fn insert_one(c: &mut Criterion) {
    let mut group = c.benchmark_group("encryption: insert one record per transaction");
    group.measurement_time(Duration::from_secs(10));
    for encrypted in [false, true] {
        let dir = TempDir::new("encryption-insert");
        let mut db = open(&dir, encrypted);
        let mut next = 0;
        group.bench_function(kind(encrypted), |b| {
            b.iter_batched(
                || {
                    next += 1;
                    item(next)
                },
                |record| db.insert("items", &record).expect("inserts"),
                BatchSize::SmallInput,
            );
        });
        db.close().expect("closes");
    }
    group.finish();
}

fn cold_read(c: &mut Criterion) {
    let mut group = c.benchmark_group("encryption: cold query of 100 records by category");
    let query = Query::from_json(&serde_json::json!({"where": {"category": "c42"}}))
        .expect("a valid query");
    for encrypted in [false, true] {
        let dir = TempDir::new("encryption-read");
        let mut db = open(&dir, encrypted);
        fill(&mut db, 0, READ_RECORDS);
        db.close().expect("closes");
        group.bench_function(kind(encrypted), |b| {
            b.iter_batched(
                || open(&dir, encrypted),
                |db| {
                    let found = db.find("items", &query).expect("finds");
                    assert_eq!(found.records.len(), READ_RECORDS / 100);
                    black_box(found);
                    db
                },
                BatchSize::PerIteration,
            );
        });
    }
    group.finish();
}

criterion_group!(benches, insert_one, cold_read);
criterion_main!(benches);
