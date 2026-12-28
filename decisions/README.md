# Decisions

Architecture decision records: one decision per file, numbered. A proposed decision may change; an accepted one is not rewritten, only amended at its end or superseded by a new one (small fixes aside: a typo, a broken link, or wording that changes no meaning, with the commit saying so). How to propose one: [CONTRIBUTING.md](../CONTRIBUTING.md#3-decisions-adrs). Start from [template.md](template.md).

| # | Decision | Status |
|---|---|---|
| [0001](0001-scope.md) | Scope: what CairnDB is for, and what it is not | accepted; amended 2026-12-10: attachments |
| [0002](0002-repository-layout.md) | One repository for code, spec, decisions and docs | accepted; amended 2026-12-10: benchmarks, binding crates, the relay's server, integrations, attachments; amended 2026-12-17: the relay's program; amended 2026-12-28: the relay on Cloudflare |
| [0003](0003-license.md) | Dual license, MIT or Apache-2.0 | accepted |
| [0004](0004-one-version.md) | One version number for every crate and package | accepted; amended 2026-12-10: the table of format versions |
| [0005](0005-field-merge-rules.md) | Merge rules per field; keep both values by default | accepted |
| [0006](0006-records-and-queries-foundation.md) | Our own engine on SQLite: a change log plus tables | accepted; amended 2026-12-10: history removal replaced by [0009](0009-format-1-keeps-the-whole-log.md); amended 2026-12-16: a database in memory may run in the page; amendment proposed 2026-12-16: the engine's host and platform in JavaScript |
| [0007](0007-keys-counters-history-rule-changes.md) | Keys, counters, history and changing a merge rule | accepted; amended 2026-12-10: history removal replaced by [0009](0009-format-1-keeps-the-whole-log.md), `set` bound to storage |
| [0008](0008-attachments.md) | Attachments: files belong to records, in an optional add-on | accepted; amended 2026-12-18: what decision 4 left to phase 2; the add-on is a module of the facade; amended 2026-12-19: attachment transfers in the sync host; amended 2026-12-27: a relay may keep content in object storage |
| [0009](0009-format-1-keeps-the-whole-log.md) | Format 1 keeps the whole change log; history settings only hide entries | accepted; amended 2026-12-10: when entries become removable, by [0012](0012-sync-protocol.md); withdrawn 2026-12-24: nothing is removed from a log |
| [0010](0010-migrations-translate-writes.md) | Migrations translate old writes on read; they never write | accepted |
| [0011](0011-encryption.md) | Encryption: on the wire, at rest, keys and algorithms | accepted; amended 2026-12-10: no paid outside review planned for now; the crates for signatures, grants, passphrases and words; amended 2026-12-18: a database file that syncs is encrypted, or plain on purpose; amended 2026-12-22: CairnDB does not keep the recovery root yet; amended 2026-12-23: batches and snapshots are compressed before they are sealed |
| [0012](0012-sync-protocol.md) | Sync protocol: sealed batches through a relay or the developer's own storage | accepted; amended 2026-12-19: what a removed device's entries count for, and a device a later reset keeps; amended 2026-12-22: the WebSocket in Node is the package `ws`; amended 2026-12-24: writes stay as they were made, and no compaction; amended 2026-12-24: the recovery words bring a database back, and a reset undoes a theft |
| [0013](0013-locks-the-system-releases.md) | A database file's lock: one the system releases, shared by native and Node programs | accepted; amended 2026-12-17: no exclusive locking mode for the lock file, and a short wait |
