# Benchmarks

What CairnDB costs beside plain SQLite doing the same work, as [ADR 0006](../../../decisions/0006-records-and-queries-foundation.md) promises, and how the slow spots grow. They are not a gate: nothing fails when a number gets worse. Run them before and after a change that may affect speed, and compare.

| File | What it measures |
|---|---|
| [`compare.rs`](compare.rs) | Writes, receiving another device's transactions, queries and a live query update, each beside plain SQLite. Files on disk. |
| [`slow_spots.rs`](slow_spots.rs) | Costs that grow: a write as its record's history grows, a commit as the log grows, listing transactions for another device, a schema move, concurrent writes on one record, one record's long run of writes taken in from another device, migrations. In memory, so the numbers are the core's own work. |
| [`size.rs`](size.rs) | Size on disk of 100,000 records. Prints a table, and the size of each table and index; not a criterion benchmark. |
| [`encryption.rs`](encryption.rs) | What encryption at rest costs: one write per transaction and a cold query, on a plain and an encrypted database file. |
| [`workload/`](workload/) | The workload they share: the schema, records, databases and plain SQLite table. |

The bytes sync sends and keeps are counted by the ignored tests in [`sizes.rs`](../tests/sync_host/sizes.rs), which run devices through the relay's own code: typing in a note, a day of small edits, an import, an idle day, and a device that joins. Each join takes about three minutes, the rest together less than one (skip the joins with `--skip joining`):

```sh
cargo test -p cairndb --release --test sync_host -- --ignored --show-output --test-threads=1 sizes::
```

## Running them

