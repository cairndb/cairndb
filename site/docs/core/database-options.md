---
title: Database options
description: Every option of createDatabase and deleteDatabase, with its default and when to change it.
---

# Database options

Every option of `createDatabase`. The defaults suit most apps: give `name` and `collections`, and come here when you need something else.

In browsers, several tabs can share one database, and the tab that holds it decides the options marked **shared**. Give every tab the same ones.

## The database

| Name | Type | Default | What it does |
|---|---|---|---|
| `name` | string | (required) | The database name: 1 to 64 characters from `a-z`, `0-9`, `-` and `_`, starting with a letter. In browsers it also names the database's storage |
| `collections` | object | none | The collections and their schemas. See [Schema](schema.md) |
| `schemas` | list | none | Instead of `collections`: every schema version, oldest first. See [Schema changes](schema-changes.md) |
| `storage` | `"opfs"`, `"file"` or `"memory"` | browsers: `"opfs"`; Node: `"file"` with a `path`, else `"memory"` | Where the database is kept. `"memory"` is gone when the page or process ends |
| `path` | string | none | Node: the database file |
| `deviceFolder` | string | a per-user folder | Node: where this device's own records are kept, apart from the database file. See [The device folder](../platforms/node.md#the-device-folder) |

## Add-ons

| Name | Type | Default | What it does |
|---|---|---|---|
| `encryption` | from `encryption()`, or `false` | none: the file is plain | Keeps the database file encrypted. See [Encryption at rest](../encryption-at-rest.md). `false` says that the file is plain on purpose, which a database file that syncs needs without encryption |
| `sync` | from `sync()` | none | Syncs the database through a relay. See [Sync](../sync.md) |
| `attachments` | from `attachments()` | none | Lets records keep files. A schema that turns attachments on needs it. See [Attachments](../attachments.md) |

## Your own functions

