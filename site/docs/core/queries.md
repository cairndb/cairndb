---
title: Queries
description: Find, count, sort and page records with conditions, and make queries fast with indexes.
---

# Queries

A **query** describes the records you want from one collection: conditions they must meet, their order, and how many. It is a plain object, checked by TypeScript. Queries run on the device, so they are fast and work with no network.

The examples on this page use this collection:

```ts file=samples/run/queries.ts region=open
```

## Find records

```ts file=samples/run/queries.ts region=find
```

`find(query)` prepares the query; `exec()` runs it once and gives the records, in order. Without a `sort`, records come in key order.

## Find one record

```ts file=samples/run/queries.ts region=find-one
```

`findOne` gives the first record `find` would give, or `undefined`.

## Count records

```ts file=samples/run/queries.ts region=count
```

`count` takes only `where` and `hasConflicts`.

## Write conditions

```ts file=samples/run/queries.ts region=operators
```

`where` is an object of conditions, and a record must meet all of them. A plain value means "equals"; `null` means "has no value".

| Operator | Matches records whose field |
|---|---|
| `$eq`, `$ne` | equals the value; does not equal it (or has no value) |
| `$gt`, `$gte`, `$lt`, `$lte` | is greater, greater or equal, less, less or equal |
| `$in`, `$nin` | equals one of a list of values; equals none of them |
| `$exists` | has a value (`true`) or has none (`false`) |
| `$startsWith`, `$contains` | (a string) starts with the text; holds it anywhere |
| `$has` | (an array or a set) has an item equal to the value |
| `$and`, `$or`, `$not` | combine conditions: all, at least one, not |

Strings compare exactly, by Unicode code point: upper and lower case differ, and there is no locale.

A record with no value for a field matches only these conditions on it: `$ne` with a value other than `null`, `$nin` (unless its list holds `null`), `$exists: false`, `null` and `$eq: null`, and an `$in` list that holds `null`. Every other condition on that field is false for it. `$not` matches exactly the records its condition does not match, so `{ $not: { price: { $gt: 5 } } }` also matches records with no price.

## Sort records

```ts file=samples/run/queries.ts region=sort
```

`sort` is a list of fields, most important first: `"asc"` (smallest first) or `"desc"`. Records with no value come first in `asc` and last in `desc`; the long form `{ order, empty: "first" | "last" }` puts them where you want. Ties are always broken by key, so the order is exact.

## Page through results

```ts file=samples/run/queries.ts region=paging
```

Each result has a `cursor`: the position after its last record. Give it as `after` to get the next page. Unlike `skip`, a cursor never misses or repeats a record when records are added or removed between pages, and it does not slow down on large collections.

## Choose fields

```ts file=samples/run/queries.ts region=select
```

`select` returns only the fields you name, plus the key.

## Indexes

An **index** is a sorted list of the values of some fields, kept by the database, which lets a query find records without reading the whole collection. You declare indexes in the [schema](schema.md): `indexes: [["category", "price"], ["name"]]`. Each index lists 1 to 8 fields of type `string`, `number`, `integer`, `boolean`, `date` or `counter`; nested fields count, by their field path. Arrays, sets, objects and `bytes` cannot be indexed.

A query uses an index when the index's **first field** is one of these:

- in a condition of `where`: a plain value, `null`, `$eq`, `$in`, `$gt`, `$gte`, `$lt`, `$lte`, `$startsWith` or `$exists`, also when it is in every branch of an `$or`;
- the first field of `sort`.

The key always has an index. `$ne`, `$nin`, `$contains`, `$has` and conditions inside `$not` never use one.

A query that no index serves still works: it reads the whole collection. That is fine for small collections. To find such queries:

- In **development mode** (`development: true`), each one gives a `slowQuery` warning that suggests an index. See [Events and logs](events-and-logs.md).
- With **`requireIndex: true`**, each one fails with `noIndex` instead:

```ts file=samples/run/queries.ts region=require-index
```

## Options

The parts of a query, all optional:

| Name | Type | Default | What it does |
|---|---|---|---|
| `where` | object | every record | Conditions a record must meet. |
| `sort` | list | by key | The order: 1 to 8 fields. Arrays and objects cannot be sorted on. |
| `limit` | whole number | no limit | The most records to return. |
| `skip` | whole number | `0` | How many records to leave out at the start. Use cursors for long lists. |
| `after` | cursor | none | Return only records after this position. |
| `select` | list of field paths | every field | The fields to return. The key is always returned. |
| `hasConflicts` | boolean | either | `true`: only records in conflict; `false`: only records not in conflict. |

## Limits

- The same query gives the same records in the same order on every device that holds the same data.
- A query reads one collection. There are no joins: query each collection and combine the results in your app.
- Full-text search is planned, not available (see the [roadmap](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md)).
- Comparison is exact: no case-insensitive or language-aware search yet.
- A query with a wrong shape, a field the schema does not have, or an operator the field's type does not take fails with [`invalidQuery`](../generated/errors.md#invalid-query).
- An index on a field of a type that cannot be indexed (an array, a set, an object or `bytes`) makes opening fail with [`invalidSchema`](../generated/errors.md#invalid-schema).
- A field in conflict is matched and sorted by its provisional value. See [Conflicts](conflicts.md).

## Learn more

- [Glossary](../getting-started/glossary.md): the terms these pages use.
- [Live queries](live-queries.md): keep a result up to date.
- [Query format](../generated/spec/query.md): every rule, exactly.
