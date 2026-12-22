---
title: Live queries
description: Keep a result up to date as data changes, in every tab.
---

# Live queries

A **live query** is a query that keeps its result up to date. Your function gets the result as soon as it is ready, then again each time a change alters it. So you never have to read again after a write: wherever the change came from, what your app shows follows.

![A write takes one matcha from the stock. The database works out the new result, and matcha appears in the list of products to reorder.](../img/live-query.svg)

The examples on this page use this collection:

```ts file=samples/run/live.ts region=open
```

## Run a live query

```ts file=samples/run/live.ts region=subscribe
```

Any `find`, `findOne` or `count` becomes live with `subscribe` instead of `exec`. Your function is called:

- once with the first result, as soon as it is ready;
- again after each committed change that alters the result: records added or removed, a different order, a changed value, or a changed conflict. A change that leaves the result as it was gives no call.

A [transaction](transactions.md) gives at most one call, however many records it changes. In browsers, a write in one tab reaches the live queries of [every tab](../platforms/web.md#tabs-share-one-database) of the same site. With [sync](../sync.md), so does a write on another device.

## See what changed

```ts file=samples/run/live.ts region=changes
```

A live `find` also passes the **live changes** since the result before, each a `LiveChange`: `added` and `changed` records with their position, `removed` keys, and `moved` keys with their old and new positions. Use them to update a long list without redrawing it. The first call lists every record as `added`.

## Count live

```ts file=samples/run/live.ts region=count
```

## Handle errors

```ts file=samples/run/live.ts region=error
```

The second function gets the error when the query is not valid, or stops being valid (for example after a schema change removes a field it uses). The live query has then ended. Without an error function, the error is reported: in browsers through `reportError`, as an uncaught error; in Node with `console.error`.

Closing the database ends every live query too. Each error function gets a [`databaseClosed`](../generated/errors.md#database-closed) error; a live query without one ends quietly.

## Stop a live query

```ts file=samples/run/live.ts region=unsubscribe
```

`subscribe` returns a `LiveQuery`; its `unsubscribe()` stops it. Stop a live query when its result is no longer shown: each running live query runs again after each change that can affect it.

## Limits

- A live query runs again in full after each change that may alter its result. Keep live queries on indexed fields, and few at a time on large collections. See [Performance](../performance.md).
- A live `find` result has no `cursor`. To page, take cursors from a one-time `find`.

## Learn more

- [Glossary](../getting-started/glossary.md): the terms these pages use.
- [React](../integrations/react.md): hooks that share one live query between components that ask for the same query.
- [Query format, section 11](../generated/spec/query.md#11-live-queries): live queries.
