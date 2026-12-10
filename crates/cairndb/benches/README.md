# Benchmarks

What CairnDB costs beside plain SQLite doing the same work, as [ADR 0006](../../../decisions/0006-records-and-queries-foundation.md) promises, and how the slow spots grow. They are not a gate: nothing fails when a number gets worse. Run them before and after a change that may affect speed, and compare.

| File | What it measures |
|---|---|
| [`compare.rs`](compare.rs) | Writes, receiving another device's transactions, queries and a live query update, each beside plain SQLite. Files on disk. |
| [`slow_spots.rs`](slow_spots.rs) | Costs that grow: a write as its record's history grows, a commit as the log grows, listing transactions for another device, a schema move, concurrent writes on one record, migrations. In memory, so the numbers are the core's own work. |
| [`size.rs`](size.rs) | Size on disk of 100,000 records. Prints a table; not a criterion benchmark. |
| [`common/`](common/) | The schema, records and plain SQLite table they share. |

## Running them

```sh
cargo bench -p cairndb                        # all three, about an hour
cargo bench -p cairndb --bench compare        # one file
cargo bench -p cairndb --bench compare -- "insert one"   # benchmarks whose name contains the text
scripts/bench-compare.sh main                 # the working tree against main
```

- Close other programs first. A busy machine makes every number slower and noisier.
- Criterion prints each result as `[low estimate, best estimate, high estimate]` and keeps it in `target/criterion/`. A later run prints the change against the last one.
- [`scripts/bench-compare.sh`](../../../scripts/bench-compare.sh) runs the benchmarks at two commits and prints each change. Both commits must have the benchmarks.
- A filter selects benchmarks, but each group still builds its databases first, so a filtered run can take a minute.
- In CI, the workflow **Benchmarks** runs on demand only (Actions tab, "Run workflow"), optionally against a base commit. It prints the results in the run's summary. Shared runners are noisy: compare within one run, not across runs.
- `scripts/check.sh` compiles the benchmarks (through clippy) but does not run them.

## How they are set up

- **The same SQLite.** Plain SQLite is the bundled SQLite the core uses, with the same settings: exclusive locking, WAL, SQLite's default `synchronous` (each commit is flushed to disk). Its `items` table has the same shape as CairnDB's record table, with the same two indexes (`category, price` and `price`).
- **The same records.** 100 categories; prices spread over 0.00 to 99.99.
- **The platform.** `compare.rs` opens CairnDB on `SystemPlatform`, the platform native apps use. It writes and flushes a small write-number file on every commit. The rows marked "test platform" use `TestPlatform` instead, which keeps that number in memory, to show the core's cost without it.
- **Fresh or growing.** Single writes go to one database that grows by a few thousand records during the run. Each 1,000-record insert and each 10,000-transaction apply starts from a new, empty database.

## Results on the reference PC

Intel Core Ultra 7 258V, 32 GB RAM, Windows 11, NVMe SSD; Rust 1.99.1, release build. Taken on 2026-12-10 with nothing else running. Each number is criterion's best estimate.

### Beside plain SQLite (`compare.rs`)

| Benchmark | CairnDB | CairnDB, test platform | Plain SQLite | CairnDB ÷ SQLite |
|---|---|---|---|---|
| Insert one record per transaction | 2.67 ms | 1.24 ms | 0.35 ms | 7.5 |
| Insert 1,000 records in one transaction | 226 ms | | 2.79 ms | 81 |
| Update one field | 6.02 ms | 1.45 ms | 0.29 ms | 21 |
| Apply 10,000 transactions from another device | 9.17 s | | 25.2 ms (10,000 rows in one transaction) | see below |
| Find 20 of a category, sorted by an index (100,000 records) | 39.6 µs | | 18.1 µs | 2.2 |
| Count a category (1,000 of 100,000) | 23.3 µs | | 18.9 µs | 1.2 |
| Find the 20 cheapest of 100,000, `empty` first (index order) | 21.5 µs | | 9.0 µs | 2.4 |
| Find the 20 cheapest of 100,000, `empty: "last"` | 21.8 µs | | 9.0 µs | 2.4 |
| Update a price in a live query's results: subscribed | 6.32 ms | | 0.35 ms (update, query again) | 18 |
| The same, not subscribed | 5.88 ms | | | |

