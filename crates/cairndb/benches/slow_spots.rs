//! The slow spots earlier work noted, measured as they grow: a local write as its record's
//! history grows, a schema move that computes a whole collection again, many alternating
//! concurrent writes on one record, one record's long run of writes taken in from another
//! device, and migrations translating old writes, also into a step with two inputs.
//!
//! Databases are in memory on the test platform, so the numbers are the core's own work,
//! without the disk.
//!
//! Run: `cargo bench -p cairndb --bench slow_spots`. See `benches/README.md`.

mod workload;

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use cairndb::{Database, Schema, Value};
use criterion::{BatchSize, Bencher, BenchmarkId, Criterion, criterion_group, criterion_main};
use serde_json::json;

use workload::{
    fill, items_v1, items_v2_with_default, open_memory, plain_fill, plain_open, price_update,
};

/// Times `step` on a state that `build` makes at size `n`, and makes it again after every
/// `window` steps, so each timed step runs at a size from `n` to `n + window`. The state is
/// kept between criterion's samples: it is built only when the window is used up.
fn bench_growing<S>(
    b: &mut Bencher<'_>,
    build: impl Fn() -> S,
    window: u64,
    mut step: impl FnMut(&mut S),
) {
    let mut state = build();
    let mut done = 0;
    b.iter_custom(|iters| {
        let mut total = Duration::ZERO;
        for _ in 0..iters {
            if done == window {
                state = build();
                done = 0;
            }
            let start = Instant::now();
            step(&mut state);
            total += start.elapsed();
            done += 1;
        }
        total
    });
}

fn whole(n: usize) -> f64 {
    f64::from(u32::try_from(n).expect("a small number"))
}

/// One record with `n` writes: an insert and `n - 1` price updates, each its own transaction.
fn record_with_history(n: usize) -> Database {
    let mut db = open_memory(1, &[items_v1("forever")]);
    fill(&mut db, 0, 1);
    for j in 1..n {
        db.update("items", &workload::key(0), &price_update(whole(j)))
            .expect("updates");
    }
    db
}

/// A local update of one field, by the number of writes the record already has. Every local
/// write computes its record again from the record's whole log.
fn write_with_history(c: &mut Criterion) {
    let mut group = c.benchmark_group("update a record, by its number of writes");
    group.sample_size(10);
    for n in [1, 10, 100, 1_000, 5_000] {
        group.bench_function(BenchmarkId::from_parameter(n), |b| {
            let window = u64::try_from(n / 10 + 10).expect("small");
            let mut next = 0;
            bench_growing(
                b,
                || record_with_history(n),
                window,
                |db| {
                    next += 1;
                    db.update("items", &workload::key(0), &price_update(whole(next)))
                        .expect("updates");
                },
            );
        });
    }
    group.finish();
}

/// An insert of one record in its own transaction, by the number of transactions the
/// database already holds. Sealing a transaction encodes it, and finding its writes reads
/// `cairn_writes` by `txn`, a column without an index.
fn insert_by_size(c: &mut Criterion) {
    let mut group = c.benchmark_group("insert one record, by transactions already held");
    group.sample_size(10);
    for n in [1_000, 10_000, 30_000] {
        group.bench_function(BenchmarkId::from_parameter(n), |b| {
            let window = u64::try_from(n / 10).expect("small");
            let mut next = n;
            bench_growing(
                b,
                || {
                    let mut db = open_memory(1, &[items_v1("forever")]);
                    // One record per transaction, as the timed inserts are.
                    for i in 0..n {
                        db.insert("items", &workload::item(i)).expect("inserts");
                    }
                    db
                },
                window,
                |db| {
                    next += 1;
                    db.insert("items", &workload::item(next)).expect("inserts");
                },
            );
        });
    }
    group.finish();
}

/// Listing the transactions a new device lacks: every transaction, encoded and checked
/// against its digest, by the number of transactions.
fn entries_to_send(c: &mut Criterion) {
    let mut group = c.benchmark_group("list every transaction for another device, by transactions");
    group.sample_size(10);
    for n in [1_000, 10_000] {
        let mut db = open_memory(1, &[items_v1("forever")]);
        for i in 0..n {
            db.insert("items", &workload::item(i)).expect("inserts");
        }
        group.bench_function(BenchmarkId::from_parameter(n), |b| {
            b.iter(|| {
                let entries = db.entries_since(&BTreeMap::new()).expect("entries");
                assert_eq!(entries.len(), n);
                entries
            });
        });
    }
    group.finish();
}

