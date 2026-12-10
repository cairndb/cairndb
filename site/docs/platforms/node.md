---
title: Node
---

# Node

In Node 22.18 or later, CairnDB runs in your app's own process. A database is kept in a file, or in memory for scripts and tests.

## Keep a database in a file

```ts file=samples/run/node.ts region=file
```

With a `path`, the database is kept in that file; without one, in memory, gone when the process ends. The folder that holds the file must exist: CairnDB creates the file, and a lock file beside it, but not the folder.

## The device folder

Each database file has a small companion record of this device's **write numbers**, the numbers it gives its own changes. CairnDB keeps it in a per-user folder, apart from the database file, so that a copied or restored database file is never taken for the same device. By default the folder is:

| System | Folder |
|---|---|
| Windows | `%LOCALAPPDATA%\cairndb\devices` |
| macOS | `~/Library/Application Support/cairndb/devices` |
| Linux | `$XDG_STATE_HOME/cairndb/devices`, or `~/.local/state/cairndb/devices` |

Give `deviceFolder` to choose another, for example inside your app's own data folder. Do not copy or back it up with the database file.

## Custom rules and migrations

In Node, give `rules` and `migrations` as objects of functions, as on the [Conflicts](../core/conflicts.md#write-your-own-merge-rule) and [Schema changes](../core/schema-changes.md#write-a-migration-function) pages. A URL of a module that exports them works too.

## Limits

- A database file is open in one connection at a time. A second opening, in this process or another, fails at once with [`databaseLocked`](../generated/errors.md#database-locked). CairnDB marks an open file with a lock file beside it (`<path>.lock`).
- Opening a database blocks the thread while it opens; a move to a new schema version with migrations can take a while on large collections.

## Learn more

- [Glossary](../getting-started/glossary.md): the terms these pages use.
- [Web](web.md)
- [Database](../core/database.md)
