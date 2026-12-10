//! CairnDB beside plain SQLite doing the same work (ADR 0006): writes, receiving another
//! device's writes, queries and a live query update. Every database is a file in the system's
//! temporary folder, with the same SQLite settings (exclusive locking, WAL, SQLite's default
//! `synchronous`).
//!
//! Run: `cargo bench -p cairndb --bench compare`. See `benches/README.md`.

mod workload;

use std::hint::black_box;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use cairndb::{Entry, Query, Read};
use criterion::{BatchSize, Criterion, criterion_group, criterion_main};

use workload::{
    CATEGORIES, TempDir, category, fill, item, items_v1, key, open_file, open_file_test_platform,
    open_memory, plain_fill, plain_insert, plain_open, plain_rows, price, price_update,
};

/// Records in the databases the queries read.
const QUERY_RECORDS: usize = 100_000;

/// Records in the databases that updates and live queries use.
const UPDATE_RECORDS: usize = 10_000;

/// Transactions received from another device in one call.
const RECEIVED: usize = 10_000;

fn query(json: &str) -> Query {
    Query::from_json(&serde_json::from_str(json).expect("JSON")).expect("a valid query")
}

/// One record per transaction. CairnDB on the platform apps use, which writes and syncs the
/// write-number file on each commit; on the test platform, which does not; and plain SQLite.
fn insert_one(c: &mut Criterion) {
    let mut group = c.benchmark_group("insert one record per transaction");
    group.measurement_time(Duration::from_secs(10));

    let dir = TempDir::new("insert-one");
    let mut db = open_file(&dir, &[items_v1("forever")]);
    let mut next = 0;
    group.bench_function("cairndb", |b| {
        b.iter_batched(
            || {
                next += 1;
                item(next)
            },
            |record| db.insert("items", &record).expect("inserts"),
            BatchSize::SmallInput,
        );
    });

    let dir = TempDir::new("insert-one-test-platform");
    let mut db = open_file_test_platform(&dir, &[items_v1("forever")]);
    let mut next = 0;
    group.bench_function("cairndb, test platform", |b| {
        b.iter_batched(
            || {
                next += 1;
                item(next)
            },
            |record| db.insert("items", &record).expect("inserts"),
            BatchSize::SmallInput,
        );
    });

    let dir = TempDir::new("insert-one-sqlite");
    let mut conn = plain_open(&dir.file("plain.sqlite"));
    let mut next = 0;
    group.bench_function("sqlite", |b| {
        b.iter(|| {
            next += 1;
            let tx = conn.transaction().expect("begins");
            plain_insert(&tx, next);
            tx.commit().expect("commits");
        });
    });
    group.finish();
}

/// 1,000 records in one transaction, into a new, empty database each time.
fn insert_thousand(c: &mut Criterion) {
    let mut group = c.benchmark_group("insert 1,000 records in one transaction");
    group.sample_size(20);
    group.measurement_time(Duration::from_secs(10));
    let records: Vec<_> = (0..1_000).map(item).collect();

    group.bench_function("cairndb", |b| {
        b.iter_batched(
            || {
                let dir = TempDir::new("insert-thousand");
                let db = open_file(&dir, &[items_v1("forever")]);
                (dir, db)
            },
            |(dir, mut db)| {
                db.bulk_insert("items", &records).expect("inserts");
                (dir, db)
            },
            BatchSize::PerIteration,
        );
    });

    group.bench_function("sqlite", |b| {
        b.iter_batched(
            || {
                let dir = TempDir::new("insert-thousand-sqlite");
                let conn = plain_open(&dir.file("plain.sqlite"));
                (dir, conn)
            },
            |(dir, mut conn)| {
                plain_fill(&mut conn, 0, 1_000);
                (dir, conn)
            },
            BatchSize::PerIteration,
        );
    });
    group.finish();
}

