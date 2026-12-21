---
title: Database
---

# Database

A **database** is everything your app keeps on this device under one name: its collections and their records. You open it with `createDatabase`, use it through its collections, and close it when you are done.

## Open a database

```ts file=samples/run/database.ts region=open
```

`createDatabase` opens the database named `shop`, or creates it the first time. It resolves once the database is ready. Each collection you declare is in `db.collections`: `db.collections.products`.

The first time a database is created on a device, it gets a **device id**: a random number that tells this copy apart from copies on other devices.

## Close it

```ts file=samples/run/database.ts region=close
```

Closing ends every live query, and every export still in progress. Each live query's error function, if it has one, gets a [`databaseClosed`](../generated/errors.md#database-closed) error. Calls made after closing fail with the same error.

## Keep it in a file (Node)

```ts file=samples/run/node.ts region=file
```

In browsers, a database is kept in the origin private file system (OPFS) by default. In Node, it is kept in memory unless you give a `path`. See [Web](../platforms/web.md) and [Node](../platforms/node.md).

A database file is open in one place at a time. Opening it while another process, or another connection in the same process, has it open fails at once with [`databaseLocked`](../generated/errors.md#database-locked). In browsers, the tabs of one site share one open database, so this does not happen between tabs.

## Delete a database

```ts file=samples/run/node.ts region=delete
```

Deleting removes **this device's copy**: its storage and its record of **write numbers** (the numbers the device gives its own changes, kept apart from the database file). Copies on other devices are not touched. Opening the same name again creates a new, empty database with a new device id.

If a file cannot be removed, `db.deleteDatabase()` fails with [`storage`](../generated/errors.md#storage) and the database is closed: finish the delete with `deleteDatabase` by its location, as below. In browsers, it fails with [`databaseLocked`](../generated/errors.md#database-locked) while another tab has the database open, or when no tab answers within 5 seconds just after it opened (`db.deleteDatabase({ wait })` gives another time, in milliseconds, 0 to 2,147,483,647), and the database stays open.

To delete a database that is not open, for example one that fails to open, give its location to `deleteDatabase`. In browsers, that is its name, and the `folder` and `workerUrl` you gave `createDatabase`, if any:

```ts file=samples/types/web.ts region=delete
```

In Node, it is the file, and the device folder if `createDatabase` was given one:

```ts file=samples/run/node.ts region=delete-closed
```

A database that is open anywhere, in this tab or process too, cannot be deleted this way: use `db.deleteDatabase()` on an open one. Deleting it fails with [`databaseLocked`](../generated/errors.md#database-locked), and nothing is deleted. Deleting a location that holds nothing succeeds; files SQLite left beside it are removed. Deleting fails with [`storage`](../generated/errors.md#storage), changing nothing, when something at the location cannot be opened at all: in Node, a file this user may not read and write, or a folder. Deleting fails with [`invalidValue`](../generated/errors.md#invalid-value), changing nothing, when the location is wrong: in Node, a file that is not a CairnDB database, or `storage: "file"` with no `path`; in browsers, `storage: "file"`.

## Copy or restore a database file

In Node, a database is a file, and you can copy it, or restore it from a backup. **Close the database first** (`db.close()`): while it is open, recent changes are kept in a file beside it (`<path>-wal`), and a copy of the database file alone would miss them. CairnDB notices a copied or restored file when it opens it: the copy takes a new device id, so its new changes are never mistaken for those of the original. Both copies keep working.

CairnDB notices through the record of **write numbers**, which it keeps apart from the database file, in the [device folder](../platforms/node.md#the-device-folder). So copy, back up and restore only the database file, never the device folder with it. If a file is restored at the same path together with the device folder, it cannot tell that it is a copy: both copies then give their changes the same numbers, and once their changes meet on one device (through [sync](../sync.md)), the change that arrives second, and every later change under that device id, are refused with [`writeIdReused`](../generated/errors.md#write-id-reused).

## Options

The options of `createDatabase`:

| Name | Type | Default | What it does |
|---|---|---|---|
| `name` | string | (required) | The database name: 1 to 64 characters from `a-z`, `0-9`, `-` and `_`, starting with a letter. In browsers it also names the database's storage. |
| `collections` | object | none | The collections and their schemas. See [Schema](schema.md). |
| `schemas` | list | none | Instead of `collections`: every schema version, oldest first, for apps that change their schema. See [Schema changes](schema-changes.md). |
| `storage` | `"opfs"`, `"file"` or `"memory"` | browsers: `"opfs"`; Node: `"file"` with a `path`, else `"memory"` | Where the database is kept. `"memory"` is gone when the page or process ends. |
| `path` | string | none | Node: the database file. |
| `deviceFolder` | string | a per-user folder | Node: where this device's write-number record is kept, apart from the database file. See [Node](../platforms/node.md). |
| `encryption` | from `encryption()`, or `false` | none: the file is plain | Keeps the database file encrypted. See [Encryption at rest](../encryption-at-rest.md). `false` says the file is plain on purpose, which a database file that syncs needs without encryption. |
| `sync` | from `sync()` | none | Syncs the database through a relay. A database file that syncs needs `encryption`, or `encryption: false`. See [Sync](../sync.md). |
| `attachments` | from `cairndb/attachments` | none | Lets records keep files: `attachments()`. A schema that turns attachments on needs it. See [Attachments](../attachments.md). |
| `rules` | object or URL | none | Custom merge rules by name. They must not use the database. See [Conflicts](conflicts.md#write-your-own-merge-rule). |
| `migrations` | object or URL | none | Custom migration functions by name. See [Schema changes](schema-changes.md). |
| `keyGenerator` | function or URL | none: a UUIDv7, a random key that starts with the time | Makes the key of a record inserted without one. A synchronous function: it gets the collection's name and returns a string. It must not use the database. Its keys are checked like keys you give (a key is 1 to 512 bytes of text, see [Schema](schema.md)): an invalid one fails the insert with [`invalidValue`](../generated/errors.md#invalid-value), one in use with [`exists`](../generated/errors.md#exists). If it throws, returns something that is not a string, or returns a promise, the insert fails with `invalidValue`. Make its keys unique across devices: if two devices insert the same key, after sync they are one record, their fields merged. In Node or with `thread: "main"`, a function or the URL of a module that exports `keyGenerator` (or as its default export); in a Worker or worker thread, the URL only, since a function cannot reach it. In browsers, the tab that holds the database makes the keys of every tab's inserts, so give every tab the same one. See [Collections](collections.md#insert-a-record). |
| `functionsBuild` | string | none | A version of your rules and migration functions. Change it whenever they change: opening with a new value tries failed migrations again. |
| `requireIndex` | boolean | `false` | Queries with conditions or a sort fail with `noIndex` when no index serves them. See [Queries](queries.md#indexes). In browsers, for this tab's queries only. |
| `development` | boolean | `false` | Development mode: warnings about slow queries, and a failing migration function stops the database from opening. Never in release builds. In browsers, the warnings are for this tab's queries, and the tab that holds the database decides what a failing migration function does. |
| `batchWrites` | whole number, at least 1 | `1000` | When the database moves to a schema version with migration steps, about how many changes it translates in one batch. Lower it if a move uses too much memory or you want progress events more often; raise it to finish a large move sooner. In browsers, the tab that holds the database uses its own value. See [Schema changes](schema-changes.md). |
| `statementCache` | whole number, 0 or more | `128` | How many database commands the database keeps ready to run again, so it does not prepare them anew on every read and write. Raise it if your app writes to many collections in turn; lower it to save memory. `0` keeps none, which makes every write slower. In browsers, the tab that holds the database uses its own value. |
| `durability` | `"full"` or `"normal"` | `"full"` | How safe a saved change is. With `"full"`, every change is on the disk before the call that saves it returns. With `"normal"`, the database file no longer waits for the disk at each save, but a power cut or a crash of the operating system may lose the changes saved since the database last copied its write-ahead log into its file (see `checkpoint`; with `pages: 0`, every change since the database opened). The small file of write numbers still waits for the disk at each save, so a single write gains less than you may expect (see [Performance](../performance.md)). The database file is never damaged. In Node, a crash of your app alone, with the system still running, loses nothing; in browsers, a crash of the browser may count as a power cut. If such a loss took changes your app made, the database takes a new device id when it opens, as a [restored file](#copy-or-restore-a-database-file) does. Lost changes to [local-only collections](local-only.md) keep the id, and their write ids are given again to later changes, so a write id you kept from one may then name another change. Choose `"normal"` for data you can get again, such as a cache. A database that [syncs](../sync.md) needs `"full"`: with `"normal"`, it fails with [`invalidValue`](../generated/errors.md#invalid-value). In browsers, the tab that holds the database uses its own value. |
| `checkpoint` | object: `pages` and `sizeLimit`, whole numbers, 0 or more | `pages` `1000`, `sizeLimit` none | Recent changes go first into the [write-ahead log](../getting-started/glossary.md), a second file beside the database file (`<path>-wal` in Node), and are copied into the database file from time to time. `pages`: copy them once the log holds about this many [pages](../getting-started/glossary.md). `0` copies only when the database closes, so the log grows until then. `sizeLimit`: the size in bytes the log is cut back to once it starts over after a copy; with none, it stays at the largest size it reached. Lower `pages` or set `sizeLimit` if disk space matters more than write speed. In browsers, the tab that holds the database uses its own value. |
| `cacheSize` | whole number, 0 or more | `2000` | The memory, in KiB, the database keeps for [pages](../getting-started/glossary.md) of its file it has read (about 2 MB by default). Raise it if your app reads large collections often; lower it to save memory. `0` keeps only the few pages each read needs. In browsers, the tab that holds the database uses its own value. |
| `pageSize` | power of two, 512 to 65536 | `4096` | The size in bytes of the [pages](../getting-started/glossary.md) a new database file is made of. Larger pages can suit large records; smaller ones, small records changed one at a time. Used only when the database file is made: a file that already exists keeps its page size, whatever this says. With `encryption`, it must be at least 1024, even for a file that already exists. |
| `log` | object | none | A log callback. See [Events and logs](events-and-logs.md). |
| `on` | object | none | Event listeners, connected before the database opens. See [Events and logs](events-and-logs.md). |
| `onListenerError` | function | `reportError`, or `console.error` where there is none | Gets each error thrown by your own functions that the database calls: event listeners, live query listeners and the log callback; and the error of a live query that has no error listener. The database carries on either way. Give one to send these errors to your own error reporting. |
| `thread` | `"worker"` or `"main"` | browsers: `"worker"`; Node: `"main"` | Where the database runs: in a thread of its own, or in your app's thread. See [Web](../platforms/web.md#run-without-a-worker) and [Node](../platforms/node.md#run-in-a-worker-thread). |
| `timeout` | whole number, 1 to 2,147,483,647 | none | How long, in milliseconds, opening and each call to the database may take. An open that takes longer fails with [`databaseLocked`](../generated/errors.md#database-locked): another tab may hold the database, or your app did not answer an `encryption` challenge in time. A call that takes longer fails with [`storage`](../generated/errors.md#storage), although a write may still have been saved, so read before you write it again; `db.deleteDatabase()` gets its `wait` on top. Every call counts, a large import or export and a move to a new schema version included, so give more time than the longest of them takes. Opening includes creating the collections you give it. An open that timed out, in any thread, asks your `encryption` challenge or key store nothing more and stops at its next step: it lets go of the database once the step it is on ends (one step can be long, such as making a key from a costly passphrase) and once an answer your app is still giving settles. Until then, opening the database again in the same process fails with `databaseLocked`, saying to try again shortly. Give one if your app would rather report an error than wait. With no `timeout`, they wait as long as it takes. In your app's thread, a call runs to its end at once, so only opening can take too long. |
| `folder` | string | `"cairndb"` | Browsers: the OPFS folder that holds your databases, each in a folder named after it. One or more names separated by `/`, at most 1,024 characters; not `.`, `..`, `.opaque` or `.lock`, and no `\` or `:`. See [Web](../platforms/web.md#tell-cairndb-where-its-files-are). |
| `opfsRetry` | `{ tries, delay }`, whole numbers | `{ tries: 8, delay: 1000 }` | Browsers: when a tab closes, its Worker can hold the database's files for a few seconds. Opening tries `tries` times in all (1 to 1000), `delay` milliseconds apart (0 or more), then fails with [`storage`](../generated/errors.md#storage). Give either or both. Raise them for slow devices; lower them to fail sooner. |
| `workerUrl` | URL or string; in Node a `file:` URL | next to the package | The address of the package's Worker module: `worker.js`, or in Node, with `thread: "worker"`, `node-worker.js`. Give it if your bundler moves the package's files. In browsers it must be on your page's own site (origin). |
| `wasmUrl` | URL or string; in Node a `file:` URL | next to the package | The address of the WebAssembly file of the default build (the one without add-ons). Give it if your bundler or CDN moves the file. A database with encryption, sync or attachments uses the encryption build: give its address to the add-on, such as [`encryption`](../encryption-at-rest.md#tell-cairndb-where-the-encryption-build-is) instead. In your app's thread in Node, and in a page with `thread: "main"`, the first database opened loads the file and later ones use it, whatever address they give; each Worker or worker thread loads its own. |

The options of `deleteDatabase`, for a database that is not open:

| Name | Type | Default | What it does |
|---|---|---|---|
| `name` | string | (required) | The database name, as given to `createDatabase`. |
| `storage` | `"opfs"`, `"file"` or `"memory"` | as in `createDatabase` | Where the database is kept. A database in memory is gone once closed, so there is nothing to delete. |
| `path` | string | none | Node: the database file. |
| `deviceFolder` | string | the per-user folder | Node: the device folder, if `createDatabase` was given one. |
| `folder`, `workerUrl`, `wasmUrl`, `opfsRetry` | as in `createDatabase` | as in `createDatabase` | As in `createDatabase`. In browsers, give the same `folder` the database was opened with. Deleting always uses the default build, so `wasmUrl` is its address, for an encrypted database too. |

Methods of the database:

| Method | What it does |
|---|---|
| `db.collections.<name>` or `db.collection(name)` | A collection. Any name works in `db.collections`; use `collection(name)` for a name TypeScript does not know. |
| `transaction(body)` | Several writes as one. See [Transactions](transactions.md). |
| `addCollections(collections)` | Adds collections to an open database, as a new schema version, built the same way in every language (see [Schema changes](schema-changes.md#from-collections-to-schemas)). |
| `addSchemaVersion(version)` | Moves an open database to a new schema version. |
| `schemaVersion()` | The schema version the database runs. |
| `export(options?)`, `import(input)` | See [Export and import](export-import.md). |
| `on(event, listener)` | See [Events and logs](events-and-logs.md). |
| `setQueryOptions({ requireIndex, development })` | Changes those two options for the queries made from now on. It does not change what a failing migration function does: that is set when the database opens. An option left out keeps its value. A live query is checked once, when it starts. In browsers, each tab has its own. |
| `retryMigrations()` | Tries failed migrations again. See [Schema changes](schema-changes.md#when-a-migration-function-fails). |
| `deleteDatabase({ wait }?)` | Closes the database and deletes this device's copy. If a file cannot be removed, it fails with `storage` and the database is closed: finish with `deleteDatabase` by its location. In browsers, while another tab has the database open, or no tab answers within `wait` milliseconds (default 5000), it fails with `databaseLocked` and the database stays open. |
| `close()` | Closes the database and ends its live queries. |

## Limits

- `collections` is schema version 1, and each `addCollections` call adds the next version. Make the same calls, in the same order, every time your app opens the database, and never change a version once used: see [Schema changes](schema-changes.md#from-collections-to-schemas).
- Opening with a name of the wrong form fails with [`invalidValue`](../generated/errors.md#invalid-value).
- In Node, opening a file that is not a CairnDB database fails with [`invalidValue`](../generated/errors.md#invalid-value), and the file is left as it is.
- A database written by a newer version of CairnDB fails to open with [`formatTooNew`](../generated/errors.md#format-too-new), and is left untouched.
- A database that a newer build of your app moved to a newer schema version fails to open with [`schemaTooOld`](../generated/errors.md#schema-too-old).
- A wrong value for `keyGenerator` (not a function or a module that exports one, or a function where only a URL can reach), `durability`, `checkpoint`, `cacheSize`, `pageSize`, `thread`, `timeout`, `folder`, `opfsRetry`, `workerUrl`, `wasmUrl` or `onListenerError` fails with [`invalidValue`](../generated/errors.md#invalid-value), naming the option, before anything is made.
- When the disk or the browser's storage quota is full, writes fail with [`storageFull`](../generated/errors.md#storage-full); nothing is written and the database stays usable.

## Learn more

- [Glossary](../getting-started/glossary.md): the terms these pages use.
- [Several databases](several-databases.md)
- [Data model, section 2](../generated/spec/data-model.md#2-database)
- [Storage, sections 3 and 4.5](../generated/spec/storage.md#3-the-sqlite-database): what `durability` and the other file settings change, and why a lost change is safe.
