# Test vectors

Test vectors are test cases written as data, so that every implementation and every language binding runs the same cases. Each file is one case.

| Folder | Tests | Format |
|---|---|---|
| [`merge/`](merge/) | [merge-rules.md](../merge-rules.md), the merging parts of [data-model.md](../data-model.md), and [migrations.md](../migrations.md) (files `migrate-…`) | [`merge.schema.json`](merge.schema.json) |
| [`query/`](query/) | [query.md](../query.md) | [`query.schema.json`](query.schema.json) |

## Merge vectors

A merge vector describes devices that write and sync, and the state every device must show at the end.

```json
{
  "id": "keep-both-001",
  "description": "Two devices change the same field to different values: a conflict, showing the later value.",
  "spec": ["merge-rules.md#51-keepboth"],
  "schema": { "version": 1, "collections": { "items": { "primaryKey": "id", "fields": { … } } } },
  "devices": ["A", "B"],
  "steps": [ … ],
  "expect": { "items": { "r1": { … } } }
}
```

### Fields

- `id`: the file name without `.json`: the rule's name and a three-digit number.
- `description`: what the case shows, in one sentence.
- `spec`: the sections the case tests.
- `schema`: the starting schema of every device, in the form of [data-model.md](../data-model.md). A custom rule is written `custom:<name>`.
- `devices`: the devices, named by one capital letter. A test runner gives each one a device id; device ids MUST sort in the same order as the letters (for example, the byte of the letter as the id's first byte).
- `steps`: what happens, in order.
- `expect`: the state that **every** device MUST show after the last step.

### Steps

| Step | Meaning |
|---|---|
| `{"device": "A", "time": 2000, "op": "insert", "collection": "items", "values": {…}}` | Insert a record. `values` holds the primary key and values in the record's shape (nested objects as objects). |
| `… "op": "update", "key": "r1", "values": {"address.city": "Leeds"}` | Change fields. Keys of `values` are field paths. `null` unsets. |
| `… "op": "delete", "key": "r1"` | Delete the record. |
| `… "op": "resolve", "key": "r1", "field": "name", "value": "Tea"` | Resolve a field's conflict. |
| `… "op": "resolveDelete", "key": "r1", "keep": true` | Resolve a delete conflict. |
| `… "op": "add", "key": "r1", "field": "stock", "amount": -2` | Add to a counter. |
| `… "op": "setAdd"` or `"setRemove", "key": "r1", "field": "tags", "value": "a"` | Add a value to a set, or remove it. |
| `… "op": "textInsert", "key": "r1", "field": "notes", "index": 6, "text": "big "` | Insert text at a position (in code points). |
| `… "op": "textDelete", "key": "r1", "field": "notes", "index": 2, "length": 2` | Delete text. |
| `{"device": "A", "op": "migrate", "schema": {…}}` | Move the device to the next schema version. `renamedFrom` on a field marks a rename; `migrate` on a collection gives its migration steps (below). |
| `{"sync": ["A", "B"]}` | The listed devices exchange every write any of them holds. |
| `{"check": ["B"], "expect": {…}}` | The listed devices MUST show this state now. |

- `time` is the device's own clock at the write, in milliseconds. It is the *now* of [merge-rules.md section 3.2](../merge-rules.md#32-hybrid-logical-clock); the write's clock reading follows from it.
- A write step with `expectError` MUST fail with that error, and MUST write nothing.

### Expected state

`expect` maps collection names to records by key. A record the device holds that is not listed MUST NOT exist (it is deleted or was never made).

| Field | Meaning |
|---|---|
| `exists` | `false` for a deleted record. Defaults to `true`. |
| `values` | Every field that has a value, provisional values included, in the record's shape. Fields with no value are left out. A set is always listed, empty or not. |
| `valuesOneOf` | Instead of `values`, where the spec allows several results (concurrent text inserts at one place). The device MUST show exactly one of them; all devices MUST show the same one. |
| `conflicts` | Open field conflicts, by field path: `base` (`null` if absent) and `versions` in write order, each with `value` (`null` for unset), `device` and `time` (the *wall* part of the clock reading). Left out if there are none. |
| `deleteConflict` | An open delete conflict: the deleting `device` and `time`. Left out if there is none. |

Counters with a `scale` above 0 are written as decimal strings with exactly that many decimal places (`"12.05"`); other counters as integers.

### Test functions

Vectors that test custom rules use functions every test runner MUST provide:

| Name | Result |
|---|---|
| `test.max` | The greatest of the versions' values (numbers). |

### Migration steps

A collection in a `migrate` step's schema MAY have a `migrate` list ([migrations.md section 3](../migrations.md#3-declaring-a-migration)). Vectors use only built-in steps, whose results [migrations.md section 3.3](../migrations.md#33-built-in-steps) defines exactly, so every language runs them the same way. Custom functions and their examples are tested per binding.

- **A value step** is `{"from": [...], "set": {"<output path>": <expression>, …}}`.
- **A delete step** is `{"from": [...], "deleteIf": {"<path>": <value>, …}}`.

Expressions: `copy`, `value`, `split`, `join`, `concat`, `trim`, `lower`, `upper` and `number`, as in [migrations.md section 3.3](../migrations.md#33-built-in-steps).

### Checks

Every vector MUST be valid against [`merge.schema.json`](merge.schema.json) (JSON Schema 2020-12).

### Not covered here

- Generated keys: they are random. The format rule is in [data-model.md section 5](../data-model.md#5-primary-keys).
- Value validation errors (`invalidValue`, `required`, `counterOverflow`) and rejected schema changes: these are local checks, tested per binding.
- The history setting: it only limits what history reads return, and format 1 removes nothing from the log ([data-model.md section 8.2](../data-model.md#82-how-long-it-is-kept), [ADR 0009](../../decisions/0009-format-1-keeps-the-whole-log.md)). Merge vectors check merged state, not history reads.

## Query vectors

A query vector sets up a device, runs one query on it, and gives the result the device MUST return. A live vector then makes more writes and gives the update the subscriber MUST receive after each.

```json
{
  "id": "where-001",
  "description": "A plain value is shorthand for $eq.",
  "spec": ["query.md#31-the-where-object"],
  "dataset": "products",
  "read": "find",
  "collection": "products",
  "query": { "where": { "category": "tea" } },
  "expect": { "keys": ["p01", "p02", "p09", "p12"] }
}
```

### Fields

- `id`, `description`, `spec`: as for merge vectors.
- **Setup**, one of:
  - `dataset`: the name of a file in [`query/datasets/`](query/datasets/). Device `A` inserts its records in the listed order, each in its own transaction, at times 1000, 2000, 3000 and so on. If `devices` lists more devices, they then sync. `steps`, if given, run after that.
  - `schema`, `devices` and `steps`: as for merge vectors.
- `options`: database options. `requireIndex` is the only one so far ([query.md section 10.3](../query.md#103-queries-with-no-usable-index)).
- `read`: `find`, `findOne` or `count`.
- `collection` and `query`: the query, in the form of [query.md](../query.md). It runs on the first device in `devices` (`A` for a dataset).
- `expect`: the result (below).
- `live`: optional. The query is subscribed instead of run once; `expect` is the first result. Then each entry's `step` runs (a step in the merge vector form), and its `expect` is the last update the subscriber MUST have received after that step, or `null` if it MUST have received none.

Datasets hold a `name`, a `schema` (the merge vector form, plus `indexes` per collection) and `records`: a list of records per collection, in the record's shape.

The `products` dataset has a `text` field, `description`, queried only with `$contains`. Until `text` fields are offered ([data-model.md section 6.2](../data-model.md#62-types)), a runner declares that field as a `string`: queries read a `text` field's current content as a string ([query.md section 4.1](../query.md#41-strings)), so the results are the same.

### Results

| Result | Meaning |
|---|---|
| `{"keys": [...]}` | The primary keys of the records returned, in order. For `findOne`, one key or none. |
| `{"records": [...]}` | The records returned, in order, with exactly the values listed (used with `select`). |
| `{"count": n}` | The number `count` returns. |
| `{"error": "..."}` | The read MUST fail with this error. |

Values are written as in merge vectors: scaled counters as decimal strings with exactly the scale's decimal places. Runners MUST read whole JSON numbers exactly, beyond 2⁵³ too (vector `error-015` uses 2⁵³ + 1); in JavaScript, for example, with a parser that keeps them as `bigint`.

### Checks

Every query vector and dataset MUST be valid against [`query.schema.json`](query.schema.json) (JSON Schema 2020-12). It refers to definitions in `merge.schema.json`, so a validator needs both files.
