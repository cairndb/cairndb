---
title: Test your app
description: Test what happens when two devices change the same data, with no network.
---

# Test your app

`cairndb/testing` gives your tests databases with a clock the test sets, and a `sync` function that exchanges changes between databases in the same process. With them, a test can show what happens when two devices change the same data apart, with no network.

## Write a test

```ts file=samples/run/testing.ts region=test
```

- `createTestDatabase` opens a database in memory. `device` gives it a letter: devices sort by it, so which change counts as "later" is the same in every run.
- `setTime(db, ms)` sets a test database's clock. It moves only when the test says so.
- `sync(a, b, ...)` exchanges changes between the databases until none lacks any, as devices that sync would.

The example uses Node's own test runner; any runner works.

## Look inside a test database

Most tests need nothing more than the above. The tools here check how the database works.

```ts file=samples/run/testing.ts region=tools
```

- `deviceId(db)` gives the database's device id, as 32 hex digits. A test database's id starts with its `device` letter's code: `41…` for `A`.
- `explain(db, collection, query, read?)` tells how a query would run: `needsIndex` (the query has conditions or a sort), `indexUsable` (an index serves it), and the SQL (`sql`) and SQLite's plan (`plan`, a list of lines), for debugging. `read` is `"find"` (the default), `"findOne"` or `"count"`. Use it to check that your queries use an index, without turning on `requireIndex`.
- `checkDerivedTables(db)` checks that the records the database stores are the ones its changes give, and throws if not. It reads the whole database: use it in tests only.
- `entries(db)` gives the changes the database would send to another device, each a `Uint8Array`, in an order another device can take them in. Changes to local-only collections are left out.
- `applyEntries(db, list)` takes in such changes as if another device sent them, with the same checks, and gives a report: how many it took in (`applied`), already had (`alreadyHeld`) or must wait with (`heldBack`, a change it depends on is missing), and the ones it refused (`refused`, each with its place in the list and an error `code` and `message`).

Three things to know about `entries`, `applyEntries` and `sync`:

- They work only on databases that `createTestDatabase` **made**. A database made by `createDatabase`, or one that already existed when a test opened it, refuses them with `NotSupportedError`, because the changes they move hold the keys of attachments. So a test cannot sync a file database again after closing and reopening it.
- `sync` moves records, not the content of [attachments](../attachments.md).
- `entries` and `applyEntries` may change while sync is in alpha.

## Options

The options of `createTestDatabase`, besides those of `createDatabase` (`collections`, `schemas`, `rules`, `migrations`, `functionsBuild`, `development`, `batchWrites`, `statementCache`, `attachments`, `log`, `on`):

| Name | Type | Default | What it does |
|---|---|---|---|
| `device` | string | `"A"` | The device's letter. |
| `time` | number | `0` | The clock, in milliseconds since 1970. |
| `name` | string | `"test"` | The database name. |
| `path` | string | none | Node: the database file, with `storage: "file"`. |
| `storage` | `"memory"`, `"opfs"` or `"file"` | `"memory"` | Where the database lives. Use `"opfs"` in browsers, or `"file"` with `path` in Node, to test the storage too. |
| `thread` | `"worker"` or `"main"` | as in `createDatabase` | Where the database runs. In browsers, `"main"` runs a database in memory in the page, with no Worker. |

## Limits

- Test databases use a random source that is not secure. Never use them in your app.
- `sync` is a test tool: it is not the [sync](../sync.md) between devices through a relay.

## Learn more

- [Glossary](../getting-started/glossary.md): the terms these pages use.
- [Conflicts](conflicts.md): examples with two devices.
