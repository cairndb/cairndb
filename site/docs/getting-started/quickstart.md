---
title: Quickstart
description: Install CairnDB, store records, query them and keep a query up to date, in the browser or in Node.
---

# Quickstart

In a few minutes you will open a database, store records, query them, and keep a query up to date. The same code runs in browsers and in Node 22.18 or later.

## 1. Install

:::note Not published yet

The alpha is not on npm yet: the install commands on these pages work once it is published. Until then, build the packages from the [repository](https://github.com/cairndb/cairndb#install) and install the files you built.

:::

<tabs>
<tab label="npm">

```sh
npm install cairndb@alpha
```

</tab>
<tab label="pnpm">

```sh
pnpm add cairndb@alpha
```

</tab>
<tab label="yarn">

```sh
yarn add cairndb@alpha
```

</tab>
</tabs>

With **Vite**, also set the Worker format, because the database runs in a module Worker:

```ts file=samples/types/vite.config.ts region=vite title="vite.config.ts"
```

Other bundlers, and Node, need no setting. See [Web](../platforms/web.md#set-up-your-bundler).

## 2. Open a database and store records

```ts readme="Store data"
```

- `createDatabase` opens the database named `shop`, or creates it the first time.
- `products` is a **collection**: a group of records of one kind, like a table.
- Its **schema** lists the fields and their types. TypeScript takes your record types from it, so a wrong field is caught as you type.
- `stock` is a **counter**. Devices only add to it and subtract from it, so when two devices each sell one, both sales count once they [sync](../sync.md).

**Where is the data?** In a browser, in storage the browser keeps for your site, so it is still there after a reload. In Node, in memory, unless you give a file `path`: see [Node](../platforms/node.md).

:::tip Changing the schema while you try things

A schema that a database already uses must not change: if you edit a field and reload, opening fails with [`schemaChangeNotAllowed`](../generated/errors.md#schema-change-not-allowed). While you experiment, use `storage: "memory"` or [delete the database](../core/database.md#delete-a-database). Once real data exists, [add a new schema version](../core/schema-changes.md).

:::

## 3. Query records

```ts readme="Query data once"
```

`where` holds the conditions and `sort` the order. `exec()` runs the query once and gives the records. See [Queries](../core/queries.md).

## 4. Keep a query up to date

```ts readme="Observe a query"
```

With `subscribe` instead of `exec`, your function gets the result now, and again after each change that alters it. See [Live queries](../core/live-queries.md).

## 5. Use it in React

```sh
npm install @cairndb/react@alpha
```

```tsx readme="Use it in React"
```

`useQuery` is a live query as a hook: the component renders again only when the result changes. See [React](../integrations/react.md).

## 6. Resolve a conflict

Two devices can rename the same product while both are offline. CairnDB then keeps **both** names, marks the record as **in conflict**, and lets your app choose.

You can try this without a relay: `cairndb/testing` makes two devices in one program and exchanges their changes.

```ts readme="Resolve a conflict"
```

See [Conflicts](../core/conflicts.md) and [Test your app](../core/testing.md).

## Next steps

- [Concepts](concepts.md): how devices merge their changes, with pictures.
- [Schema](../core/schema.md): every field type and option.
- [Sync two devices](../sync/first-sync.md): run a relay on your computer and sync through it.
- [Is CairnDB right for you?](right-for-you.md)

A test runs this page's code as written, in Node and in Chromium, Firefox and WebKit. Safari itself is not tested yet.
