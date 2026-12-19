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

On Linux and macOS, CairnDB keeps the folder for your user only: it makes the folder readable by its owner only (mode `700`) and its own files in it too (`600`), and takes away the group's and others' permissions from them each time a database opens. It does the same for the database file and the files beside it (its write-ahead log, key file and lock file). A mode that cannot be changed, on a file system that has no such permissions or for a file owned by another user, is left as it is, and a link in place of one of these files is not followed. Other files you keep in the folder, and the folder that holds the database, are left as they are. On Windows, the database file and a folder you choose keep the permissions they get from the folder they are in. On Windows, the default folder is in your user's own profile; a folder you choose keeps the permissions it has. A database that syncs keeps this device's sync keys in the folder as well: see [Sync, Limits](../sync.md#limits).

:::warning Snapshots of a machine

Never bring the device folder and the database file back from a snapshot of a server or virtual machine, as restoring the whole machine does. The device would give new changes the numbers it had already given changes made after the snapshot was taken. A database that syncs then sends changes that other devices may take for old ones. Restore such a machine as a new device: delete the database and pair it again.

:::

## Run in a worker thread

```ts file=samples/run/node.ts region=worker
```

By default, a database runs in your app's own thread: while it opens, or runs a large write, the rest of your app waits. With `thread: "worker"`, it runs in a **worker thread** of its own instead, and your app's thread goes on meanwhile. The API is the same.

- Give `rules` and `migrations` as the URL of a module that exports them: functions cannot be sent to another thread. An object of functions fails with [`invalidValue`](../generated/errors.md#invalid-value).
- Your `encryption` challenge and key store, and your `log` callback, still run in your app's thread.
- The worker thread keeps your process running only while a call to the database waits for its answer, as a database in your app's thread does. Close the database when you are done with it.
- The [lock file](#the-lock-file) is removed when the database closes. If the process exits with the database still open, your app's thread removes it.
- `workerUrl` is the address of the module the thread runs, and `wasmUrl` that of the default build's WebAssembly file, as `file:` URLs (`new URL("./node-worker.js", ...)`), not paths; anything else fails with [`invalidValue`](../generated/errors.md#invalid-value). Give them only if your build moves the package's files. The encryption build's address goes to `encryption({ wasmUrl })`.
- An open that takes longer than `timeout` fails at once. The worker thread is told, and stops at its next step: it lets go of the lock file and ends once the step it is on ends (one step can be long, such as making a key from a costly passphrase), and once an answer of your `encryption` challenge or key store still running settles. Meanwhile, opening the database again fails with `databaseLocked`, saying to try again shortly: do not delete the lock file.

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
- Opening a database blocks the thread while it opens; a move to a new schema version with migrations can take a while on large collections. With `thread: "worker"`, it blocks the database's own thread instead: see [Run in a worker thread](#run-in-a-worker-thread).
- In your app's thread, `timeout` can end only an open that waits, such as one for an `encryption` challenge: a read or write runs to its end at once. An open that timed out stops at its next step, as in a worker thread: it keeps the lock file until a challenge or key store still answering settles; its answer is not used, and nothing more is asked.

## Learn more

- [Glossary](../getting-started/glossary.md): the terms these pages use.
- [Web](web.md)
- [Database](../core/database.md)
