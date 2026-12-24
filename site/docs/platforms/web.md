---
title: Web
description: Run CairnDB in the browser, with its data in the site's private storage and one database for all tabs.
---

# Web

In browsers, CairnDB keeps each database in the **origin private file system** (OPFS), storage the browser gives each site, so data is still there after a reload or a restart. The database runs in a Web Worker, off the page's main thread, so your page stays responsive.

## Set up your bundler

With Vite, set the Worker format to `"es"`, because the package starts a module Worker:

```ts file=samples/types/vite.config.ts region=vite title="vite.config.ts"
```

Other bundlers that understand `new Worker(new URL(..., import.meta.url), { type: "module" })` need nothing. Then open the database as in the [quickstart](../getting-started/quickstart.md): `storage` is `"opfs"` by default.

## Tabs share one database

![A product added in tab B goes to the Worker of tab A, which holds the one database for all tabs. The product then appears in the lists of both tabs.](../img/tabs.svg)

When several tabs of your site open the same database, one tab's Worker holds it, and the others send their reads and writes to it. A write in one tab reaches the live queries of every tab. When the holding tab closes, another takes over, without losing or repeating a write, and live queries carry on. You write no code for this. Here is the [to-do example](https://github.com/cairndb/cairndb/tree/main/examples/react-todo) in two tabs:

![A recording of a to-do list open in two tabs, side by side. An item added in tab A appears in tab B, an item added in tab B appears in tab A, and ticking an item in one tab ticks it in the other.](../img/two-tabs.webp)

