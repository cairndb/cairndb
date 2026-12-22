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

## Tell CairnDB where its files are

```ts file=samples/types/web.ts region=place
```

The package finds its Worker module and its WebAssembly file next to its own JavaScript. If your bundler puts them elsewhere, give their addresses:

- `workerUrl` for the Worker module, `worker.js` in the package's `dist` folder. It loads the files beside it, so serve the whole `dist` folder at that place. It must be on your page's own origin: a browser does not start a Worker module from another site.
- `wasmUrl` for the WebAssembly file, `dist/wasm/cairndb_wasm_bg.wasm`. It may come from another server, such as a CDN (a content delivery network), that allows your origin to fetch it. CairnDB does not check that the file is unchanged, and the file runs with your data and the database's keys: a changed file can read them and send them anywhere. With [encryption at rest](../encryption-at-rest.md#tell-cairndb-where-the-encryption-build-is), [sync](../sync.md) or [attachments](../attachments.md), the encryption build is used instead: its address goes to `encryption({ wasmUrl })`, or without encryption to `sync` or `attachments`.

A relative address is read against the page's address. A Worker module that cannot be started or loaded, or a WebAssembly file that is missing, makes opening fail with [`storage`](../generated/errors.md#storage). Load these files only from your own site, or from a server you trust as much as your own.

`folder` is the OPFS folder that holds your databases, each in a folder named after it: one or more names separated by `/`, `"cairndb"` by default. Give one if your app keeps its own files in OPFS, and keep that folder for CairnDB alone: deleting a database removes the database's own folder inside it only when nothing else is left there. Databases with the same name in two folders are two databases. Give the same `folder` to `deleteDatabase`, and to the [encryption copies](../encryption-at-rest.md#change-the-secret-or-turn-encryption-on-or-off).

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

## Run without a Worker

```ts file=samples/types/web.ts region=main-thread
```

With `thread: "main"`, the database runs in the page itself, with no Worker, for tests and for pages that cannot start one. It must be kept in memory: OPFS can be written only from a Worker, so `storage: "opfs"` fails with [`invalidValue`](../generated/errors.md#invalid-value). Such a database is the tab's alone. Its reads and writes run on the page's thread, so a large one can make the page pause. Custom rules and migration functions can be given as functions, as in Node.

## Limits

- OPFS needs a **secure context**: a page served over `https`, or from `localhost`.
- The browser needs OPFS, Web Locks and `BroadcastChannel`. CairnDB is tested in Chromium, Firefox and WebKit through Playwright. **Safari itself is not tested yet**, nor are Safari's web views.
- The browser may clear a site's storage when the device runs short of space, unless the site asked for persistent storage with `navigator.storage.persist()`.
- A tab can delete a database only while no other tab has it open: otherwise [`databaseLocked`](../generated/errors.md#database-locked). A tab that has just opened the database waits up to 5 seconds to learn whether another tab holds it (`db.deleteDatabase({ wait })` sets another time, in milliseconds); if no tab answers in that time, deleting fails with `databaseLocked` too.
- A tab whose database is held by a tab that stopped answering (for example one the browser froze) waits for it without end, unless you give `timeout`: then opening fails with `databaseLocked`, and a read or write with [`storage`](../generated/errors.md#storage). `db.deleteDatabase()` gets its `wait` on top of `timeout`.
- When a tab closes, its Worker can hold the database's files for a few seconds. Another tab's open tries 8 times in all, one second apart, then fails with [`storage`](../generated/errors.md#storage). `opfsRetry: { tries, delay }` changes either.
- The package's JavaScript and WebAssembly come to about 0.9 MB compressed (gzip), almost all of it the database compiled to WebAssembly. With [encryption at rest](../encryption-at-rest.md), [sync](../sync.md) or [attachments](../attachments.md), they come to about 1.5 MB.

## Learn more

- [Glossary](../getting-started/glossary.md): the terms these pages use.
- [Node](node.md)
- [The npm package's guide](https://github.com/cairndb/cairndb/blob/main/bindings/js/README.md)
