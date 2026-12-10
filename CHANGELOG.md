# Changelog

Every notable change to CairnDB. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/). All crates and packages share one version number.

## [Unreleased]

### Added

- Repository layout, licenses, contribution and security policies.
- Decisions 0001 to 0007: scope, repository layout, license, one version, field merge rules, our own engine on SQLite (a change log plus tables), keys, counters, history and merge-rule changes.
- Decision 0008: attachments (files belong to records, in an optional add-on with pluggable stores).
- Decision 0009: storage format 1 keeps the whole change log; the history setting only hides entries, and removal waits for the phase 2 sync protocol.
- Commit conventions: Conventional Commits, squash merges, changelog drafted with git-cliff.
- Spec: data model and merge rules, with 62 merge test cases.
- Spec: query format (conditions, comparison by code point, sorting, cursors, counting, indexes, live queries), with 97 query test cases.
- Spec: storage format 1 (the SQLite layout, the change log, value encoding, chained schema hashes, quarantine, receipt checks).
- Core (Rust): schemas with chained hashes and ids, schema changes, records, counters and sets, all-or-nothing transactions, the change log in storage format 1, copy and restore detection.
- Decision 0010 and spec: data migrations translate old writes on read, with built-in steps and custom steps checked by examples; 24 migration test cases.
- Spec: an error table (data-model section 10), settled rules for counters, primary keys, index use, `null` on arrays and received transactions; live query changes defined. Merge test cases now 90, query test cases 110.
- Core (Rust): `find`, `findOne` and `count` compiled to SQL over the record tables, with index checks and slow-query warnings.
- Core (Rust): exchanging and merging transactions between devices by the field rules, conflicts, resolving, history and restore, custom rules, quarantine.
- Core (Rust): live queries, updated after each committed transaction, local or received.
- Core (Rust): upsert and bulk writes, local-only collections, several open databases and deleting a database, `storageFull`, storage format 2 with an upgrade from format 1, JSON Lines export and import, a fix hint on every error, a log callback.
- Core (Rust): data migrations, translating writes made under older schema versions when they are read, with built-in and custom steps, progress, failure reports and retry.
- JavaScript package `cairndb` for browsers (wasm in a Worker, OPFS storage, one leader tab) and Node, with typed records from schemas, live queries, conflicts, custom merge rules, typed errors and a testing helper with in-process sync. Browser tests in Chromium, Firefox and WebKit.
- JavaScript: upsert and bulk writes, local-only collections, deleting a database, JSON Lines export and import, a log option, data migrations with custom step functions, and events (`db.on`) for migration progress and failures, quarantine, rule failures and slow queries.
- React: `@cairndb/react` with typed hooks for live queries, records, counts and conflicts, Suspense and server rendering, and an example to-do app.
- Benchmarks comparing CairnDB with plain SQLite, measuring known slow spots as data grows, and size on disk, with a script comparing two commits and an on-demand CI workflow.
- Faster core: an index on the change log by transaction (storage format 2), less work per write, and received transactions taken in within one SQLite transaction. Applying 10,000 received transactions went from about 9 s to 1.6 s; listing transactions for another device no longer slows down with the square of the log.
- CI builds the core for the web (wasm32) on every runner.
- Tooling: Rust and JavaScript workspaces with placeholder `cairndb` crate and package, `scripts/check.sh` running every check, CI on Linux, macOS and Windows, Renovate.

### Changed

- **Breaking:** `Platform` gains a required method for the write-number check before each commit; `TestPlatform` is exported only with the `test-platform` feature.
