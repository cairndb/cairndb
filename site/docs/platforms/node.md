---
title: Node
description: Run CairnDB in Node, in a file or in memory, in your app's thread or its own.
---

# Node

In Node 22.18 or later, CairnDB runs in your app's own process, with no server to start. A database is kept in a file, or in memory for scripts and tests.

## Keep a database in a file

```ts file=samples/run/node.ts region=file
```

With a `path`, the database is kept in that file. Without one, it is in memory and gone when the process ends. The folder of the file must exist.

## Close it when the process stops

```ts file=samples/run/node.ts region=signals
```

An open database has a [lock file](#the-lock-file) beside it, which is removed when the database closes or the process exits normally. A process ended by a signal, such as `docker stop` or Ctrl+C, skips that and leaves the lock file behind. So close the database when your process is told to stop.

## The device folder

CairnDB keeps a few things about **this device** apart from the database file: the [write numbers](../getting-started/glossary.md) it has used, by which it notices a [copied file](../core/copied-databases.md), and, for a database that [syncs](../sync.md), the device's sync keys. They are in one folder per user:

| System | Folder |
|---|---|
| Windows | `%LOCALAPPDATA%\cairndb\devices` |
| macOS | `~/Library/Application Support/cairndb/devices` |
| Linux | `$XDG_STATE_HOME/cairndb/devices`, or `~/.local/state/cairndb/devices` |

Give `deviceFolder` to choose another, for example inside your app's own data folder.

- **Never copy it, or back it up, with the database file.**
- **Seal the sync keys** with [`deviceKeysKey`](../sync/devices.md#protect-a-devices-keys). Without it, whoever can read the folder can act as this device.

:::warning Snapshots of a machine

Never bring the device folder and the database file back together, as restoring a whole server or virtual machine from a snapshot does. The device would give new changes the numbers of old ones, and other devices may take one for the other. Restore such a machine as a new device: delete the database and pair it again. See [Copied databases](../core/copied-databases.md#fix-a-copy-that-was-not-noticed).

:::

### Who can read the files

On **Linux and macOS**, each time a database opens, CairnDB makes the device folder (mode `700`), its own files in it, the database file and the files beside it (`600`) readable by their owner only. It leaves alone your other files, the folder that holds the database, links, and files whose mode it cannot change.

On **Windows**, the files keep the permissions of the folder they are in. The default device folder is in your user's own profile.

## Run in a worker thread

```ts file=samples/run/node.ts region=worker
```

By default, a database runs in your app's own thread: while it opens, or runs a large write, the rest of your app waits. With `thread: "worker"`, it runs in a **worker thread** of its own, and your app goes on. The API is the same.

- Give `rules` and `migrations` as the URL of a module that exports them. An object of functions fails with [`invalidValue`](../generated/errors.md#invalid-value), because functions cannot be sent to another thread.
- Your `encryption` challenge and key store, and your `log` callback, still run in your app's thread.
- The worker thread keeps your process running only while a call waits for its answer. Close the database when you are done.
- After a [`timeout`](../core/database-options.md#stop-waiting-after-a-time), the thread stops at its next step. Until then, opening again fails with `databaseLocked`, saying to try again shortly: do not delete the lock file.
- `workerUrl` and `wasmUrl` are `file:` URLs, such as `new URL("./node-worker.js", import.meta.url)`, not paths. Give them only if your build moves the package's files.

## Custom rules and migrations

In your app's thread, give `rules` and `migrations` as objects of functions, as on the [Conflicts](../core/conflicts.md#write-your-own-merge-rule) and [Schema changes](../core/schema-changes.md#write-a-migration-function) pages. The URL of a module that exports them works too.

## The lock file

An open database file has a **lock file** beside it, `<path>.lock`, which names the process that has it open. It stops two processes from writing to one file: a second opening, in this process or another, fails at once with [`databaseLocked`](../generated/errors.md#database-locked).

A lock file left by a process that has ended is taken over by the next opening, if CairnDB can check that the process is gone. It can when the lock was made on this host and, on Linux, in this same container since the host last started. Otherwise the lock stays. That happens when:

- the container, or the Linux host, restarted after the lock was made, for example a container stopped with `docker stop` and started again;
- the lock was made on another host, or in another container, that shares the folder;
- a worker thread that had the database open was ended by `worker.terminate()`;
- another running process, or this one, now has the process id the lock names;
- a process ended while it was taking over a lock, and left `<path>.lock.break`;
- the lock file does not name a process, for example an empty one.

The error message names the files. **Once you are sure that no process uses the database**, delete them by hand.

## Limits

- Opening a database blocks its thread, and a move to a new schema version can take a while on large collections: see [Performance](../performance.md).
- In your app's thread, `timeout` can end only an open that waits, such as one for an `encryption` challenge. A read or write runs to its end at once.
- On Windows, a path with a `:` anywhere but right after the drive letter, such as `report.txt:db`, is refused with `InvalidValueError`: Windows reads it as a hidden stream inside another file.
- The JavaScript package is not tested on macOS yet.

## Learn more

- [Database](../core/database.md) and [its options](../core/database-options.md)
- [Web](web.md)
- [Glossary](../getting-started/glossary.md)
