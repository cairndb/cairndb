---
title: Records
description: Read records, their conflicts and their history, and bring an old value back.
---

# Records

A **record** is one entry in a collection: its key and a value for each field that has one. Reads (`get`, `find`, `findOne`, live queries) give records as plain JavaScript objects, with a few extra properties for [conflicts](conflicts.md). Each record also keeps a **history** of the changes made to it.

The examples on this page use this collection:

```ts file=samples/run/records.ts region=open
```

## Read a record

```ts file=samples/run/records.ts region=read
```

- Each field with a value is an own property of the object, so you can spread or serialise the record.
- A field with no value is `undefined`; it is not a property at all. Counters and sets always have a value.
- Values come in the types of the [schema](schema.md#write-and-read-typed-values): `bigint` for integers, dates and counters, a decimal string for a counter with a `scale`, `Uint8Array` for bytes.
- In TypeScript, reads give records of the type `RecordOf`, built from the collection's schema.
- A record is a snapshot. Changing its properties changes nothing in the database: write with the collection's methods.

## Read a record's conflicts

Besides its fields, every record you read has:

| Property or method | What it gives or does |
|---|---|
| `inConflict` | `true` while the record has an open conflict on any field, on an [attachment](../attachments.md#resolve-a-conflict), or a delete conflict. |
| `conflicts` | The open field conflicts, by field path: each with `base`, `versions` and `provisional`. Empty when there are none. |
| `deleteConflict` | The open delete conflict, if any: the deletes, with their device and time. |
| `resolve(field, value)` | Resolves a field's conflict. |
| `resolveDelete(keep)` | Resolves the delete conflict. |

These are not own properties, so spreading a record leaves them out. A field named like one of them hides it; use the collection's `resolve`, `resolveDelete` and `conflicts(key)` then. See [Conflicts](conflicts.md).

## Read a record's history

```ts file=samples/run/records.ts region=history
```

`history(key)` gives the record's changes, oldest first. An insert sets every field of the record, so its entry also lists the fields you left out, set to `undefined`. Each entry has:

| Name | What it holds |
|---|---|
| `kind` | `insert`, `update`, `delete`, `resolve`, or `keep` (a deleted record kept by `resolveDelete(true)`). |
| `changes` | The fields changed: for each, `op` (`set`, `add`, `setAdd` or `setRemove`) and `value`. |
| `attachments` | The [attachments](../attachments.md) the write put, by id, with their type, size and hash, and `null` for each it removed; left out when there are none. History keeps no files, so `restore` does not bring one back. |
| `time` | When, in milliseconds since 1970, by the clock of the device that made the change. |
| `device` | The id of the device that made it. |
| `author` | Who made it. `undefined` until shared spaces, which are planned ([roadmap](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md)). |
| `write` | The change's id: its device and that device's number for it. |

The collection's `history` setting decides how far back reads go: by default, 90 days. `{ changes: n }` keeps the last *n* changes of each record, `"forever"` all, `"off"` none.

## Restore an old value

```ts file=samples/run/records.ts region=restore
```

`restore(key, field, write)` sets one field back to the value that a write in its history gave it. It is a new, ordinary write, and it shows in the history like any other: it does not undo the writes in between, and it can conflict with a write another device made at the same time. In a [transaction](transactions.md), use `tx.products.restore`.

- Any write of the record can be restored, even one that the `history` setting no longer shows.
- Counters and sets cannot be restored: restoring one fails with [`invalidValue`](../generated/errors.md#invalid-value).
- A record that does not exist, or a write that did not set that field of it, fails with [`notFound`](../generated/errors.md#not-found).
- Restoring "no value" to a `required` field fails with [`required`](../generated/errors.md#required).

## Limits

- The `history` setting hides old entries from reads, but does not free space yet: the database keeps every change, because merging with another device may still need it. The alpha has no way to remove old changes.
- **Each write of a long text stores the whole text again.** So save it when the person pauses, not every few seconds: in a test, 4 writes for each journal entry instead of 30 made the file six times smaller.

## Learn more

- [Glossary](../getting-started/glossary.md): the terms these pages use.
- [Data model, section 8](../generated/spec/data-model.md#8-history): history, and restoring a value (section 8.3).
