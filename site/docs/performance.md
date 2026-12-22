---
title: Performance
description: What reads and writes cost, measured, and how to keep an app fast.
---

# Performance

**Reads** take microseconds when an index serves them. **Writes** take a few milliseconds each, more than in a plain database, because CairnDB keeps every change so that devices can merge. For changes that people make by hand, you will not notice; group large loads into one transaction.

This page gives tips first, then the numbers measured so far, beside plain SQLite doing the same work. (CairnDB keeps its data in SQLite, the embedded database engine, in its own layout.)

## Keep your app fast

- **Declare indexes** for the fields your queries filter and sort on, and turn on `development: true` in debug builds to hear about queries that read the whole collection. See [Queries](core/queries.md#indexes).
- **Group writes** that belong together into one [transaction](core/transactions.md) or bulk write: one flush instead of many, and one live query update.
- **Stop live queries** that are no longer shown.
- **Use cursors** (`after`), not `skip`, to page through long lists.
- **Trade safety for speed only for data you can get again.** With [`durability: "normal"`](core/database-options.md#trade-safety-for-speed), a power cut may lose the latest changes. It helps large transactions more than single writes.
- **Give it more memory, or less.** [`cacheSize`](core/database-options.md#speed-memory-and-disk) and [`checkpoint`](core/database-options.md#keep-the-write-ahead-log-small) trade memory and disk space against speed. The numbers below use the defaults.

## The numbers

Measured on 2026-12-10 on the reference PC: Intel Core Ultra 7 258V, 32 GB RAM, Windows 11, NVMe SSD, a release build of the Rust core, with files on disk.

| Work | CairnDB | Plain SQLite | CairnDB ÷ SQLite |
|---|---|---|---|
| Insert one record, one transaction each | 2.26 ms | 0.36 ms | 6.4 |
| Insert 1,000 records in one transaction | 137 ms | 2.67 ms | 51 |
| Update one field | 4.71 ms | 0.28 ms | 17 |
| Find 20 records of a category, sorted by an index, among 100,000 | 39.6 µs | 18.1 µs | 2.2 |
| Count 1,000 records of a category among 100,000 | 23.3 µs | 18.9 µs | 1.2 |
| Update a price shown in a live query's result | 5.15 ms | 0.35 ms (update, then query again) | 15 |
| Take in 10,000 transactions from another device (as sync does; measured in the core) | 1.57 s | 24.5 ms (10,000 rows in one transaction) | 64 |

Size on disk, 100,000 records: 27.6 MB with one change per record, 69.8 MB with five, against 10.7 MB for plain SQLite.

## What the numbers mean

- **Reads are close to plain SQLite** when an index serves the query: from 1.2 to 2.4 times its time, a few tens of microseconds.
- **Writes cost 6 to 64 times more** than plain SQLite. Each one stores the change itself, updates the record and flushes a small file of **write numbers** (the numbers a device gives its own changes, kept apart from the database file) to disk. Most of a single write's cost is that flush (about 1.5 ms per insert here). A few milliseconds per write is fine for changes people make by hand; batch large loads into one transaction or a bulk write.
- **Size grows with changes.** Every change is kept, whatever the `history` setting, because merging with another device may still need it. The alpha has no way to remove changes that no device needs any more.
- **A schema move or a migration computes every record again** while the database opens. Measured in memory, so without the disk: about 0.1 ms per record for a new field with a default, 0.3 ms per record for a migration step. 10,000 records take from 1.1 to 3.4 seconds. The [`batchWrites`](core/database-options.md#speed-memory-and-disk) option sets how many changes are translated and saved at a time.

## Limits

- These numbers are for the Rust core on one PC. The JavaScript package runs the same core compiled to WebAssembly; it has not been measured separately yet, and browsers add the cost of OPFS and of sending each call to the Worker.
- They are a snapshot of the alpha. Each number, how it is measured and how to run the benchmarks yourself are in the [full results](generated/benchmarks.md).
