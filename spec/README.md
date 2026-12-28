# spec

The rules every implementation must follow, written with MUST, SHOULD and MAY. Each testable rule has a case in `vectors/`, and every binding runs those cases.

| Document | Covers | State |
|---|---|---|
| [data-model.md](data-model.md) | databases, collections, schemas, records, keys, field types, deletion, history, schema changes | draft |
| [merge-rules.md](merge-rules.md) | what "at the same time" means, merge rules, conflicts, resolving, delete against edit | draft |
| [query.md](query.md) | the query form, conditions, comparing values, sorting, paging, counting, conflicts in queries, indexes, live queries | draft |
| [storage.md](storage.md) | how a database is laid out in SQLite: metadata, schema versions and ids, the change log, value encoding, record tables, conflicts, counter totals, writing, history | draft |
| [migrations.md](migrations.md) | transforming records when the schema changes: declaring a migration, translating writes, moving up, failures, devices on older versions | draft |
| [encryption.md](encryption.md) | the bytes of suite 1: key derivations, the committed seal, padding, the key file, encrypted pages and WAL frames, the recovery root and words, signatures, grants, sealed batches, attachments, options | draft |
| [threat-model.md](threat-model.md) | what encryption protects, from whom, and what it does not: assets, attackers, claims and limits | draft |
| [sync.md](sync.md) | syncing through a relay or the developer's own storage: messages, the device list, removing devices, reports and stability, pairing, the relay, errors, limits, sync status | draft |
| [vectors/](vectors/README.md) | test cases as data, and their format | merge (with migration), query, storage, encryption, attachments and sync cases |

Planned: shared spaces.

## Format versions by release

Each format carries its own version number, so a newer CairnDB never silently breaks an older device ([ADR 0004](../decisions/0004-one-version.md)). This table says which versions each release writes and reads. A release reads every version it lists and refuses a newer one (`formatTooNew`, or `unsupportedVersion` and `unsupportedSuite` for sync).

| Release | Storage format ([storage.md 4.6](storage.md#46-storage-format-upgrades)) | Export format ([data-model.md 12](data-model.md#12-export-and-import)) | Key file ([encryption.md 5.1](encryption.md#51-the-key-file)) | Sync protocol ([sync.md 4.1](sync.md#41-endpoints)) | Suites ([encryption.md 2.2](encryption.md#22-suite-1)) |
|---|---|---|---|---|---|
| 0.1.0-alpha.1 | writes 2; reads 1 (upgraded to 2) and 2 | writes and reads 1 | writes and reads 1 | 1 | 1 |
| 0.1.0-alpha.2 | writes 2; reads 1 (upgraded to 2) and 2 | writes and reads 1 | writes and reads 1 | 1 | 1 |

A release that adds or changes a format adds a row.
