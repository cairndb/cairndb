---
title: Transactions
---

# Transactions

A **transaction** stores several changes together: all of them, or none. Use one when changes belong together, such as an order and the stock it takes, so that no reader and no other device ever sees one without the other.

The examples on this page use this database:

```ts file=samples/run/transactions.ts region=open
```

## Write several changes as one

```ts file=samples/run/transactions.ts region=transaction
```

`db.transaction` calls your function with `tx`, which has every collection of the database (`tx.products`, or `tx.collection("products")` for a collection TypeScript does not know, as with `schemas`). Each write on `tx` is listed, not run; when your function returns, CairnDB stores them all as one transaction. The promise resolves with one result per write, in order: the key of an insert or upsert, the list of results of a bulk write, else `undefined`.

The writes on `tx` are the same as a collection's: `insert`, `upsert`, `update`, `delete`, `add`, `setAdd`, `setRemove`, the bulk writes, `resolve`, `resolveDelete` and `restore`, and for [attachments](../attachments.md#put-files-in-a-transaction) `putAttachment`, `removeAttachment` and `resolveAttachment`.

## Get typed results

```ts file=samples/run/transactions.ts region=typed
```

A transaction whose function returns nothing, as in the first example, resolves with results of a general type: each can be a key, a list of bulk results or `undefined`, so TypeScript makes you check which. To get exact types, return a list of the writes you want results for. Each write on `tx` returns a value that stands for its result; the transaction then resolves with just those results, in the order of your list, each with its own type: `string` for an insert or upsert, a list of results for a bulk write, `undefined` for the others. Writes you leave out of the list are still stored.

A returned list that holds a write must hold only writes of this transaction (each a `TransactionWrite`): anything else in it (another value, or a write of another transaction) fails with [`invalidValue`](../generated/errors.md#invalid-value), and nothing is stored. A list with no write in it is ignored, and the transaction resolves with every write's result.

## All or nothing

```ts file=samples/run/transactions.ts region=all-or-nothing
```

If any write fails, none is stored, and the promise rejects with the first failing write's error, whose message names its place in the list.

One exception: inside a transaction, a bulk write's items that fail a check are left out, as they are outside one, and the transaction still commits. See [Collections and writes](collections.md#write-many-records-at-once).

## Limits

- Your function must be **synchronous**: it lists the writes and returns. An `async` function fails with [`invalidValue`](../generated/errors.md#invalid-value).
- You cannot read inside a transaction yet. Read before it, then list the writes.
- Every single write outside a transaction is a transaction of its own.
- The writes of a transaction to collections that sync (every collection but [local-only](local-only.md) ones) may take at most 4 MiB less 64 bytes (4,194,240 bytes) once CairnDB has encoded them, so that other devices can take them in when sync comes. A larger one fails with [`invalidValue`](../generated/errors.md#invalid-value), and nothing is stored: split it into smaller transactions. A single insert or update must fit too, so one write cannot give a record more than that.

## Learn more

- [Glossary](../getting-started/glossary.md): the terms these pages use.
- [Live queries](live-queries.md): one transaction gives at most one update to each live query.
- [Storage, section 5.1](../generated/spec/storage.md#51-transactions): how transactions are stored.
