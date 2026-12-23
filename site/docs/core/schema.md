---
title: Schema
description: Declare the fields of a collection, their types, and how each field merges.
---

# Schema

A **schema** describes one collection: its fields and their types, which field is the key, how each field merges, and its indexes. You write it once, in code. TypeScript then knows your records, so a wrong field name is caught as you type, and CairnDB checks every write against it.

## Declare a schema

```ts file=samples/run/schema.ts region=schema
```

Each collection has:

- **`primaryKey`**: the field that holds each record's **key**, the value that names it. It must be a top-level `string` field.
- **`fields`**: each field's name, type and options.
- **`indexes`**: lists of fields that queries can use to find records fast. See [Queries](queries.md#indexes).

:::tip A schema in use must not change

To change it later, add a new version: see [Schema changes](schema-changes.md). While you experiment, delete the database or keep it in memory.

:::

## Write and read typed values

```ts file=samples/run/schema.ts region=insert
```

Each type is written and read as a JavaScript value:

| Type | Holds | Read as | Written as |
|---|---|---|---|
| `string` | text, up to 1 MiB | `string` | `string` |
| `number` | a 64-bit floating-point number, finite | `number` | `number` |
| `integer` | a whole number, 64-bit | `bigint` | `bigint`, or a `number` that is a safe integer |
| `boolean` | `true` or `false` | `boolean` | `boolean` |
| `date` | a moment, in milliseconds since 1970 (UTC) | `bigint` | `bigint`, `number` or `Date` |
| `bytes` | binary data, up to 1 MiB | `Uint8Array` | `Uint8Array` |
| `counter` | a whole number changed by adding | `bigint` | `bigint`, `number` or a decimal string |
| `counter` with `scale` | an exact decimal, such as money | decimal string: `"12.50"` | decimal string, `bigint` or whole `number` |
| `array` | a list of one item type | array | array |
| `object` | nested fields, each with its own type | object | object |

A field with no value reads as `undefined`. Writing `null` to a field removes its value.

### Counters

Use a `counter` for amounts that several devices change, such as stock. It changes only by adding and subtracting (`add`), never by setting. So when two devices each sell one item, the stock goes down by two. A counter always has a value; it starts at 0.

`scale` gives a counter exact decimal places: with `scale: 2`, `"12.50"` is stored as 1250 hundredths. Use it for money. Floating-point counters are not offered, because adding floating-point numbers in a different order can give a different total.

### Sets

An `array` field with the merge rule `set` is a set: each item appears at most once, and you change it with `setAdd` and `setRemove`. When one device adds an item and another removes it at the same time, the item stays. Sets hold `string` or `integer` items, and read in a fixed order.

An `array` without `set` is one value: a change replaces the whole list.

### Nested objects

An `object` field declares its own `fields`, up to 8 levels deep. It takes no `required` or `default`; its fields do. Each nested field merges on its own: two devices that change `supplier.name` and `supplier.country` do not conflict. Query and sort nested fields by their **field path**: `supplier.country`.

## Choose how fields merge

```ts file=samples/run/schema.ts region=rules
```

The **merge rule** (`conflicts`) decides what happens when two devices change a field at the same time:

| Rule | Field types | Result |
|---|---|---|
| `keepBoth` (default) | every type except `counter` | Both values are kept and the record is in conflict until your app resolves it. |
| `lastWins` | every type except `counter` | The later change wins. No conflict. |
| `counter` | `counter` (always) | Every addition counts. No conflict. |
| `set` | `array` of `string` or `integer` | Additions and removals combine. No conflict. |
| `custom:<name>` | every type except `counter` | A function you write chooses the value. See [Conflicts](conflicts.md#write-your-own-merge-rule). |

**Where a field takes its rule from:** its own `conflicts`; else the enclosing object's; else the collection's; else the schema version's (`conflicts` beside `collections` in a version given in `schemas`); else `keepBoth`.

`onDelete` decides what happens when one device deletes a record that another device changed at the same time: `keepBoth` (the default) keeps the record with a delete conflict, `editWins` keeps the record, `deleteWins` deletes it. See [Conflicts](conflicts.md#deleted-on-one-device-changed-on-another).

## Options

Options of a field:

| Name | Type | Default | What it does |
|---|---|---|---|
| `type` | string | (required) | One of the types above. |
| `required` | boolean | `false` | Inserts without a value, and updates that remove it, fail with `required`. |
| `default` | a value of the type | none | The value an insert uses when it leaves the field out, or gives it as `null`. For a counter, the amount it starts with. |
| `conflicts` | merge rule | from the collection | How the field merges. |
| `items` | item type | (required for `array`) | `string`, `number`, `integer`, `boolean`, `date` or `bytes`. |
| `scale` | 0 to 9 | `0` | `counter` only: decimal places. |
| `fields` | object | (required for `object`) | The nested fields. |
| `renamedFrom` | string | none | In a new schema version: the field's old name. See [Schema changes](schema-changes.md). |

Options of a collection's schema:

| Name | Type | Default | What it does |
|---|---|---|---|
| `primaryKey` | string | (required) | The key field, a top-level `string`. |
| `fields` | object | (required) | The fields, by name. |
| `indexes` | list of lists of field paths | none | Indexes for queries: each 1 to 8 fields of type `string`, `number`, `integer`, `boolean`, `date` or `counter`. The primary key always has one. See [Queries](queries.md#indexes). |
| `conflicts` | merge rule | `keepBoth` | The default rule of the collection's fields. |
| `onDelete` | `"keepBoth"`, `"editWins"` or `"deleteWins"` | `"keepBoth"` | A delete against a change made at the same time. |
| `history` | `{ days: n }`, `{ changes: n }`, `"forever"` or `"off"` | `{ days: 90 }` | How far back history reads go. See [Records](records.md#read-a-records-history). |
| `attachments` | boolean or `{ maxSize, conflicts }` | `false` | Lets records keep files. See [Attachments](../attachments.md#options). |
| `local` | boolean | `false` | Keeps the collection's records on this device. See [Local-only collections](local-only.md). |

## Limits

- The `collections` given to `createDatabase` are schema version 1, and a version must never change once a database holds it: editing a field there makes opening fail with [`schemaChangeNotAllowed`](../generated/errors.md#schema-change-not-allowed). Add a new version instead: see [Schema changes](schema-changes.md#from-collections-to-schemas).
- Names of collections and fields: 1 to 64 characters from `a-z`, `A-Z`, `0-9` and `_`, starting with a letter.
- A key is 1 to 512 bytes of text. A key never changes: to "rename" a record, insert a new one and delete the old one.
- Strings may not hold the character U+0000. A `number` must be finite, and a whole number too large for a 64-bit float to hold exactly is refused, never rounded.
- There are no unique indexes: two devices apart could each write the same value. A value that must be unique belongs in the key.
- Collaborative text (`text` fields) is planned (see the [roadmap](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md)). The alpha refuses a `text` field with [`notSupported`](../generated/errors.md#not-supported): use `string` for now.
- Keep a set small: thousands of items, not millions. Every change to a set writes the whole set again, and a record that grows to 1 GB (for some characters, from 167 MB of text) cannot be stored, which stops sync for the database. Keep many items as records of their own collection.
- Files are not a field type. Keep them as [attachments](../attachments.md).
- Arrays, sets, objects and `bytes` cannot be indexed: an index that names one fails with `invalidSchema`.
- A schema that breaks a rule fails with [`invalidSchema`](../generated/errors.md#invalid-schema), and nothing in it is applied. A value that does not fit its field fails with [`invalidValue`](../generated/errors.md#invalid-value).

## Learn more

- [Glossary](../getting-started/glossary.md): the terms these pages use.
- [Schema changes and migrations](schema-changes.md)
- [Data model](../generated/spec/data-model.md), sections 3 to 6, and [Merge rules](../generated/spec/merge-rules.md)
