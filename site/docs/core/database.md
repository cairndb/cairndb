---
title: Database
description: Open, close, keep and delete a database with createDatabase.
---

# Database

A **database** is everything your app keeps on this device under one name: its collections and their records. You open it once, use it through its collections, and close it when you are done.

## Open a database

```ts file=samples/run/database.ts region=open
```

`createDatabase` opens the database named `shop`, or creates it the first time. Each collection you declare is then in `db.collections`.

Open a database **once** in your app and share it, for example from a module of its own.

## Choose where it is kept

<tabs>
<tab label="Browser">

```ts file=samples/types/web.ts region=open
```

In the origin private file system (OPFS), storage the browser keeps for your site. The tabs of one site share one open database. See [Web](../platforms/web.md).

</tab>
<tab label="Node">

```ts file=samples/run/node.ts region=file
```

In the file that `path` names. Without `path`, a database in Node is in memory and gone when the process ends. A file is open in one place at a time: a second opening fails at once with [`databaseLocked`](../generated/errors.md#database-locked). See [Node](../platforms/node.md).

</tab>
<tab label="In memory">

```ts file=samples/types/web.ts region=memory
```

Gone when the page or the process ends. For previews, tests and trying things.

</tab>
</tabs>

## Close it

```ts file=samples/run/database.ts region=close
```

Closing ends every live query and every export still in progress. Each live query's error function, if it has one, gets a [`databaseClosed`](../generated/errors.md#database-closed) error, and calls made after closing fail with the same error.

## Delete a database

```ts file=samples/run/node.ts region=delete
```

This deletes **this device's copy** only. Copies on other devices are not touched. Opening the same name again creates a new, empty database.

To delete a database that is **not open**, for example one that fails to open, say where it is:

<tabs>
<tab label="Browser">

```ts file=samples/types/web.ts region=delete
```

Give the `folder` and `workerUrl` too, if you gave them to `createDatabase`.

</tab>
<tab label="Node">

```ts file=samples/run/node.ts region=delete-closed
```

Give the `deviceFolder` too, if you gave one to `createDatabase`.

</tab>
</tabs>

Deleting fails with:

| Error | When |
|---|---|
| [`databaseLocked`](../generated/errors.md#database-locked) | The database is open elsewhere: in another tab, another process, or, for `deleteDatabase(...)`, in this one too. Nothing is deleted, and with `db.deleteDatabase()` the database stays open. In browsers, `db.deleteDatabase()` waits up to 5 seconds for a tab that has just closed or does not answer, then fails so too; `db.deleteDatabase({ wait })` gives another time in milliseconds |
| [`storage`](../generated/errors.md#storage) | A file cannot be removed or opened. If `db.deleteDatabase()` fails so, the database is closed: finish with `deleteDatabase` by its location |
| [`invalidValue`](../generated/errors.md#invalid-value) | The location is wrong, such as a file that is not a CairnDB database. Nothing is deleted |

Deleting a location that holds nothing succeeds.

## Copy or restore a database file

In Node, a database is a file, and you can copy it or restore it from a backup. **Close the database first**: while it is open, recent changes are in a second file beside it, and a copy of the database file alone would miss them.

CairnDB notices a copied file when it opens it, and both copies keep working. [Copied databases](copied-databases.md) shows how to back up and restore, also with encryption and sync.

## Options

The options most apps use:

| Name | Type | Default | What it does |
|---|---|---|---|
| `name` | string | (required) | The database name: 1 to 64 characters from `a-z`, `0-9`, `-` and `_`, starting with a letter |
| `collections` | object | none | The collections and their schemas. See [Schema](schema.md) |
| `schemas` | list | none | Instead of `collections`: every schema version, for apps that change their schema. See [Schema changes](schema-changes.md) |
| `path` | string | none | Node: the database file |
| `storage` | `"opfs"`, `"file"` or `"memory"` | browsers: `"opfs"`; Node: `"file"` with a `path`, else `"memory"` | Where the database is kept |
| `encryption` | from `encryption()`, or `false` | none: the file is plain | Keeps the file encrypted. See [Encryption at rest](../encryption-at-rest.md) |
| `sync` | from `sync()` | none | Syncs the database through a relay. See [Sync](../sync.md) |
| `attachments` | from `attachments()` | none | Lets records keep files. See [Attachments](../attachments.md) |
| `development` | boolean | `false` | Warns about slow queries, and stops the opening when a migration function fails. For debug builds only |

[Database options](database-options.md) lists all of them: speed and safety, custom functions, logs, and where the package's files are.

## Methods

| Method | What it does |
|---|---|
| `db.collections.<name>` or `db.collection(name)` | A collection. Use `collection(name)` for a name TypeScript does not know |
| `transaction(body)` | Several writes as one. See [Transactions](transactions.md) |
| `export(options?)`, `import(input, options?)` | See [Export and import](export-import.md) |
| `on(event, listener)` | See [Events and logs](events-and-logs.md) |
| `addCollections(collections)` | Adds collections to an open database, as a new schema version. See [Schema changes](schema-changes.md#from-collections-to-schemas) |
| `addSchemaVersion(version)` | Moves an open database to a new schema version |
| `schemaVersion()` | The schema version the database runs |
| `retryMigrations()` | Tries failed migrations again. See [Schema changes](schema-changes.md#when-a-migration-function-fails) |
| `setQueryOptions({ requireIndex, development })` | Changes those two options for the queries made from now on; an option left out keeps its value. A live query is checked once, when it starts. In browsers, each tab has its own. What a failing migration function does is set when the database opens, and does not change |
| `sync` | The [sync methods](../sync/options.md#methods-of-dbsync) |
| `deleteDatabase({ wait }?)` | Closes the database and deletes this device's copy |
| `close()` | Closes the database |

## Limits

- **`collections` is schema version 1**, and a version must never change once a database holds it. To change a field, [add a version](schema-changes.md).
- **Each `addCollections` call adds the next version.** Make the same calls, in the same order, every time your app opens the database.
- A database written by a newer version of CairnDB fails to open with [`formatTooNew`](../generated/errors.md#format-too-new). One that a newer build of your app moved to a newer schema version fails with [`schemaTooOld`](../generated/errors.md#schema-too-old). Both are left untouched.
- In Node, opening a file that is not a CairnDB database fails with [`invalidValue`](../generated/errors.md#invalid-value), and the file is left as it is. So does an option with a wrong value, naming it, before anything is made.
- When the disk or the browser's storage quota is full, writes fail with [`storageFull`](../generated/errors.md#storage-full). Nothing is written and the database stays usable.

## Learn more

- [Database options](database-options.md)
- [Several databases](several-databases.md)
- [Glossary](../getting-started/glossary.md)
- [Data model specification, section 2](../generated/spec/data-model.md#2-database)