- The platform's write-number file costs about 1.4 ms per commit on inserts and 4.6 ms on updates here (CairnDB minus the test platform row). Why updates pay more is not yet known.
- A live query adds about 0.4 ms to the update that changes its results: it runs again in full.
- Applying commits each received transaction in its own SQLite transaction, with a flush each; the plain SQLite row stores the same records in one. So 363 times is mostly flushes. 10,000 single-record SQLite commits would take about 3.5 s (10,000 × 0.35 ms), which puts the core's own share at about 2.6 times.
- `empty: "last"` costs nothing extra here: SQLite walks the index for `NULLS LAST` too, and the benchmark checks that the plan has no sort step. No record has an empty price, so it measures the order only.

### Slow spots, by size (`slow_spots.rs`, in memory)

| Benchmark | Size | Time |
|---|---|---|
| Update a record, by the writes it already has | 1 / 10 / 100 / 1,000 / 5,000 | 434 µs / 451 µs / 608 µs / 2.52 ms / 11.5 ms |
| Insert one record, by transactions the database holds | 1,000 / 10,000 / 30,000 | 422 µs / 614 µs / 1.11 ms |
| List every transaction for another device | 1,000 / 10,000 transactions | 55.8 ms / 2.35 s |
| Schema move adding a field with a default | 1,000 / 10,000 records | 122 ms / 1.24 s (SQLite `ADD COLUMN` in memory, 10,000 rows: 1.40 ms) |
| One round of concurrent writes on one record (two devices, both ways) | after 10 / 100 / 1,000 rounds | 1.75 ms / 4.06 ms / 21.7 ms |
| Migration translating one insert per record | 1,000 / 10,000 records | 361 ms / 3.89 s |
| Migration of one record whose writes change a two-input step's inputs in turn | 10 / 100 / 1,000 / 3,000 writes | 1.33 ms / 3.09 ms / 52.2 ms / 365 ms |

The first three rows grow as they run: each timed step is taken at a size from *n* to *n* plus a tenth of *n* (plus 10 for updates, 5 for rounds), and the database is built again when that is used up. So "1 write" means 1 to 11.

### Size on disk (`size.rs`)

100,000 records, main file and WAL after closing.

| Case | MB | × plain SQLite |
|---|---|---|
| Plain SQLite (5 writes per record, updated in place) | 10.7 | 1.0 |
| CairnDB, 1 write per record | 26.3 | 2.5 |
| CairnDB, 5 writes per record, `history: "forever"` | 63.0 | 5.9 |
| CairnDB, 5 writes per record, `history: "off"` | 63.0 | 5.9 |

Storage format 2 keeps every log entry whatever the history setting ([ADR 0009](../../../decisions/0009-format-1-keeps-the-whole-log.md)), so `off` saves nothing on disk yet.

## What the numbers point to

Found while measuring; none is fixed here.

- **Each write costs 0.4 to 0.6 ms of the core's own work**, even in memory, against a few microseconds for plain SQLite. Two causes were measured on this PC:
  - Deleting a record's migration rows (`replace_rows` in `crates/cairndb-core/src/migrate/translate.rs`) uses `IN (SELECT ...)`, which builds a temporary table. SQLite keeps temporary tables in a file by default, and creating one costs about 55 µs on Windows; there are three per write. `PRAGMA temp_store = MEMORY` brings each to about 3 µs.
  - A write uses more distinct statements than the connection's statement cache holds (16 by default), so they are prepared again each time. In a one-off test in memory with 1,000 records (the core changed by hand, not committed), both changes together took an update from 485 µs to 274 µs and a bulk insert from 228 µs to 147 µs per record.
- **Finding a transaction's writes reads the whole log.** `cairn_writes` has no index on `txn`, so `encode_transaction` (`crates/cairndb-core/src/merge/exchange.rs`) scans every write: on each commit (the digest) and for each transaction listed for another device. Listing grows with the square of the log: 10,000 transactions take 2.35 s, so 100,000 would take minutes.
- **Applying another device's transactions** commits each in its own SQLite transaction, with a flush each: 0.9 ms per transaction.
- **A write computes its record again from the record's whole log**: about 2 µs more per earlier write of that record.
- **Schema moves and migrations compute every record again**: 124 µs per record for a move with a new default, 389 µs per record for a migration step, while the database opens.
- **A migration step with several inputs** grows with the square of the record's writes: 3,000 writes take 365 ms.
