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
| [vectors/](vectors/README.md) | test cases as data, and their format | merge (with migration), query, encryption and sync cases |

Planned: shared spaces.
