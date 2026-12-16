---
title: Web
---

# Web

In browsers, CairnDB keeps each database in the **origin private file system** (OPFS), storage the browser gives each site, so data is still there after a reload or a restart. The database runs in a Web Worker, off the page's main thread, and the tabs of one site share it.

## Set up your bundler

```ts file=samples/types/vite.config.ts region=vite
```

The `cairndb` package starts its Worker as a module Worker. With Vite, set `worker.format` to `"es"`. Other bundlers that understand `new Worker(new URL(..., import.meta.url), { type: "module" })` need nothing more.

Then open the database as in the [quickstart](../getting-started/quickstart.md). In browsers, `storage` defaults to `"opfs"`.

## Tabs share one database

When several tabs of your site open the same database, one tab's Worker holds it and the others send their reads and writes to it. A write in one tab reaches the live queries of every tab. When the holding tab closes, another takes over, without losing or repeating a write, and live queries carry on.

Each tab keeps its own `requireIndex` and `development` options for the queries it makes, whichever tab holds the database, and only that tab gets the `slowQuery` warnings of its queries. Change them with `db.setQueryOptions`. The tab that holds the database decides the rest: its custom rules and migration functions, whether a failing migration function stops the database from opening, and which log entries are made. So give every tab the same `createDatabase` options. With [encryption at rest](../encryption-at-rest.md), each tab also checks its own `encryption` when it opens: a wrong secret fails that tab's open.

## Custom rules and migrations

```ts file=samples/types/web.ts region=rules
```

Your page cannot pass functions to the database's Worker, so custom merge rules and migration functions come as a **module**: give the URL of a JavaScript module the browser can load, which the Worker imports. It exports `rules` (or `migrations` for migration functions):

```js file=samples/types/public/rules.js region=module
```

With Vite, put the file in the `public` folder, so it is served as it is. Every tab must give the same module.

## Keep a database in memory

```ts file=samples/types/web.ts region=memory
```

A database with `storage: "memory"` lives in the tab's memory and is gone when the tab closes. Use it for previews and tests.

## Limits

- OPFS needs a **secure context**: a page served over `https`, or from `localhost`.
- The browser needs OPFS, Web Locks and `BroadcastChannel`. CairnDB is tested in Chromium, Firefox and WebKit through Playwright. **Safari itself is not tested yet**, nor are Safari's web views.
- The browser may clear a site's storage when the device runs short of space, unless the site asked for persistent storage with `navigator.storage.persist()`.
- A tab can delete a database only while no other tab has it open: otherwise [`databaseLocked`](../generated/errors.md#database-locked). A tab that has just opened the database waits up to 5 seconds to learn whether another tab holds it; if no tab answers in that time, deleting fails with `databaseLocked` too.
- The package's JavaScript and WebAssembly come to about 0.8 MB compressed (gzip), almost all of it the database compiled to WebAssembly.

## Learn more

- [Glossary](../getting-started/glossary.md): the terms these pages use.
- [Node](node.md)
- [The npm package's guide](https://github.com/cairndb/cairndb/blob/main/bindings/js/README.md)
