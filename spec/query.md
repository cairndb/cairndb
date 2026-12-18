# Query format

- **Status:** draft (phase 0)
- **Covers:** the query form, conditions, how values compare, sorting, paging, counting, choosing fields, conflicts in queries, indexes, live queries.
- **Related:** [data-model.md](data-model.md), [merge-rules.md](merge-rules.md), [ADR 0006](../decisions/0006-records-and-queries-foundation.md). Test cases: [`vectors/query/`](vectors/query/).

The key words MUST, MUST NOT, SHOULD, SHOULD NOT and MAY are used as described in [RFC 2119](https://www.rfc-editor.org/rfc/rfc2119).

## 1. The goal

A query finds records in one collection. The same query MUST give the same records, in the same order, in every language and on every device that holds the same writes.

This document defines one form for queries: JSON objects with `$` operators. It is the form the test vectors use. Bindings MAY offer a builder in their own language (for example `where("stock").lt(5)`), but a builder MUST produce exactly a query in this form and MUST NOT add behaviour of its own.

## 2. Queries

### 2.1 The query form

A query has these parts, all optional:

| Part | Meaning | Default |
|---|---|---|
| `where` | Conditions a record must meet (section 3). | every record |
| `hasConflicts` | `true`: only records in conflict; `false`: only records not in conflict (section 9). | either |
| `sort` | The order of the results (section 5). | by primary key |
| `limit` | The most records to return, a whole number from 0 up. | no limit |
| `skip` | How many records to leave out at the start, a whole number from 0 up. | 0 |
| `after` | A cursor: return only records after this position (section 6.2). | none |
| `select` | The fields to return (section 8). | every field |

```json
{
  "where": { "category": "tea", "stock": { "$lt": 5 } },
  "sort": [{ "name": "asc" }],
  "limit": 20
}
```

A collection offers three reads:

- **find**: the records that match, in order.
- **findOne**: the first record `find` would return with `limit` 1, or nothing. `skip` and `after` apply; a `limit` in the query, `0` included, is ignored.
- **count**: how many records match (section 7).

A read on a collection the device's current schema does not have fails with `invalidValue`, as any other use of it ([data-model.md section 3](data-model.md#3-collection)).

A query with a part that is not listed here, or with a part of the wrong shape, MUST fail with `invalidQuery`.

### 2.2 Field paths and values

Conditions, sorting and `select` name fields by **field path**: the field's name, with dots for nested fields (`supplier.country`). A path MUST name a field in the device's current schema. A path to a field that is not there, including one known only to a newer schema or one that was removed ([data-model.md section 9](data-model.md#9-schema-changes)), MUST fail with `invalidQuery`.

Values in a query are written as in the record ([data-model.md section 6.2](data-model.md#62-types)):

- `string`, `text`: JSON strings.
- `number`: JSON numbers. A whole number that no 64-bit float holds exactly, such as 2⁵³ + 1, fails, as it does in a write ([data-model.md section 6.2](data-model.md#62-types)); it is never rounded. `integer`: JSON numbers without a fractional part. Bindings for languages with 64-bit integers MUST accept them whole (for example `bigint` in JavaScript).
- `boolean`: `true` or `false`. `date`: whole milliseconds since 1970-01-01T00:00:00Z.
- `bytes`: in this JSON form, standard base64 with padding. Bindings accept their language's byte type.
- `counter`: the forms a counter amount takes in a write ([data-model.md section 6.5](data-model.md#65-counters)), at any `scale`: a whole number, or a decimal string with at most `scale` decimal places. With scale 2, `12`, `"12"`, `"12.5"` and `"12.50"` all mean 12.50. A query value is compared exactly and may need more than 64 bits, as a merged total can (up to 128 bits); in this JSON form, a value beyond 64 bits is written as a decimal string.

A value that does not fit the field's type MUST fail with `invalidQuery`. So MUST a counter value with more decimal places than the field's scale.

### 2.3 What a query reads

A query reads the records as the device shows them ([merge-rules.md](merge-rules.md)):

- Deleted records are never returned. A record with an open delete conflict is shown, so it is returned like any other ([merge-rules.md section 8](merge-rules.md#8-deleted-on-one-device-edited-on-another)).
- For a field in conflict, the query sees the provisional value (section 9).
- A query reads one committed state: every transaction committed before it started, and none committed after. Writes received from other devices count from the moment their transaction commits.

## 3. Conditions

### 3.1 The where object

`where` is an object. Each key is a field path or a logical operator (`$and`, `$or`, `$not`). All its entries must hold for a record to match.

For a field path, the value is either:

- a plain value: **shorthand** for `$eq`. `{ "category": "tea" }` is `{ "category": { "$eq": "tea" } }`.
- `null`: shorthand for "has no value". `{ "category": null }` is `{ "category": { "$exists": false } }`.
- an **operator object**, such as `{ "$gte": 2, "$lt": 5 }`. All its operators must hold. It MUST have at least one operator.

An empty `where` matches every record.

### 3.2 Field operators

| Operator | Matches records whose field |
|---|---|
| `$eq` | equals the value. |
| `$ne` | does not equal the value, or has no value. |
| `$gt`, `$gte`, `$lt`, `$lte` | is greater than, greater or equal, less than, less or equal (section 4). |
| `$in` | equals one of the values in a list. `null` in the list matches a field with no value. |
| `$nin` | equals none of the values in a list. A field with no value matches unless the list holds `null`. |
| `$exists` | has a value (`true`) or has none (`false`). |
| `$startsWith` | starts with the string. |
| `$contains` | holds the string anywhere. |
| `$has` | (an array) has an item equal to the value. |

- `$eq` and `$ne` take `null`: `$eq: null` is `$exists: false`, and `$ne: null` is `$exists: true`. The other comparison operators MUST NOT take `null`.
- The list of `$in` and `$nin` MUST have from 1 to 1,000 values.
- `$startsWith ""` and `$contains ""` match every record where the field has a value.
- Any other key starting with `$` MUST fail with `invalidQuery`.

### 3.3 Which operators each type takes

| Field type | Operators |
|---|---|
| `string`, `text` | all except `$has` |
| `number`, `integer`, `date`, `counter`, `boolean`, `bytes` | `$eq`, `$ne`, `$gt`, `$gte`, `$lt`, `$lte`, `$in`, `$nin`, `$exists` |
| `array` (as one value or as a set) | `$has`, `$exists`, and `null` as a plain value, `$eq: null` and `$ne: null` (section 3.2) |
| `object` | none: query its fields by path |

An operator the field's type does not take MUST fail with `invalidQuery`.

`null`, `$eq: null` and `$ne: null` mean `$exists` on every type, `array` included; `$eq` and `$ne` with any other value are still not allowed on arrays. Counters and sets always have a value ([data-model.md section 4](data-model.md#4-record)), so `$exists: true` and `$ne: null` match every record, and `$exists: false`, `null` and `$eq: null` none.

### 3.4 Fields with no value

A condition on a field with no value is **false**, except where section 3.2 says otherwise (`$ne`, `$nin`, `$exists: false`, and `null` in `$in`). Conditions are never "unknown": every condition is either true or false for every record. Implementations on SQL MUST make sure a missing value does not turn a condition into SQL's `NULL` (for example inside `$not`).

### 3.5 Combining conditions

| Operator | Value | Matches records that |
|---|---|---|
| `$and` | a list of where objects | match all of them |
| `$or` | a list of where objects | match at least one of them |
| `$not` | one where object | do not match it |

Lists MUST have at least one entry. Operators nest up to 16 levels. The where object at the top is not a level; each `$and`, `$or` or `$not` is one: an operator inside 15 others is allowed, and one inside 16 others MUST fail with `invalidQuery`.

There is no limit on the number of entries in an `$and` or `$or` list, or on the number of conditions and values in a query, other than the 1,000 values of each `$in` and `$nin` list (section 3.2). Implementations MUST answer such queries, working around any limits of the database underneath (such as SQLite's limits on parameters and on expression depth).

`$not` is exact negation: `{ "$not": { "price": { "$gt": 5 } } }` matches every record that the inner condition does not match, including records with no price.

## 4. Comparing values

Every comparison is exact and the same on every device. There is no locale, no case folding and no Unicode normalisation.

### 4.1 Strings

- Strings, and the current content of `text` fields, are compared **by Unicode code point**, from the first code point on. A string that is the start of another comes first. This is the same order as comparing their UTF-8 bytes, which is how SQLite compares by default.
- Upper and lower case differ: `"Zebra"` comes before `"apple"`, and `"apple"` is not equal to `"Apple"`.
- Strings are not normalised. `"é"` written as one code point (U+00E9) and as `e` plus a combining accent (U+0065 U+0301) are different strings.
- Bindings whose language compares strings in UTF-16 units (JavaScript, Java, Kotlin) MUST NOT use that order: it differs from code point order for characters above U+FFFF, such as emoji.
- `$startsWith` and `$contains` compare code points exactly too.

Case-insensitive and language-aware comparison may be added later as options. They would not change how data is stored.

### 4.2 Numbers, dates and counters

- `number` and `integer` fields compare by numeric value. `-0` equals `0`.
- `date` fields compare by their milliseconds.
- `counter` fields compare by their exact merged total. A scaled counter compares by value: `"12.5"` equals `"12.50"`.

### 4.3 Other types

- `boolean`: `false` comes before `true`.
- `bytes`: byte by byte, from the first byte; a shorter value that is the start of a longer one comes first.
- Array items for `$has` are equal as in [merge-rules.md section 10](merge-rules.md#10-equal-values).

A field has one type, so values of different types are never compared with each other.

## 5. Sorting

`sort` is a list of entries, most important first. Each entry is an object with one field path:

```json
"sort": [{ "category": "asc" }, { "price": { "order": "desc", "empty": "last" } }]
```

- The short form gives the direction: `"asc"` (smallest first) or `"desc"`.
- The long form gives `order` and, optionally, `empty`: where records with no value for the field go, `"first"` or `"last"`.
- With no `empty`, a missing value counts as smaller than every value: first with `asc`, last with `desc`.
- Values are ordered as in section 4.
- After the listed entries, records are always ordered by primary key, smallest first (by code point), in either direction. So every query has one exact order, and two records never tie.
- With no `sort`, records are ordered by primary key alone.
- A field may appear in `sort` only once. Fields of type `array` and `object` cannot be sorted on; trying MUST fail with `invalidQuery`. The list MUST have from 1 to 8 entries.

## 6. Paging

### 6.1 limit and skip

`skip` leaves out the first records of the order; `limit` then returns at most that many. `skip` costs time on large collections, because the left-out records must still be found. For long lists, use cursors.

### 6.2 Cursors

A **cursor** marks a position in a query's order. `after` returns only records that come after that position, so a list can be read page by page without missing or repeating records, even while records are added or removed.

A cursor holds, for one record, its value for each `sort` entry (in order, `null` for no value) and its primary key:

```json
"after": { "values": ["tea", 4.5], "key": "p04" }
```

With no `sort`, `values` is an empty list.

- A record comes after the cursor if, in the query's full order (section 5, primary key included), it would sort after a record with those values and that key.
- The cursor does not need to match a record that still exists. A cursor from a record that has since been deleted or changed still marks the same position.
- `values` MUST have one entry per `sort` entry, each fitting its field's type. Otherwise the query MUST fail with `invalidQuery`.
- With `skip`, records are skipped after the cursor.
- Bindings MUST give, with each result, the cursor of its last record. They MAY show cursors to the app as opaque strings, but MUST be able to turn them into this form.

## 7. Counting

`count` takes a query with only `where` and `hasConflicts`, and returns how many records match. A count query with other parts MUST fail with `invalidQuery`.

## 8. Choosing fields

`select` is a list of field paths. Each returned record then holds only those fields, in the record's usual shape:

- The primary key is always returned.
- A path to an `object` field returns that object with all its fields.
- A path to a nested field returns the objects around it, holding only that field.
- Fields with no value are left out, as in any read.

The list MUST have at least one path, and no path twice. `select` changes only what is returned. It does not change which records match or their order.

## 9. Conflicts in queries

- A field with an open conflict is queried, sorted and returned by its **provisional value** ([merge-rules.md section 6.1](merge-rules.md#61-what-the-app-sees)). The other versions and the base are not searched.
- A field merged with a custom rule is queried by the value the rule gives.
- `hasConflicts: true` matches a record that has an open conflict on any field or attachment ([data-model.md section 4.1](data-model.md#41-attachments)), or an open delete conflict. `hasConflicts: false` matches every other record.
- Each returned record carries its conflicts, as [merge-rules.md section 6.1](merge-rules.md#61-what-the-app-sees) describes, whether or not the query used `hasConflicts`.

## 10. Indexes

### 10.1 Declaring indexes

Indexes are declared per collection in the schema, as a list of indexes. Each index is a list of 1 to 8 field paths:

```json
"products": {
  "primaryKey": "id",
  "fields": { … },
  "indexes": [["category", "price"], ["name"]]
}
```

- Fields of type `string`, `number`, `integer`, `boolean`, `date` and `counter` can be indexed. Other types MUST be rejected with `invalidSchema`.
- The primary key always has an index. It is not declared.
- An index MUST NOT name a field twice, and two indexes MUST NOT list the same fields in the same order.
- Adding or removing an index is a schema change. It changes no data, and other devices are not affected by it.
- An implementation MUST build a real index for each declared one.

There are no unique indexes. Two devices apart could each insert a record with the same value, and neither could know until they sync. A value that must be unique belongs in the primary key, where two inserts with the same key merge into one record ([data-model.md section 5](data-model.md#5-primary-keys)).

### 10.2 When an index is usable

The **direct entries** of a where object are its own entries and the entries of each where object in its `$and` list. Only that one `$and` counts: the entries of an `$and` inside one of those where objects are not direct.

An index is **usable** for a query if its first field is constrained, or sorted on, in one of these ways:

- **A condition** that is a direct entry of `where`, on the index's first field, with `$eq`, the shorthand, `null`, `$in`, `$gt`, `$gte`, `$lt`, `$lte`, `$startsWith` or `$exists`. An operator object counts if any of its operators is one of these.
- **An `$or`** that is a direct entry of `where`, where every branch has, among the branch's own direct entries, a condition of that kind, each on the first field of some index (the branches may use different indexes). An `$or` inside a branch does not count for the branch.
- **The first `sort` entry** is on the index's first field.

The primary key counts as an index. Conditions inside `$not`, and the operators `$ne`, `$nin`, `$contains` and `$has`, never make an index usable. That includes `$ne: null`, although it matches the same records as `$exists: true`.

A query with an empty `where` and no `sort` reads the whole collection by primary key. It needs no other index.

An implementation SHOULD answer a query that a usable index serves, for conditions and sort, in time that grows with the logarithm of the collection's size plus the number of records it reads. The exact plan is the implementation's choice.

### 10.3 Queries with no usable index

A query (including `count`) that has conditions in `where` or a sort, but no usable index, is still answered by reading the whole collection. `hasConflicts` is not a condition for this rule: no index serves it, so a query with only `hasConflicts` reads the whole collection without a warning, like a query with no parts. Then:

- **In development mode** (a binding setting, off by default in release builds), the implementation MUST log a `slowQuery` warning. The warning names the collection and the query's fields, and suggests an index: equality fields first, then the range field, then the sort fields.
- **With the database option `requireIndex: true`**, the query MUST fail with `noIndex` instead. The option is off by default.

An app MAY change these two settings on an open database. A call that changes them changes only the settings it is given; the others keep their values, in every binding.

## 11. Live queries

A live query is a `find`, `findOne` or `count` that keeps its result up to date. The app **subscribes** to it and receives results until it unsubscribes.

- **The first result** is delivered as soon as it is ready, and is the same as running the query once. An implementation MAY deliver it before subscribing returns.
- **After each committed transaction** that changes the result, a new result is delivered. Local writes and writes received from other devices are treated the same. An implementation SHOULD apply each batch received from another device in one transaction, so a batch gives at most one new result.
- **The result changes** when the records returned, their order, any value returned (after `select`), or any returned record's conflicts change. For `count`, when the number changes. A live `find` result carries no cursor (section 6.2): a cursor holds sort values that may not be returned, so it would give updates when nothing the app sees has changed. An app that pages takes a cursor from a one-time `find`.
- **No empty updates.** A result equal to the previous one MUST NOT be delivered.
- **Batching.** One transaction gives at most one new result. An implementation MAY combine the changes of several transactions that commit close together into one result. Each result delivered MUST be the query's result at some committed state, and results MUST be delivered in commit order.
- **Settling.** Once no more transactions commit, the last result delivered MUST equal the result of running the query once.
- **What the subscriber receives.** Every update carries the whole result. Bindings MAY also give the changes since the previous result (records added, removed, moved and changed). Those changes MUST describe exactly the difference between the two whole results:
  - **added**: a record in the new result and not in the previous one, with its position in the new result;
  - **removed**: a record in the previous result and not in the new one;
  - **moved**: a record in both whose place relative to the other records in both changed. The records in both that are not listed as moved MUST keep their previous order; an implementation SHOULD list as few records as moved as it can;
  - **changed**: a record in both whose returned values or conflicts changed, with its position in the new result; it may also be listed as moved.

  To apply them: take out every removed and moved record, the rest keeping their order; put every added and moved record in at its position in the new result, from the lowest position to the highest; replace every changed record. This gives the new result. The first result's changes list every record as added.
- **Errors.** A live query that is not valid fails when it is subscribed, with the same errors as running it once. If running the query again fails for any reason, for example a schema change that makes it invalid, the subscriber receives the error and the subscription ends. A warning such as `slowQuery` (section 10.3) is given once, when subscribing.

## 12. Errors

| Error | When |
|---|---|
| `invalidQuery` | The query's shape is wrong, a path does not name a field, an operator does not fit the field's type, a value does not fit the field, or a cursor does not fit the sort. |
| `invalidValue` | The collection is not in the device's current schema (section 2.1). |
| `noIndex` | `requireIndex` is on and no index is usable (section 10.3). |
| `invalidSchema` | An index names a field that cannot be indexed, or repeats an index (section 10.1). The general rule is in [data-model.md section 3](data-model.md#3-collection). |

The error SHOULD say which part of the query is wrong.

## 13. Full-text search (proposal)

Not part of the query format. Proposed as an add-on:

- A separate `search` read, not a `where` operator, built on SQLite's full-text index (FTS5).
- Fields are opted in to search in the schema.
- Words are found by language-aware tokenising, with ranking by relevance.

Reasons to keep it out of the core:

- Tokenising depends on language, so results could differ between devices and versions. That breaks the rule in section 1.
- Search indexes are large.
- Not every app needs search, and the web build should not pay for it.

`$contains` and `$startsWith` cover simple cases in the core.

## 14. Checklist for implementations

- One query form; builders only produce it (section 1).
- Two-valued conditions: a missing value never makes a condition unknown (section 3.4).
- Strings by code point, never by UTF-16 unit or locale (section 4.1).
- Primary key as the last sort key, always (section 5).
- Cursors by values and key, not by offset (section 6.2).
- Provisional values for fields in conflict (section 9).
- The usable-index rule exactly as written, so warnings and `noIndex` are the same everywhere (section 10.2).
- Live results: no empty updates, commit order, and a settled result that equals a fresh query (section 11).
- Every case in [`vectors/query/`](vectors/query/) passes.