/// Moving to a schema version that adds a field with a default: every record of the
/// collection is computed again from the log. Plain SQLite adds the column with its default, in
/// memory too.
fn schema_move(c: &mut Criterion) {
    let mut group = c.benchmark_group("schema move that adds a field with a default");
    group.sample_size(10);
    for n in [1_000, 10_000] {
        group.bench_function(BenchmarkId::new("cairndb", n), |b| {
            b.iter_batched(
                || {
                    let mut db = open_memory(1, &[items_v1("forever")]);
                    fill(&mut db, 0, n);
                    db
                },
                |mut db| {
                    db.migrate(&[items_v1("forever"), items_v2_with_default()])
                        .expect("moves");
                    db
                },
                BatchSize::PerIteration,
            );
        });
    }
    group.bench_function(BenchmarkId::new("sqlite", 10_000), |b| {
        b.iter_batched(
            || {
                let mut conn = plain_open(Path::new(":memory:"));
                plain_fill(&mut conn, 0, 10_000);
                conn
            },
            |conn| {
                conn.execute_batch("ALTER TABLE items ADD COLUMN note TEXT DEFAULT 'none'")
                    .expect("adds the column");
                conn
            },
            BatchSize::PerIteration,
        );
    });
    group.finish();
}

/// Two devices that each change the same field of one record, then exchange their writes, so
/// every write is concurrent with the other device's: `n` rounds, then one round more is timed.
struct Pair {
    a: Database,
    b: Database,
    round: usize,
}

impl Pair {
    fn new() -> Self {
        let mut a = open_memory(1, &[items_v1("forever")]);
        let mut b = open_memory(2, &[items_v1("forever")]);
        fill(&mut a, 0, 1);
        exchange(&mut a, &mut b);
        Self { a, b, round: 0 }
    }

    fn with_rounds(n: usize) -> Self {
        let mut pair = Self::new();
        for _ in 0..n {
            pair.round();
        }
        pair
    }

    fn round(&mut self) {
        self.round += 1;
        let key = workload::key(0);
        self.a
            .update("items", &key, &price_update(whole(self.round)))
            .expect("updates");
        self.b
            .update("items", &key, &price_update(-whole(self.round)))
            .expect("updates");
        exchange(&mut self.a, &mut self.b);
    }
}

fn exchange(a: &mut Database, b: &mut Database) {
    let to_b = a
        .entries_since(&b.version_vector().expect("vector"))
        .expect("entries");
    let to_a = b
        .entries_since(&a.version_vector().expect("vector"))
        .expect("entries");
    b.apply(&to_b).expect("applies");
    a.apply(&to_a).expect("applies");
}

fn alternating(c: &mut Criterion) {
    let mut group =
        c.benchmark_group("one round of concurrent writes on one record, by rounds before");
    group.sample_size(10);
    for n in [10, 100, 1_000] {
        group.bench_function(BenchmarkId::from_parameter(n), |b| {
            let window = u64::try_from(n / 10 + 5).expect("small");
            bench_growing(b, || Pair::with_rounds(n), window, Pair::round);
        });
    }
    group.finish();
}

/// Version 1 of a collection with a counter, for the counter case of [`apply_updates`].
fn counted_v1() -> Schema {
    Schema::from_json(&json!({ "version": 1, "collections": { "items": {
        "primaryKey": "id",
        "fields": { "id": { "type": "string" }, "stock": { "type": "counter" } }
    } } }))
    .expect("a valid schema")
}

/// One record's `n` writes, each its own transaction, as another device receives them: an
/// insert, then `n - 1` updates of `price`, or with `counter` additions to `stock`.
fn one_record_entries(n: usize, counter: bool) -> (Schema, Vec<cairndb::Entry>) {
    let schema = if counter {
        counted_v1()
    } else {
        items_v1("forever")
    };
    let mut a = open_memory(1, std::slice::from_ref(&schema));
    if counter {
        let record = BTreeMap::from([("id".to_owned(), Value::from(workload::key(0).as_str()))]);
        a.insert("items", &record).expect("inserts");
    } else {
        fill(&mut a, 0, 1);
    }
    for j in 1..n {
        if counter {
            a.add("items", &workload::key(0), "stock", &Value::Integer(1))
                .expect("adds");
        } else {
            a.update("items", &workload::key(0), &price_update(whole(j)))
                .expect("updates");
        }
    }
    let entries = a.entries_since(&BTreeMap::new()).expect("entries");
    assert_eq!(entries.len(), n);
    (schema, entries)
}

