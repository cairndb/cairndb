---
title: Quickstart
---

# Quickstart

Install CairnDB, open a database, store records, query them once and keep a query up to date. The same code runs in browsers and in Node 22.18 or later.

The code on this page is the README's quickstart, which a test runs as written in Node, and in Chromium, Firefox and WebKit (WebKit on Linux; it is skipped on Windows, and Safari itself is not tested yet).

## Install

:::note Not published yet
The alpha is not on npm yet: the install commands on these pages work once it is published. Until then, build the packages from the [repository](https://github.com/cairndb/cairndb).
:::

```sh
npm install cairndb@alpha
```

CairnDB has no other dependencies. The package holds the database itself, compiled to WebAssembly, and its TypeScript types.

**With Vite** (most web apps): the database runs in a module Worker, so set the Worker format in `vite.config.ts`:

```ts file=samples/types/vite.config.ts region=vite
```

## Open a database and store records

```ts readme="Store data"
```

- `createDatabase` opens the database named `shop`, or creates it the first time. A **database** holds collections; a **collection** holds records of one kind, like a table.
- The **schema** declares each field and its type. TypeScript takes the record types from it, so `db.collections.products.insert` checks your fields as you type.
- `stock` is a **counter**: devices change it only by adding and subtracting, so sales made on two devices both count once devices sync (sync is planned: see the [roadmap](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md)).
- `add` changes a counter by an amount: here, one sale.

**Changing the schema later.** The `collections` you give become **schema version 1** of the database, and a version must never change once a database holds it. If you edit a field and reload, opening fails with [`schemaChangeNotAllowed`](../generated/errors.md#schema-change-not-allowed). While you experiment, [delete the database](../core/database.md#delete-a-database) (or use `storage: "memory"`); once real data exists, add a new schema version: see [Schema changes](../core/schema-changes.md).

**Where the data lives.** In browsers, in the origin private file system (OPFS), so it is still there after a reload; that is why the code inserts the records only when the collection is empty. In Node, in memory, unless you give a file `path`. See [Web](../platforms/web.md) and [Node](../platforms/node.md).

## Query records

```ts readme="Query data once"
```

`find` takes a **query**: conditions in `where`, an order in `sort`. `exec()` runs it once and gives the records. See [Queries](../core/queries.md).

## Keep a query up to date

```ts readme="Observe a query"
```

`subscribe` turns the query into a **live query**: your function gets the result now, and again after each change that alters it. See [Live queries](../core/live-queries.md).

## Resolve a conflict

```ts readme="Resolve a conflict"
```

When two devices change the same field at the same time, CairnDB keeps both values and marks the record as **in conflict**. Your app reads both and writes the one to keep. Sync between devices is planned, so this code makes two devices in a test with `cairndb/testing` and exchanges their changes in the same process. See [Conflicts](../core/conflicts.md) and [Test your app](../core/testing.md).

## Use it in React

```sh
npm install @cairndb/react@alpha
```

```tsx readme="Use it in React"
```

`useQuery` is a live query as a hook: the component renders again only when the result changes. See [React](../integrations/react.md).

## Next steps

- [Concepts](concepts.md): local-first, merging and conflicts, in plain words.
- [Schema](../core/schema.md): every field type and option.
- [Is CairnDB right for you?](right-for-you.md)