**Give every tab the same `createDatabase` options.** The tab that holds the database decides most of them: its custom rules and migration functions, whether a failing migration function stops the opening, and which log entries are made. Each tab keeps its own `requireIndex` and `development` for its own queries, and gives its own [`encryption`](../encryption-at-rest/unlock.md#in-several-tabs).

## Save as the page goes

A page may be left at any moment, so save as the user works. To save a last change, such as a draft, write it when the page is hidden:

```ts
document.addEventListener("visibilitychange", () => {
  if (document.visibilityState === "hidden") saveDraft();
});
```

- **Use `visibilitychange`, not `pagehide`.** It also comes when the user switches to another tab or app, after which a phone may end the page without another event.
- **Write once, and at once.** Make one write in the listener itself, or one [transaction](../core/transactions.md) for several changes: each write takes its own time, and several can take longer than the page has. Nothing after an `await` for the database runs in a page that is gone.
- **What you can rely on:** as a page is closed or left, CairnDB closes its databases after your `visibilitychange` listeners have run, and after the `pagehide` listeners you added while the page was visible. A `pagehide` listener added while the page is hidden runs too late, and its writes are refused. The other writes are stored if they finish within `leaveWait`, 60 ms by default. No browser promises this time, so a large write can still be lost. It is never stored in part. When a tab closes, Firefox may also stop one listener halfway, and what it saves is then lost.
- **What it costs:** the page stays busy for `leaveWait` as it goes, but only if a write is not stored yet, or other tabs use the database that this tab holds. [`leaveWait`](../core/database-options.md#where-and-how-it-runs) changes the time, and `0` turns it off: other tabs may then wait for seconds before one takes over. More than about 500 ms gains nothing when a tab closes in Chromium, which ends the page by then. Each frame of the page, from the same site, that opens a database adds its own time.
- **When the page may come back:** a page that the browser puts in its back/forward cache keeps its databases open.

## Ask for storage that stays

A browser may clear a site's storage when the device runs short of space. Ask it not to:

```ts file=samples/types/web.ts region=persist
```

The browser may say no, so keep important data on a second device with [sync](../sync.md) too.

## Custom rules and migrations

```ts file=samples/types/web.ts region=rules
```

Your page cannot pass functions to the database's Worker, so custom merge rules and migration functions come as a **module**. Give the URL of a JavaScript module that exports `rules` (or `migrations`):

```js file=samples/types/public/rules.js region=module title="public/rules.js"
```

With Vite, put the file in the `public` folder, so that it is served as it is.

## Tell CairnDB where its files are

```ts file=samples/types/web.ts region=place
```

The package finds its Worker and its WebAssembly file next to its own JavaScript. If your bundler puts them elsewhere, give their addresses:

| Option | The file | Where it may be |
|---|---|---|
| `workerUrl` | `worker.js` in the package's `dist` folder. It loads the files beside it, so serve the whole folder there | on your page's own origin only |
| `wasmUrl` | `dist/wasm/cairndb_wasm_bg.wasm` | also on another server, such as a CDN, that allows your origin to fetch it |

- **Load them only from a server you trust as much as your own.** CairnDB does not check that the files are unchanged, and they run with your data and the database's keys: a changed file can read them and send them anywhere.
- With encryption, sync or attachments, the encryption build is used instead: give its address [to the add-on](../encryption-at-rest/unlock.md#tell-cairndb-where-the-encryption-build-is).
- A relative address is read against the page's address. A file that is missing or cannot be loaded makes opening fail with [`storage`](../generated/errors.md#storage).

### Choose the folder

`folder` is the OPFS folder that holds your databases, `"cairndb"` by default, each in a folder named after it. Give one if your app keeps its own files in OPFS, and keep that folder for CairnDB alone. Databases with the same name in two folders are two databases. Give the same `folder` to `deleteDatabase`, and to the calls that [change the encryption](../encryption-at-rest.md#change-the-secret).

## Run without a Worker

```ts file=samples/types/web.ts region=main-thread
```

With `thread: "main"`, the database runs in the page itself, for tests and for pages that cannot start a Worker. It must be in memory: OPFS can be written only from a Worker, so `storage: "opfs"` fails with [`invalidValue`](../generated/errors.md#invalid-value). It is this tab's alone, and a large read or write can make the page pause. Custom rules and migrations can be functions, as in Node. A database that [syncs](../sync.md) needs the Worker: with `sync`, it fails with `invalidValue`.

## Download size

| Your app imports | Compressed with brotli | With gzip |
|---|---|---|
| `cairndb` | about 680 KB | about 850 KB |
| also [sync](../sync.md), [encryption at rest](../encryption-at-rest.md) or [attachments](../attachments.md) | about 1.1 MB | about 1.45 MB |

Nearly all of it is one WebAssembly file, which holds the database engine. A browser downloads one build, never both, and needs it once per version of your app.

- **Compress it.** Serve `.wasm` files with brotli, and with the type `application/wasm`, so that the browser compiles the file while it downloads. Some hosts compress only text by default: look for `content-encoding: br` on the `.wasm` response.
- **Cache it for good.** Bundlers put a hash in the file's name, so send `Cache-Control: public, max-age=31536000, immutable`.
- **Start it early.** If the first screen needs data, call `createDatabase` as soon as your app starts, not when a component first asks for a record.

## Limits

- **The page must be served over `https`, or from `localhost`.** OPFS needs it.
- **The browser needs OPFS, Web Locks and `BroadcastChannel`.** CairnDB is tested in Chromium, Firefox and WebKit through Playwright. Safari itself is not tested yet, nor are web views in apps.
- A tab whose database is held by a tab that stopped answering, for example one the browser froze, waits without end, unless you give a [`timeout`](../core/database-options.md#stop-waiting-after-a-time).
- When a tab ends without closing its database, as in a crash, its Worker can hold the files for a few seconds. Another tab's open tries 8 times, one second apart, then fails with [`storage`](../generated/errors.md#storage). `opfsRetry` changes either.
- A tab can [delete a database](../core/database.md#delete-a-database) only while no other tab has it open.

## Learn more

- [React](../integrations/react.md)
- [Node](node.md)
- [Glossary](../getting-started/glossary.md)
- [The npm package's guide](https://github.com/cairndb/cairndb/blob/main/bindings/js/README.md)