| Name | Type | Default | What it does |
|---|---|---|---|
| `rules` | object or URL | none | Custom merge rules by name (shared). See [Conflicts](conflicts.md#write-your-own-merge-rule) |
| `migrations` | object or URL | none | Custom migration functions by name (shared). See [Schema changes](schema-changes.md#write-a-migration-function) |
| `functionsBuild` | string | none | A version of your rules and migration functions. Change it whenever they change: opening with a new value tries failed migrations again |
| `keyGenerator` | function or URL | none: a UUIDv7 | Makes the key of a record inserted without one (shared): see [below](#make-your-own-keys) |

A URL names a module that exports the functions. A database in a Worker or worker thread needs a URL, because a function cannot reach it. None of these functions may use the database.

## Finding problems

| Name | Type | Default | What it does |
|---|---|---|---|
| `development` | boolean | `false` | Warns about slow queries (this tab's), and stops the opening when a migration function fails (shared). Never in release builds |
| `requireIndex` | boolean | `false` | Queries with conditions or a sort fail with `noIndex` when no index serves them. In browsers, for this tab's queries. See [Queries](queries.md#indexes) |
| `log` | object | none | A log callback. See [Events and logs](events-and-logs.md) |
| `on` | object | none | Event listeners, connected before the database opens |
| `onListenerError` | function | `reportError`, or `console.error` where there is none | Gets each error thrown by your own functions that the database calls (event listeners, live query listeners, the log callback, `admissionToken`), and the error of a live query that has no error function. The database carries on either way |

## Speed, memory and disk

| Name | Type | Default | What it does |
|---|---|---|---|
| `durability` | `"full"` or `"normal"` | `"full"` | How safe a saved change is (shared): see [below](#trade-safety-for-speed) |
| `cacheSize` | whole number, 0 or more | `2000` | Memory, in KiB, for [pages](../getting-started/glossary.md) of the file that were read (shared). Raise it if your app reads large collections often. `0` keeps only the few pages each read needs |
| `statementCache` | whole number, 0 or more | `128` | How many database commands are kept ready to run again (shared). Raise it if your app writes to many collections in turn. `0` makes every write slower |
| `batchWrites` | whole number, at least 1 | `1000` | About how many changes one batch translates when the database moves to a new schema version with migration steps (shared). Lower it to use less memory or get progress events more often; raise it to finish sooner |
| `checkpoint` | `{ pages, sizeLimit }`, whole numbers, 0 or more | `pages` `1000`, `sizeLimit` none | When recent changes move from the [write-ahead log](../getting-started/glossary.md) into the database file (shared): see [below](#keep-the-write-ahead-log-small) |
| `pageSize` | power of two, 512 to 65536 | `4096` | The size in bytes of the [pages](../getting-started/glossary.md) a **new** file is made of; a file that exists keeps its own. Larger pages can make the file larger: measure with your own records before you change it. With `encryption`, at least 1024, even for a file that already exists |

## Where and how it runs

| Name | Type | Default | What it does |
|---|---|---|---|
| `thread` | `"worker"` or `"main"` | browsers: `"worker"`; Node: `"main"` | A thread of its own, or your app's. See [Web](../platforms/web.md#run-without-a-worker) and [Node](../platforms/node.md#run-in-a-worker-thread) |
| `timeout` | whole number, 1 to 2,147,483,647 | none | How long, in milliseconds, opening and each call may take: see [below](#stop-waiting-after-a-time) |
| `leaveWait` | whole number, 0 to 2,147,483,647 | `60` | Browsers: how long, in milliseconds, a page that goes away stays busy, so that its last writes are stored and another tab takes over at once. When a tab closes in Chromium, more than about 500 gains nothing. `0` turns it off. See [Web](../platforms/web.md#save-as-the-page-goes) |
| `folder` | string | `"cairndb"` | Browsers: the OPFS folder that holds your databases. One or more names separated by `/`, at most 1,024 characters; not `.`, `..`, `.opaque` or `.lock`, and no `\` or `:`. See [Web](../platforms/web.md#choose-the-folder) |
| `opfsRetry` | `{ tries, delay }`, whole numbers | `{ tries: 8, delay: 1000 }` | Browsers: when a tab closes, its Worker can hold the files for a few seconds. Opening tries `tries` times in all (1 to 1000), `delay` milliseconds apart, then fails with [`storage`](../generated/errors.md#storage) |
| `workerUrl` | URL or string; in Node a `file:` URL | next to the package | The address of the package's Worker module, if your bundler moves it: `worker.js`, or in Node `node-worker.js`. In browsers it must be on your page's own origin |
| `wasmUrl` | URL or string; in Node a `file:` URL | next to the package | The address of the default build's WebAssembly file, if your bundler or CDN moves it. With encryption, sync or attachments, give the encryption build's address [to the add-on](../encryption-at-rest/unlock.md#tell-cairndb-where-the-encryption-build-is) instead. In a page or in Node's own thread, the first database opened loads the file and later ones use it, whatever address they give |

## Make your own keys

`keyGenerator` is a synchronous function that gets the collection's name and returns a string. Without it, CairnDB makes a UUIDv7: a random key that starts with the time.

- **Make its keys unique across devices.** If two devices insert the same key, after sync they are one record, their fields merged.
- Its keys are checked like keys you give. An invalid one fails the insert with [`invalidValue`](../generated/errors.md#invalid-value), one in use with [`exists`](../generated/errors.md#exists). If it throws, or returns a promise or something else that is not a string, the insert fails with `invalidValue`.
- As a URL, it names a module that exports `keyGenerator`, or has it as its default export.

## Trade safety for speed

With `durability: "full"`, every change is on the disk before the call that saves it returns. With `"normal"`, the database file no longer waits for the disk at each save.

- **What you may lose:** after a power cut or a crash of the operating system, the changes saved since the last [checkpoint](#keep-the-write-ahead-log-small). The file is never damaged. In Node, a crash of your app alone loses nothing; in browsers, a crash of the browser may count as a power cut.
- **What you gain:** less than you may expect for single writes, because the small file of [write numbers](../getting-started/glossary.md) still waits for the disk at each save. Large transactions gain more: see [Performance](../performance.md).
- **What happens after a loss:** the database takes a new device id when it opens, as a [restored file](copied-databases.md) does. Lost changes to [local-only collections](local-only.md) keep the id, and their write ids are given again to later changes, so a write id you kept from one may then name another change.

Choose `"normal"` only for data you can get again, such as a cache. A database that [syncs](../sync.md) needs `"full"` and fails with [`invalidValue`](../generated/errors.md#invalid-value) otherwise.

## Keep the write-ahead log small

Recent changes go first into the **write-ahead log**, a second file beside the database file (`<path>-wal` in Node), and are copied into the database file from time to time. That copying is a **checkpoint**.

- `pages`: copy once the log holds about this many [pages](../getting-started/glossary.md). `0` copies only when the database closes, so the log grows until then, and with `durability: "normal"` every change since the opening is at risk.
- `sizeLimit`: the size in bytes the log is cut back to once it starts over. Without one, it stays at the largest size it reached.

Lower `pages` or set `sizeLimit` if disk space matters more than write speed.

## Stop waiting after a time

Without `timeout`, calls wait as long as they take. Give one if your app would rather report an error.

- An **open** that takes longer fails with [`databaseLocked`](../generated/errors.md#database-locked): another tab may hold the database, or your app did not answer an `encryption` challenge in time.
- A **call** that takes longer fails with [`storage`](../generated/errors.md#storage). A write may still have been saved, so read before you write it again.
- Every call counts, large imports and moves to a new schema version included, and opening includes creating the collections. Give more time than the longest of them takes. `db.deleteDatabase()` gets its `wait` on top.
- An open that timed out asks your `encryption` challenge or key store nothing more, and lets go of the database once the step it is on ends and any answer your app is still giving settles. Until then, opening again in the same process fails with `databaseLocked`, saying to try again shortly.
- In your app's own thread, a call runs to its end at once, so only opening can take too long.

## Options of `deleteDatabase`

For a database that is not open:

| Name | Type | Default | What it does |
|---|---|---|---|
| `name` | string | (required) | The database name, as given to `createDatabase` |
| `storage` | `"opfs"`, `"file"` or `"memory"` | as in `createDatabase` | Where the database is kept. A database in memory is gone once closed, so there is nothing to delete |
| `path` | string | none | Node: the database file |
| `deviceFolder` | string | the per-user folder | Node: the device folder, if `createDatabase` was given one |
| `folder`, `workerUrl`, `wasmUrl`, `opfsRetry` | as in `createDatabase` | as in `createDatabase` | Browsers: give the same `folder` the database was opened with. Deleting always uses the default build, so `wasmUrl` is its address, for an encrypted database too |

## Learn more

- [Database](database.md)
- [Glossary](../getting-started/glossary.md)
- [Storage specification, sections 3 and 4.5](../generated/spec/storage.md#3-the-sqlite-database): what `durability` and the other file settings change