/// Another device takes in one record's `n` writes in one call. Each received update saw every
/// earlier write of the record, so it takes the shortcut of a local edit. A last case shows what
/// the shortcut does not cover: updates concurrent with a write of the receiver.
fn apply_updates(c: &mut Criterion) {
    let mut group = c.benchmark_group("apply one record's writes from another device, by writes");
    group.sample_size(10);
    for counter in [false, true] {
        for n in [1_000, 5_000, 20_000] {
            let (schema, entries) = one_record_entries(n, counter);
            let name = if counter { "counter" } else { "value" };
            group.bench_function(BenchmarkId::new(name, n), |b| {
                b.iter_batched(
                    || open_memory(2, std::slice::from_ref(&schema)),
                    |mut db| {
                        let report = db.apply(&entries).expect("applies");
                        assert_eq!(report.applied, n);
                        db
                    },
                    BatchSize::PerIteration,
                );
            });
        }
    }
    // The receiver first holds the insert and made one update of its own that the sender never
    // saw: each received update is concurrent with it, so each computes the record in full.
    for n in [1_000, 2_000] {
        let (schema, entries) = one_record_entries(n, false);
        group.bench_function(BenchmarkId::new("value after a concurrent write", n), |b| {
            b.iter_batched(
                || {
                    let mut db = open_memory(2, std::slice::from_ref(&schema));
                    db.apply(&entries[..1]).expect("applies");
                    db.update("items", &workload::key(0), &price_update(-1.0))
                        .expect("updates");
                    db
                },
                |mut db| {
                    let report = db.apply(&entries[1..]).expect("applies");
                    assert_eq!(report.applied, n - 1);
                    db
                },
                BatchSize::PerIteration,
            );
        });
    }
    group.finish();
}

fn people_v1() -> Schema {
    Schema::from_json(&json!({ "version": 1, "collections": { "people": {
        "primaryKey": "id",
        "history": "forever",
        "fields": {
            "id": { "type": "string" },
            "first": { "type": "string" },
            "last": { "type": "string" }
        }
    } } }))
    .expect("a valid schema")
}

/// Version 2: the two names joined by a built-in step with two inputs.
fn people_v2() -> Schema {
    Schema::from_json(&json!({ "version": 2, "collections": { "people": {
        "primaryKey": "id",
        "history": "forever",
        "fields": {
            "id": { "type": "string" },
            "name": { "type": "string" }
        },
        "migrate": [
            { "from": ["first", "last"], "set": { "name": { "join": ["first", "last"], "by": " " } } }
        ]
    } } }))
    .expect("a valid schema")
}

fn person(i: usize, first: &str) -> BTreeMap<String, Value> {
    BTreeMap::from([
        ("id".to_owned(), Value::from(format!("p{i:07}").as_str())),
        ("first".to_owned(), Value::from(first)),
        ("last".to_owned(), Value::from(format!("Last {i}").as_str())),
    ])
}

fn migrate(db: &mut Database) {
    db.migrate(&[people_v1(), people_v2()]).expect("moves");
}

/// Moving to version 2 translates every write made under version 1: `n` records of one insert
/// each.
fn translate_records(c: &mut Criterion) {
    let mut group = c.benchmark_group("migration translating one insert per record, by records");
    group.sample_size(10);
    for n in [1_000, 10_000] {
        group.bench_function(BenchmarkId::from_parameter(n), |b| {
            b.iter_batched(
                || {
                    let mut db = open_memory(1, &[people_v1()]);
                    let people: Vec<_> = (0..n).map(|i| person(i, "Ada")).collect();
                    for chunk in people.chunks(workload::FILL_BATCH) {
                        db.bulk_insert("people", chunk).expect("inserts");
                    }
                    db
                },
                |mut db| {
                    migrate(&mut db);
                    db
                },
                BatchSize::PerIteration,
            );
        });
    }
    group.finish();
}

/// Moving one record whose `n` writes change the two inputs of the step in turn: each write's
/// translation computes the step from the record's state at that write.
fn translate_history(c: &mut Criterion) {
    let mut group = c.benchmark_group("migration of one record with two-input step, by writes");
    group.sample_size(10);
    for n in [10, 100, 1_000, 3_000] {
        group.bench_function(BenchmarkId::from_parameter(n), |b| {
            b.iter_batched(
                || {
                    let mut db = open_memory(1, &[people_v1()]);
                    db.insert("people", &person(0, "Ada")).expect("inserts");
                    for j in 1..n {
                        let field = if j % 2 == 0 { "first" } else { "last" };
                        let update = BTreeMap::from([(
                            field.to_owned(),
                            Value::from(format!("Name {j}").as_str()),
                        )]);
                        db.update("people", "p0000000", &update).expect("updates");
                    }
                    db
                },
                |mut db| {
                    migrate(&mut db);
                    db
                },
                BatchSize::PerIteration,
            );
        });
    }
    group.finish();
}

criterion_group!(
    benches,
    write_with_history,
    insert_by_size,
    entries_to_send,
    schema_move,
    alternating,
    apply_updates,
    translate_records,
    translate_history
);
criterion_main!(benches);
