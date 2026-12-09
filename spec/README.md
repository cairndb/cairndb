# spec

The rules every implementation must follow, written with MUST, SHOULD and MAY. Each testable rule has a case in `vectors/`, and every binding runs those cases.

| Document | Covers | State |
|---|---|---|
| [data-model.md](data-model.md) | databases, collections, schemas, records, keys, field types, deletion, history, schema changes | draft |
| [merge-rules.md](merge-rules.md) | what "at the same time" means, merge rules, conflicts, resolving, delete against edit | draft |
| [vectors/](vectors/README.md) | test cases as data, and their format | merge cases |

Planned: query format, wire format, relay protocol, shared spaces.