/// One field of one record, in its own transaction, over 10,000 records in turn (each record's
/// history stays short).
fn update_field(c: &mut Criterion) {
    let mut group = c.benchmark_group("update one field");
    group.measurement_time(Duration::from_secs(10));

    let dir = TempDir::new("update");
    let mut db = open_file(&dir, &[items_v1("forever")]);
    fill(&mut db, 0, UPDATE_RECORDS);
    let mut next = 0;
    group.bench_function("cairndb", |b| {
        b.iter_batched(
            || {
                next += 1;
                (key(next % UPDATE_RECORDS), price_update(price(next + 1)))
            },
            |(key, update)| db.update("items", &key, &update).expect("updates"),
            BatchSize::SmallInput,
        );
    });

    let dir = TempDir::new("update-test-platform");
    let mut db = open_file_test_platform(&dir, &[items_v1("forever")]);
    fill(&mut db, 0, UPDATE_RECORDS);
    let mut next = 0;
    group.bench_function("cairndb, test platform", |b| {
        b.iter_batched(
            || {
                next += 1;
                (key(next % UPDATE_RECORDS), price_update(price(next + 1)))
            },
            |(key, update)| db.update("items", &key, &update).expect("updates"),
            BatchSize::SmallInput,
        );
    });

    let dir = TempDir::new("update-sqlite");
    let mut conn = plain_open(&dir.file("plain.sqlite"));
    plain_fill(&mut conn, 0, UPDATE_RECORDS);
    let mut next = 0;
    group.bench_function("sqlite", |b| {
        b.iter(|| {
            next += 1;
            let tx = conn.transaction().expect("begins");
            tx.prepare_cached("UPDATE items SET price = ?1 WHERE key = ?2")
                .expect("prepares")
                .execute(rusqlite::params![
                    price(next + 1),
                    key(next % UPDATE_RECORDS)
                ])
                .expect("updates");
            tx.commit().expect("commits");
        });
    });
    group.finish();
}

/// 10,000 transactions of one new record each, made on another device, taken in by one
/// `apply` call. CairnDB checks each and stores it in its own savepoint, all in one SQLite
/// transaction (`spec/storage.md` sections 5.5 and 9.2); plain SQLite stores the same 10,000
/// records in one transaction.
fn apply_entries(c: &mut Criterion) {
    let mut group = c.benchmark_group("apply 10,000 transactions from another device");
    group.sample_size(10);
    group.measurement_time(Duration::from_secs(60));

    let mut sender = open_memory(2, &[items_v1("forever")]);
    for i in 0..RECEIVED {
        sender.insert("items", &item(i)).expect("inserts");
    }
    let entries: Vec<Entry> = sender
        .entries_since(&std::collections::BTreeMap::new())
        .expect("entries");
    assert_eq!(entries.len(), RECEIVED);

    group.bench_function("cairndb", |b| {
        b.iter_batched(
            || {
                let dir = TempDir::new("apply");
                let db = open_file(&dir, &[items_v1("forever")]);
                (dir, db)
            },
            |(dir, mut db)| {
                let report = db.apply(&entries).expect("applies");
                assert_eq!(report.applied, RECEIVED);
                (dir, db)
            },
            BatchSize::PerIteration,
        );
    });

    group.bench_function("sqlite", |b| {
        b.iter_batched(
            || {
                let dir = TempDir::new("apply-sqlite");
                let conn = plain_open(&dir.file("plain.sqlite"));
                (dir, conn)
            },
            |(dir, mut conn)| {
                let tx = conn.transaction().expect("begins");
                for i in 0..RECEIVED {
                    plain_insert(&tx, i);
                }
                tx.commit().expect("commits");
                (dir, conn)
            },
            BatchSize::PerIteration,
        );
    });
    group.finish();
}

