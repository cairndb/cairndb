---
title: Collections and writes
description: Insert, change and delete records, one at a time or many at once.
---

# Collections and writes

A **collection** is a group of records of the same kind, like a table: `products`, `orders`. Its methods insert, change and delete records. Every write is checked against the collection's [schema](schema.md) and stored on the device at once, with or without a network.

You reach a collection as `db.collections.products`, or by name with `db.collection("products")`.

The examples on this page use this database:

```ts file=samples/run/writes.ts region=open
```

## Insert a record

```ts file=samples/run/writes.ts region=insert
```

`insert` stores a new record and returns its **key**. Give the key yourself when your app has a natural one. Otherwise leave it out, and CairnDB makes a unique one: a UUIDv7, which starts with the time, so records made close together sort close together. You can also [make keys your own way](database-options.md#make-your-own-keys).

A field you leave out, or give as `null`, gets its `default` from the [schema](schema.md), if it has one. An insert fails with:

- [`exists`](../generated/errors.md#exists), if the key is already there;
- [`required`](../generated/errors.md#required), if a `required` field with no `default` is left out;
- [`invalidValue`](../generated/errors.md#invalid-value), if a value does not fit its field, or a counter or a set is `null`.

## Read a record by its key

```ts file=samples/run/writes.ts region=get
```

`get` gives the record, or `undefined`. To find records by their values, use a [query](queries.md).

## Change fields

```ts file=samples/run/writes.ts region=update
```

`update` changes only the fields you give; the others keep their values. `null` removes a field's value. A nested field can be given as an object (`{ supplier: { country: "JP" } }`) or by its path (`{ "supplier.country": "JP" }`).

Updating a record that does not exist fails with [`notFound`](../generated/errors.md#not-found). The key, counters and sets cannot be changed with `update`.

## Add to a counter

```ts file=samples/run/writes.ts region=counter
```

`add` adds an amount to a counter; a negative amount subtracts. For a counter with a `scale`, give a decimal string such as `"-2.50"`.

## Add to and remove from a set

```ts file=samples/run/writes.ts region=set
```

## Insert or update

```ts file=samples/run/writes.ts region=upsert
```

`upsert` inserts the record if no record has its key. Otherwise it changes the fields it gives, like `update`. It needs the key. Counters and sets cannot be given for a record that exists.

## Delete a record

```ts file=samples/run/writes.ts region=delete
```

A deleted record is gone from reads and queries. CairnDB keeps a small marker of the delete, so that other devices learn of it when they [sync](../sync.md). You can insert the same key again later: it starts a new record, with nothing carried over.

## Write many records at once

```ts file=samples/run/writes.ts region=bulk
```

`bulkInsert`, `bulkUpsert` and `bulkDelete` write a list in one transaction and give **one result per item**: `{ ok: true, key }`, or `{ ok: false, error }` for an item that failed a check. An item that fails is left out; the others are stored together. Only a failure of the storage itself fails the whole call, and then nothing is stored.

## Methods

| Method | What it does |
|---|---|
| `insert(record, { attachments }?)` | Stores a new record, with [files](../attachments.md#put-files-in-a-transaction) if given; returns its key. |
| `get(key)` | The record, or `undefined`. |
| `update(key, fields)` | Changes the fields given. |
| `upsert(record)` | Inserts, or changes the fields given if the key exists; returns the key. |
| `delete(key)` | Deletes the record. |
| `add(key, field, amount)` | Adds to a counter. |
| `setAdd(key, field, value)`, `setRemove(key, field, value)` | Adds a value to a set, or removes it. |
| `bulkInsert(records)`, `bulkUpsert(records)`, `bulkDelete(keys)` | Many writes in one transaction, one result per item. |
| `find(query)`, `findOne(query)`, `count(query)` | Queries. See [Queries](queries.md). |
| `resolve(key, field, value)`, `resolveDelete(key, keep)`, `conflicts(key)` | Conflicts. See [Conflicts](conflicts.md). |
| `history(key)` | The record's changes. See [Records](records.md#read-a-records-history). |
| `putAttachment`, `readAttachment`, `attachments`, `removeAttachment` and others | Files kept with records. See [Attachments](../attachments.md). |
| `restore(key, field, write)` | Sets a field back to the value a write in its history gave it. See [Records](records.md#restore-an-old-value). |

## Limits

- Every write is checked against the schema: a field the schema does not have, or a value of the wrong type, fails with [`invalidValue`](../generated/errors.md#invalid-value), and nothing is written.
- A counter total that would no longer fit 64 bits on this device fails with [`counterOverflow`](../generated/errors.md#counter-overflow).
- A value with arrays and objects nested more than 64 levels deep, or one that contains itself, fails with [`invalidValue`](../generated/errors.md#invalid-value). So does a call that holds more than a million values in all, counting a value held in two places twice: a bulk write or a transaction counts as one call.
- The writes of a transaction, and so of a bulk write, to collections that sync (every collection but [local-only](local-only.md) ones) may take at most 4 MiB less 64 bytes (4,194,240 bytes) once CairnDB has encoded them; a larger one fails with [`invalidValue`](../generated/errors.md#invalid-value), and nothing is written. Split it into smaller ones. A single insert or update must fit too, so one write cannot give a record more than that.
- Two devices that insert the same key without seeing each other's insert do not fail: once they [sync](../sync.md), the two records merge field by field. If your app wants two separate records, let CairnDB make the keys.

## Learn more

- [Glossary](../getting-started/glossary.md): the terms these pages use.
- [Transactions](transactions.md): several writes as one.
- [Data model, sections 5 and 11](../generated/spec/data-model.md#11-upsert-and-bulk-writes)
