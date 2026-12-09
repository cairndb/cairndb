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
- Tooling: Rust and JavaScript workspaces with placeholder `cairndb` crate and package, `scripts/check.sh` running every check, CI on Linux, macOS and Windows, Renovate.
