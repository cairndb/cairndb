---
title: Node
---

# Node

In Node 22.18 or later, CairnDB runs in your app's own process. A database is kept in a file, or in memory for scripts and tests.

## Keep a database in a file

```ts file=samples/run/node.ts region=file
```

With a `path`, the database is kept in that file; without one, in memory, gone when the process ends. The folder that holds the file must exist: CairnDB creates the file, and a lock file beside it, but not the folder. On Windows, a path with a `:` anywhere but right after the drive letter, such as `report.txt:db`, is refused with `InvalidValueError`: Windows reads it as a hidden stream inside another file.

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

## The lock file

CairnDB marks an open database file with a **lock file** beside it, `<path>.lock`, which names the process that has it open. The lock file is removed when the database closes, or when the process exits normally.

A process ended by a signal, such as `SIGTERM` (sent by `docker stop` or a shutdown) or `SIGINT` (Ctrl+C), leaves its lock file behind: Node then does not run the code that removes it. So close the database when your process is told to stop:

```ts file=samples/run/node.ts region=signals
```

A lock file left by a process that has ended is taken over by the next opening, if CairnDB can check that the process is gone. It can when the lock was made on this host and, on Linux, in this same container since the host last started. Otherwise the lock stays, and opening fails with [`databaseLocked`](../generated/errors.md#database-locked), so that two processes never write to one file. That happens when:

- the container, or the Linux host, restarted after the lock was made, for example a container stopped with `docker stop` and started again;
- the lock was made on another host, or in another container, that shares the folder;
- a worker thread that had the database open was ended by `worker.terminate()`;
- another running process, or this one, now has the process id the lock names;
- a process ended while it was taking over a lock, and left `<path>.lock.break`;
- the lock file does not name a process, for example an empty one.

The error message names the files. Once you are sure that no process uses the database, delete them by hand.

## Limits

- A database file is open in one connection at a time. A second opening, in this process or another, fails at once with [`databaseLocked`](../generated/errors.md#database-locked). See [The lock file](#the-lock-file).
- Opening a database blocks the thread while it opens; a move to a new schema version with migrations can take a while on large collections.

## Learn more

- [Glossary](../getting-started/glossary.md): the terms these pages use.
- [Web](web.md)
- [Database](../core/database.md)
