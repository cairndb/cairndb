# Changelog

Every notable change to CairnDB. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/). All crates and packages share one version number.

## [Unreleased]

### Added

- Repository layout, licenses, contribution and security policies.
- Decisions 0001 to 0007: scope, repository layout, license, one version, field merge rules, our own engine on SQLite (a change log plus tables), keys, counters, history and merge-rule changes.
- Decision 0008: attachments (files belong to records, in an optional add-on with pluggable stores).
- Commit conventions: Conventional Commits, squash merges, changelog drafted with git-cliff.
- Spec: data model and merge rules, with 59 merge test cases.
- Spec: query format (conditions, comparison by code point, sorting, cursors, counting, indexes, live queries), with 97 query test cases.
- Tooling: Rust and JavaScript workspaces with placeholder `cairndb` crate and package, `scripts/check.sh` running every check, CI on Linux, macOS and Windows, Renovate.
