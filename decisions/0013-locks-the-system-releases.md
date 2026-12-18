# 0013. A database file's lock: one the system releases, shared by native and Node programs

- **Status:** accepted
- **Date:** 2026-12-16
- **Decided by:** maintainers

## Context

A database file is open in one connection at a time ([data-model.md section 2](../spec/data-model.md#2-database)). Each platform keeps that rule its own way today:

- **Native programs** (the Rust crate) open the file with SQLite in exclusive locking mode, so SQLite's own lock on the main file is held while the database is open. Encrypted databases also lock the **lock file** `<path>-lock` while their files are created, repaired or swapped ([encryption.md section 5.6](../spec/encryption.md#56-required-settings-and-the-files-that-reach-the-disk)), with the standard library's file lock: `flock` on Linux and macOS, `LockFileEx` over the whole file on Windows. The system releases both when the process ends, however it ends.
- **Node programs** run SQLite compiled to WebAssembly, whose file layer goes through `node:fs`. Node's standard library has no file lock. The package writes `<path>.lock`, a file that names the process, and takes over one left by a process that ended only where it can prove the process is gone ([Node docs](../site/docs/platforms/node.md#the-lock-file)). A process ended by a signal leaves the file, and a container restarted after a crash must delete it by hand.
- **The two do not see each other.** A native program and a Node program can open the same file at once, and both write it. The spec says so and asks apps not to.

What the platforms offer:

- On Linux, `flock` locks and the POSIX record locks SQLite takes (`fcntl`) are separate: one does not exclude the other. On Windows, `LockFileEx` ranges do exclude each other, whoever takes them.
- Node 22.5 and later include `node:sqlite`, Node's own SQLite. Its connections take SQLite's locks as native SQLite does, and the system releases them when the process ends. In Node 22 to 24 the module is still marked experimental: loading it prints an `ExperimentalWarning` on the app's console, and its API may change.
- A second, native module (an add-on compiled for each system) could take any lock, at the cost of a build per system and architecture in the package.

## Decision

1. **The lock of a database file is SQLite's own lock on its lock file `<path>-lock`**: the empty lock file is opened as a SQLite database, and an exclusive transaction (`PRAGMA locking_mode = EXCLUSIVE`, then `BEGIN EXCLUSIVE`) holds its lock. On every system, native and Node programs then take the same kind of lock on the same file, and the system releases it when the process ends. Taking it does not wait: a lock held elsewhere fails the open with `databaseLocked`.
2. **It is held for as long as the database is open**, for every database in a file, plain or encrypted, and by a delete or a change of the files (encryption.md 5.8) from start to end. Every database in a file then has a lock file, which is never deleted (encryption.md 5.6 explains why).
3. **Native programs** take it through their own SQLite, in place of the standard library's file lock.
4. **Node programs** take it through `node:sqlite` once that module is stable in the oldest Node version the package supports (no experimental warning). Until then Node keeps `<path>.lock` as it is, and the rule that a native and a Node program must not open the same file stays in the spec and the docs.
5. **Browsers are unchanged**: one Worker holds a site's database files in OPFS, under a Web Lock.

## Consequences

- Once Node takes it, a crashed or killed Node process never leaves a lock to delete by hand, and native and Node programs exclude each other on every system.
- Every database file gets a lock file beside it, plain ones too; today only encrypted ones do.
- Until `node:sqlite` is stable, nothing changes for Node, and the spec keeps saying that native and Node programs do not exclude each other.
- A change of native locking is a change of what is on the disk beside a database, so it is listed in the changelog when it is made.

## Options considered

- **Keep `<path>.lock` in Node and teach native programs to read and write it.** Native programs would need the same take-over rules (process ids, hosts, container namespaces), and a lock left by a signal would still need deleting by hand. Not chosen: it spreads the weakest lock to every platform.
- **`node:sqlite` now.** It works on Node 22.18 (tested: a second connection's `BEGIN EXCLUSIVE` fails with "database is locked", and no journal file is made), but every app would print an experimental warning, and the API may still change. Not chosen until it is stable.
- **A native add-on for Node.** One more binary per system and architecture to build, sign and test, for one lock. Not chosen.
- **Native programs keep `flock` and Node takes SQLite's lock.** They would exclude each other on Windows only. Not chosen.

## Amendments

### 2026-12-17: no exclusive locking mode for the lock file, and a short wait

Native programs now take this lock. Two details of decision 1 changed when they did:

- **No exclusive locking mode.** In exclusive locking mode, a connection whose `BEGIN EXCLUSIVE` fails keeps the shared lock it took on the way, so two connections that try at the same moment can both fail. Without it, the transaction alone holds SQLite's exclusive lock for as long as it is not ended, which is the same lock. The lock file is opened with no journal (`PRAGMA journal_mode = OFF`), so nothing is made beside it.
- **A wait of at most 50 milliseconds.** With no wait, two connections that take the lock at once can still both fail. With a short wait, SQLite fails at once the one that would otherwise wait for the other forever; it lets go, and the other gets the lock. A lock held elsewhere fails the open after the wait.

A program that takes the lock as decision 1 first said (exclusive locking mode, then `BEGIN EXCLUSIVE`) still excludes and is excluded by one that takes it this way: both hold SQLite's exclusive lock on the same file.

Earlier native versions locked `<path>-lock` with the standard library's file lock, and only for an encrypted database or while files of an interrupted change of encryption (`.swap`, `.next`, `.next-key`) were there. On Linux, and possibly other Unix systems, that lock and SQLite's do not exclude each other; on macOS and the BSDs, which keep both kinds in one list of locks, they do. Where they do not, while one machine runs an earlier and a later version of an app at once, both may create or repair a key file, or finish or clean up an interrupted change of encryption, at the same time. Once a database is open, SQLite's lock on its main file still excludes the other. The release that brings this change says so in its changelog.
