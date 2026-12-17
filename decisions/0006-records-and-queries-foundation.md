# 0006. Our own engine on SQLite: a change log plus tables

- **Status:** accepted
- **Date:** 2026-12-09
- **Decided by:** maintainers

## Context

CairnDB stores records on the device, runs queries over them, and merges writes from other devices ([ADR 0001](0001-scope.md)). The merge rules ([ADR 0005](0005-field-merge-rules.md), [spec/merge-rules.md](../spec/merge-rules.md)) and the data model ([spec/data-model.md](../spec/data-model.md)) ask the storage layer for four things:

1. **What each write saw.** `keepBoth` must tell concurrent writes from sequential ones. The spec requires each write to record which other writes its device held, and forbids deciding this from clock readings ([merge-rules.md section 4](../spec/merge-rules.md#4-what-at-the-same-time-means)).
2. **History.** Each record keeps its changes (who, when, what) for 90 days by default ([data-model.md section 8](../spec/data-model.md#8-history)).
3. **Values the schema does not know yet.** A device on an older schema keeps values written under a newer one and passes them on unchanged ([data-model.md section 9.4](../spec/data-model.md#94-devices-on-different-versions)).
4. **Fast queries and indexes** on every platform: native, mobile and the web.

We tested an existing SQLite extension that adds merging to ordinary tables. It keeps a clock table beside each table, filled by triggers, and sends the current value of each column. The results:

- **Its metadata cannot tell concurrent from sequential.** A device saw exactly the same metadata for a sequential history and a concurrent one. The losing value and the value before both edits were discarded. Supporting `keepBoth` would mean rewriting its merge core.
- **Triggers are costly.** Inside one transaction, writes were 20 to 50 times slower than plain SQLite; with one transaction per write, 3 to 4 times slower. Files were 2.8 times larger.
- **Its source build is out of date.** It is pinned to a 2023 nightly Rust toolchain, and no binaries have been released since early 2024.
- **The general design held up.** Merging 32,000 change rows took about 0.1 s, and sending them encrypted through a relay was simple and cheap.

## Decision

**1. Our own engine, in Rust, on SQLite on every platform.** CairnDB does not build on another sync engine or merging extension.

**2. One SQLite database per CairnDB database holds two parts**, written together:

- **The change log.** Every write, made on this device or received from another, is one entry. An entry holds:
  - its write id (device and write number);
  - what the write saw, as [merge-rules.md section 4](../spec/merge-rules.md#4-what-at-the-same-time-means) requires;
  - its clock reading and schema version;
  - the collection, record key and field id;
  - the change: a new value, an addition to a counter, a set or text operation, or a delete.

  Sync sends log entries. Merging, conflicts and history are computed from the log. Values for field ids the device's schema does not know stay in the log.
- **The record tables.** Each collection has one table with one row per record and the value each field shows now: the merged value, or the provisional value for a field in conflict. Queries read these tables. The competing versions of fields in conflict, and the value before them, are kept in their own table.

**3. Record tables have one typed column per field.**

- Columns are named by field id, so renaming a field changes no table.
- Nested object fields are flattened, one column each.
- Arrays and sets are stored as JSON in one column.
- Adding a field adds a column. A removed field keeps its column.
- Indexes are SQLite indexes on these columns. Queries compile to SQL over the record tables.

**4. Only the core writes.** Each write by the app is one SQLite transaction. That transaction adds the log entries and updates the record tables. No triggers are used; the core batches its bookkeeping once per transaction. Apps do not write to the tables with SQL.

**5. The web uses the same SQLite.** The core and SQLite are compiled together to WebAssembly. The database runs in a Web Worker and is stored in the browser's private file system (OPFS). There is no second storage backend.

**6. Left to later decisions:**

- the exact encoding of what a write saw (spec, phase 1);
- the wire format, and how a device catches up after old log entries were removed (phase 2);
- the algorithm for collaborative text (with the text add-on).

## Consequences

- `keepBoth`, history, sync and values from newer schemas all read from one place, the log. There is no separate history table or conflict store to keep in step.
- Every platform runs the same storage and query code, so a query gives the same result everywhere.
- Values are stored twice while their log entries are kept: once in the log and once in a record table. Removing old log entries by the history setting reclaims that space.
- Once old log entries are removed, a device that has been away longer than the history period cannot catch up from the log alone. The sync design (phase 2) must handle this, for example with a snapshot.
- The core owns every write, so it can check types and rules before writing. The cost: apps cannot change data with their own SQL.
- On the web, CairnDB needs a Web Worker and OPFS, and adds roughly 0.6 MB gzipped for SQLite.
- We maintain our own merge engine. The spec's test vectors are the check that it is right.
- Phase 1 benchmarks measure write cost against plain SQLite, so the cost of the log stays visible.

## Options considered

- **Take over the tested extension.** It would mean rewriting its merge core for `keepBoth`, moving it to a current toolchain, and building binaries for five platforms ourselves. Rejected: the part worth keeping is its design, not its code.
- **Copy its design in our own code**: a clock table per table, kept by triggers. It is close to proven code, but it repeats the trigger cost. It also keeps only the current value of each column, so history, competing versions and unknown fields would each need their own store. Rejected.
- **One JSON document per record**, with indexes on JSON paths. Schema changes would touch no tables, but queries and indexes are slower and less precisely typed. Rejected.
- **IndexedDB on the web.** A smaller download, but the web would need its own query and index code and could behave differently from other platforms. Rejected.
- **A key-value store with our own query engine.** We would have to write the query planner, indexes and transactions that SQLite already provides on every platform. Rejected.

## Amendments

### 2026-12-10: the log keeps every entry

[ADR 0009](0009-format-1-keeps-the-whole-log.md) replaces the consequence "Removing old log entries by the history setting reclaims that space". Storage format 1 keeps every log entry; the history setting only hides entries from history reads. Entries are removed only once the phase 2 sync protocol shows that no device can still need them. The rest of this decision stands.

### 2026-12-16: a database in memory may run in the page

Point 5 stands for every database kept in OPFS: it runs in a dedicated Web Worker, since OPFS's synchronous file access exists only there. A database kept in memory may instead run in the page itself (`thread: "main"`), for tests and for pages that cannot start a Worker. Such a database is the tab's alone: no other tab can reach it, so it takes no part in the hand-over between tabs. The same WebAssembly build runs it; there is still no second storage backend.

### 2026-12-16: the engine's host and platform in JavaScript (proposed)

- **Status of this amendment:** proposed. The rest of this decision stands.

In Rust, an app can give the engine its own platform (the `Platform` trait: clock, random source, files). In JavaScript it cannot: the package decides where the engine runs (a dedicated Worker in browsers, the app's thread or a worker thread in Node) and gives it the browser's or Node's clock and random source. An app that wants the engine elsewhere, such as a SharedWorker, a browser extension's background page, or a test double, has no way in. The proposal:

1. **The engine's host is public.** The package's internal `Connector` becomes a documented interface, `EngineHost`: `connect(options)` gives a `Connection` (`request`, `listen`, `close`), `deleteDatabase(location)` deletes a closed database, and `changeFiles` runs the copies of encryption at rest. `createDatabase`, `deleteDatabase` and the copies take `host`, default the platform's own. The requests, events and errors that cross it are the messages the package already sends to its Worker (`worker-messages.ts`): they become a versioned format, with a version number in `init` that a host refuses if it does not know it.
2. **Hosts the package ships.** `workerHost(port)` is the app's side of any message port: a dedicated Worker, a SharedWorker's port, an extension's port. `serveEngine(scope)`, in a subpath import, is the other side, to run in that Worker, SharedWorker or background page. OPFS's synchronous file access, which the engine's file layer needs, exists only in dedicated Workers: a SharedWorker or an extension's service worker can host a database in memory only, or must reach the files through a dedicated Worker it starts, which is a design of its own. So the first use of a public host is a dedicated Worker the app starts itself, and tests; one engine for every tab in a SharedWorker waits for that design.
3. **The clock and random source can be given**, as `platform: { now, random }` to the host: `now()` gives milliseconds since 1970 and `random(bytes)` fills a `Uint8Array`. They replace the core's clock and random source: device ids, write ids, random record keys and test runs. Outside tests a given source must be cryptographically secure, since ids from a weak one can collide between devices and records. A call that leaves 16 or more bytes all zero will fail with `storage`; that only catches a source that is broken, not one that is weak.
   Encryption at rest must never take its randomness from it. Today the core does: the file key, the file id, the key file's slot ids, salts and nonces, and a new file's id come from `Platform::fill_random` (the JavaScript package makes a key store's new key with `crypto.getRandomValues` itself); only the nonces of pages and log frames come from the operating system. So, before the random source can be given, every draw of encryption at rest moves to the operating system's source (`crypto.getRandomValues` inside the wasm build). The same move is needed in Rust, where an app can already give its own `Platform`; it is a precondition of this amendment, not part of it. Files stay the package's: OPFS in browsers, `node:fs` in Node; a JavaScript file layer would be its own decision.
4. **Safety floors stay in the engine**, whatever the host: one engine per database file (a host that opens a file twice fails with `databaseLocked`), received data checked, and the limits that protect memory.

What it makes possible: one engine for every tab without the hand-over between tabs, the engine in an extension's background page, and tests that run the API against a fake host. What it costs: the message format becomes a public, versioned interface; a host given by the app sees every request and record, as any code in the app does. The code is a follow-up stage, once this is accepted.