/// Queries over 100,000 records: an indexed find, a count, and a sort with `empty` first and
/// last (`spec/query.md` section 7). With `empty: "last"` and `asc`, SQLite still walks the
/// index (`NULLS LAST`); the check below fails if a later SQLite sorts instead. No record has
/// an empty price, so this measures the order, not where empties go.
fn queries(c: &mut Criterion) {
    let dir = TempDir::new("queries");
    let mut db = open_file(&dir, &[items_v1("forever")]);
    fill(&mut db, 0, QUERY_RECORDS);
    let plain_dir = TempDir::new("queries-sqlite");
    let mut conn = plain_open(&plain_dir.file("plain.sqlite"));
    plain_fill(&mut conn, 0, QUERY_RECORDS);
    let c7 = category(7);

    let mut group = c.benchmark_group("find 20 of a category, sorted by an index");
    let q = query(r#"{"where": {"category": "c7"}, "sort": [{"price": "asc"}], "limit": 20}"#);
    group.bench_function("cairndb", |b| {
        b.iter(|| black_box(db.find("items", &q).expect("finds")));
    });
    group.bench_function("sqlite", |b| {
        b.iter(|| {
            black_box(plain_rows(
                &conn,
                "SELECT key, name, category, price, stock FROM items
                 WHERE category = ?1 ORDER BY price, key LIMIT 20",
                &[&c7],
            ))
        });
    });
    group.finish();

    let mut group = c.benchmark_group("count a category");
    let q = query(r#"{"where": {"category": "c7"}}"#);
    group.bench_function("cairndb", |b| {
        b.iter(|| black_box(db.count("items", &q).expect("counts")));
    });
    group.bench_function("sqlite", |b| {
        b.iter(|| {
            let n: i64 = conn
                .prepare_cached("SELECT count(*) FROM items WHERE category = ?1")
                .expect("prepares")
                .query_row([&c7], |r| r.get(0))
                .expect("counts");
            black_box(n)
        });
    });
    group.finish();

    let mut group = c.benchmark_group("find the 20 cheapest of all records");
    group.sample_size(20);
    let by_index = query(r#"{"sort": [{"price": "asc"}], "limit": 20}"#);
    let empty_last =
        query(r#"{"sort": [{"price": {"order": "asc", "empty": "last"}}], "limit": 20}"#);
    let plan = db
        .explain("items", &empty_last, Read::Find)
        .expect("explains")
        .plan
        .join("; ");
    assert!(
        !plan.contains("TEMP B-TREE"),
        "empty last is sorted: {plan}"
    );
    group.bench_function("cairndb, empty first", |b| {
        b.iter(|| black_box(db.find("items", &by_index).expect("finds")));
    });
    group.bench_function("cairndb, empty last", |b| {
        b.iter(|| black_box(db.find("items", &empty_last).expect("finds")));
    });
    group.bench_function("sqlite", |b| {
        b.iter(|| {
            black_box(plain_rows(
                &conn,
                "SELECT key, name, category, price, stock FROM items ORDER BY price, key LIMIT 20",
                &[],
            ))
        });
    });
    group.finish();
    assert_eq!(
        CATEGORIES, 100,
        "the queries above expect 1,000 records per category"
    );
}

/// A live find of 20 records of a category, sorted by price, and an update of a price in that
/// category: CairnDB with the query subscribed, CairnDB without, and plain SQLite updating and
/// running the query again.
fn live_update(c: &mut Criterion) {
    let mut group = c.benchmark_group("update a price in a live query's results");
    group.measurement_time(Duration::from_secs(10));
    let q = query(r#"{"where": {"category": "c7"}, "sort": [{"price": "asc"}], "limit": 20}"#);
    // Records of category c7: 7, 107, 207, ...
    let in_c7 = |n: usize| (n % (UPDATE_RECORDS / CATEGORIES)) * CATEGORIES + 7;

    let dir = TempDir::new("live");
    let mut db = open_file(&dir, &[items_v1("forever")]);
    fill(&mut db, 0, UPDATE_RECORDS);
    let delivered = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&delivered);
    let live = db
        .subscribe("items", &q, Read::Find, move |event| {
            black_box(event);
            seen.fetch_add(1, Ordering::Relaxed);
        })
        .expect("subscribes");
    let mut next = 0;
    group.bench_function("cairndb, subscribed", |b| {
        b.iter_batched(
            || {
                next += 1;
                (key(in_c7(next)), price_update(price(next) / 1_000.0))
            },
            |(key, update)| db.update("items", &key, &update).expect("updates"),
            BatchSize::SmallInput,
        );
    });
    // The first result is delivered at once; each timed update, if the benchmark ran (a filter
    // may skip it), delivers one more.
    assert!(
        next == 0 || delivered.load(Ordering::Relaxed) > 1,
        "updates were delivered"
    );
    db.unsubscribe(live);
    group.bench_function("cairndb, not subscribed", |b| {
        b.iter_batched(
            || {
                next += 1;
                (key(in_c7(next)), price_update(price(next) / 1_000.0))
            },
            |(key, update)| db.update("items", &key, &update).expect("updates"),
            BatchSize::SmallInput,
        );
    });

    let dir = TempDir::new("live-sqlite");
    let mut conn = plain_open(&dir.file("plain.sqlite"));
    plain_fill(&mut conn, 0, UPDATE_RECORDS);
    let c7 = category(7);
    let mut next = 0;
    group.bench_function("sqlite, update and query again", |b| {
        b.iter(|| {
            next += 1;
            let tx = conn.transaction().expect("begins");
            tx.prepare_cached("UPDATE items SET price = ?1 WHERE key = ?2")
                .expect("prepares")
                .execute(rusqlite::params![price(next) / 1_000.0, key(in_c7(next))])
                .expect("updates");
            tx.commit().expect("commits");
            black_box(plain_rows(
                &conn,
                "SELECT key, name, category, price, stock FROM items
                 WHERE category = ?1 ORDER BY price, key LIMIT 20",
                &[&c7],
            ))
        });
    });
    group.finish();
}

criterion_group!(
    benches,
    insert_one,
    insert_thousand,
    update_field,
    apply_entries,
    queries,
    live_update
);
criterion_main!(benches);