```sh
cargo bench -p cairndb                        # all four, about an hour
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

Intel Core Ultra 7 258V, 32 GB RAM, Windows 11, NVMe SSD; Rust 1.99.1, release build. Taken on 2026-12-10 with nothing else running. Each number is criterion's best estimate. The rows of writes, applying, listing, schema moves and migrations were taken again after the fixes below, with `scripts/bench-compare.sh`; the number before the fixes, from that run's base, is in brackets. The rows "update one field, test platform", "update a record" and "one round of concurrent writes" were taken again after the local edit shortcut (below), also with `scripts/bench-compare.sh`; their brackets hold that run's base. In that run the rows on disk were too noisy to compare (plain SQLite alone moved by 40 to 65 percent between the two runs), so they are not updated. Levels also differ between runs (that run's base for "update one field, test platform" was 1.18 ms, against 0.77 ms in the run before): compare a number with its brackets, not with other rows.

### Beside plain SQLite (`compare.rs`)

| Benchmark | CairnDB | CairnDB, test platform | Plain SQLite | CairnDB ÷ SQLite |
|---|---|---|---|---|
| Insert one record per transaction | 2.26 ms (2.81) | 0.80 ms (1.54) | 0.36 ms | 6.4 |
| Insert 1,000 records in one transaction | 137 ms (217) | | 2.67 ms | 51 |
| Update one field | 4.71 ms (5.61) | 1.00 ms (1.18) | 0.28 ms | 17 |
| Apply 10,000 transactions from another device | 1.57 s (8.91) | | 24.5 ms (10,000 rows in one transaction) | 64 |
| Find 20 of a category, sorted by an index (100,000 records) | 39.6 µs | | 18.1 µs | 2.2 |
| Count a category (1,000 of 100,000) | 23.3 µs | | 18.9 µs | 1.2 |
| Find the 20 cheapest of 100,000, `empty` first (index order) | 21.5 µs | | 9.0 µs | 2.4 |
| Find the 20 cheapest of 100,000, `empty: "last"` | 21.8 µs | | 9.0 µs | 2.4 |
| Update a price in a live query's results: subscribed | 5.15 ms (6.01) | | 0.35 ms (update, query again) | 15 |
| The same, not subscribed | 5.69 ms (6.28) | | | |

- The platform's write-number file costs about 1.5 ms per commit on inserts and 3.9 ms on updates here (CairnDB minus the test platform row). Why updates pay more is not yet known.
- A live query adds about 0.4 ms to the update that changes its results: it runs again in full.
- Applying stores all the received transactions of one call in one SQLite transaction, a savepoint each, as the plain SQLite row does; 64 times is the core's own work: checking, logging and computing each record. Before the fixes, each transaction was committed and flushed on its own.
- `empty: "last"` costs nothing extra here: SQLite walks the index for `NULLS LAST` too, and the benchmark checks that the plan has no sort step. No record has an empty price, so it measures the order only.

### Slow spots, by size (`slow_spots.rs`, in memory)

| Benchmark | Size | Time |
|---|---|---|
| Update a record, by the writes it already has | 1 / 10 / 100 / 1,000 / 5,000 | 60 µs / 52 µs / 51 µs / 52 µs / 52 µs (182 µs / 179 µs / 288 µs / 1.39 ms / 6.94 ms) |
| Insert one record, by transactions the database holds | 1,000 / 10,000 / 30,000 | 207 µs / 236 µs / 208 µs (442 µs / 636 µs / 1.05 ms) |
| List every transaction for another device | 1,000 / 10,000 transactions | 32.5 ms / 328 ms (53.8 ms / 2.34 s) |
| Schema move adding a field with a default | 1,000 / 10,000 records | 114 ms / 1.12 s (123 ms / 1.25 s); SQLite `ADD COLUMN` in memory, 10,000 rows: 1.33 ms |
| One round of concurrent writes on one record (two devices, both ways) | after 10 / 100 / 1,000 rounds | 555 µs / 1.19 ms / 7.48 ms (829 µs / 2.14 ms / 13.3 ms) |
| Apply one record's writes from another device, in one call (taken 2026-12-18, with other work running) | 1,000 / 5,000 / 20,000 writes | 191 ms / 1.89 s / 4.96 s; counter additions: 252 ms / 1.21 s / 6.08 s (before the fix, one-off runs: 1.34 s / 25.9 s / about 950 s; counter 1.06 s / 23.9 s / 782 s) |
| The same, after one write of the receiver that the sender never saw | 1,000 / 2,000 writes | 3.24 s / 11.1 s |
| Migration translating one insert per record | 1,000 / 10,000 records | 317 ms / 3.38 s (362 ms / 3.60 s) |
| Migration of one record whose writes change a two-input step's inputs in turn | 10 / 100 / 1,000 / 3,000 writes | 1.33 ms / 3.09 ms / 52.2 ms / 365 ms |

The first three rows grow as they run: each timed step is taken at a size from *n* to *n* plus a tenth of *n* (plus 10 for updates, 5 for rounds), and the database is built again when that is used up. So "1 write" means 1 to 11.

### Size on disk (`size.rs`)

100,000 records, main file and WAL after closing. Taken again on 2026-12-22, after the index `cairn_writes_txn` was removed (with it: 27.6 MB and 70.1 MB).

| Case | MB | × plain SQLite |
|---|---|---|
| Plain SQLite (5 writes per record, updated in place) | 10.7 | 1.0 |
| CairnDB, 1 write per record | 26.4 | 2.5 |
| CairnDB, 5 writes per record, `history: "forever"` | 63.4 | 5.9 |
| CairnDB, 5 writes per record, `history: "off"` | 63.4 | 5.9 |

Storage format 2 keeps every log entry whatever the history setting ([ADR 0009](../../../decisions/0009-format-1-keeps-the-whole-log.md)), so `off` saves nothing on disk yet.

### A million records (`tests/scale.rs`)

One database file on `SystemPlatform`, release build, taken on 2026-12-10 on the reference PC with `scripts/scale.sh` (one run, not criterion). The test is ignored in normal test runs. Records have a string key, a name, a category (1,000 of them), a price, a note and a counter; the index is `category, price`. The changes go to 1,000 records, 100 each: half update the note, half add to the counter.

| Step | Result |
|---|---|
| Insert 1,000,000 records, 10,000 per transaction | 241 s (241 µs per record) |
| 100,000 changes on 1,000 records, 100 per transaction | 10.3 s |
| One more update of a record of that set (100 earlier writes), its own transaction | 10.9 ms |
| Size on disk (main file and WAL, after closing) | 282 MB |
| Open the database | 1.8 ms |
| Find 20 of a category, sorted by price, by the index | 70 µs |
| Count a category (1,000 records), by the index | 26 µs |
| Find 20 by a field with no index | 8.5 ms |
| Count by a field with no index (200 records) | 98 ms |
| Export every record | 2.2 s, 131 MB |
| Import them into a new database | 243 s; 272 MB on disk |
| Peak memory of the process | 146 MB |

- Opening does not grow with the database: it reads settings, not records. (One open, just after closing, with the file in the system's cache.)
- Inserting costs about 240 µs per record here against 137 µs in "Insert 1,000 records in one transaction" above, which starts from an empty database. Import costs the same as inserting: it is the same write path.
- A query with no index reads the whole record table: about 0.1 µs per record to count, and it stops early when it has found 20.

## What the numbers point to

Fixed after the first measurements:

- **A transaction's writes are found by their numbers** (first an index, `cairn_writes_txn`; now the primary key, since a transaction's writes have the numbers from its first to its last). Before, finding a transaction's writes, on each commit (the digest) and for each transaction listed for another device, scanned the whole log, so listing grew with the square of the log. Now listing grows in step with it (about 33 µs per transaction), and an insert no longer slows as the log grows.
- **Less work per write**: SQLite keeps its temporary tables in memory, the connection keeps 128 prepared statements instead of 16, and a database that never translated a write skips deleting a record's migration rows (`replace_rows` in `crates/cairndb-core/src/migrate/translate.rs`).
- **Applying** takes in all the transactions of one call in one SQLite transaction, a savepoint each, instead of committing and flushing each.
- **A plain local edit updates its record in place** (`local_edit` in `crates/cairndb-core/src/storage/derived.rs`): a local update of value fields or counters no longer computes the record from its whole log, so it costs the same whatever the record's history. Records with a delete write, collections with migration steps and databases with custom rules still take the full computation. The partial index `cairn_writes_deletes` finds a record's deletes in one lookup.

- **A received update that saw every write of its record takes the same shortcut** (`received_edit` in `crates/cairndb-core/src/storage/derived.rs`): it is a local edit of its sender. Taking in one record's run of updates from another device grew with the square of its length (20,000 updates took about 15 minutes); now it grows in step with it. Whether the update saw every write is read from the index `cairn_writes_record`: two lookups per device that wrote to the record.

Still open:

- **A write the shortcut does not cover** computes its record again from the record's whole log: about 1.4 µs more per earlier write of that record. Among received writes, these are the ones concurrent with a write the receiver holds, inserts, and transactions with several writes to one record. Concurrent rounds still grow for that reason, and so does a long run of received updates that did not see one write of the receiver: it grows with the square of its length ("after one write of the receiver" above).
- **Schema moves and migrations compute every record again**: 112 µs per record for a move with a new default, 338 µs per record for a migration step, while the database opens.
- **A migration step with several inputs** grows with the square of the record's writes: 3,000 writes take 365 ms (not measured again).
- **The platform's write-number file** (`SystemPlatform` in `crates/cairndb/src/system.rs`) is written and flushed on every commit: most of what a native write costs beyond the core's own work.
