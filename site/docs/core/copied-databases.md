---
title: Copied databases
---

# Copied databases

In Node, a database is a file, so it can be copied, kept as a backup and put back. CairnDB has to know a copy from the original: each device numbers its own changes, and two copies that gave different changes the same number would confuse every device they sync with. This page says how to copy a database safely, and what to do when a copy was not noticed.

The examples on this page use this database:

```ts file=samples/run/copied-databases.ts region=open
```

## Back up a database

```ts file=samples/run/copied-databases.ts region=back-up
```

**Close the database first.** While it is open, recent changes are in a file beside it (`<path>-wal`), and a copy of the database file alone would miss them. If the program crashed or was killed, that file is still there although nothing has the database open: open the database and close it once, then copy it.

**Never copy the device folder.** CairnDB keeps a small record of the [write numbers](../getting-started/glossary.md) this device has used in the [device folder](../platforms/node.md#the-device-folder), apart from the database. That record is how it notices a copy.

## Restore a database

```ts file=samples/run/copied-databases.ts region=restore
```

**Delete `<path>-wal` and `<path>-shm` first**, if they are there. A program that crashed leaves them behind, and they belong to the file you replace: with them, the restored database shows the wrong data or is damaged.

When CairnDB opens a file that was copied, or put back after more changes were made, it gives the copy a new **device id** (the name a device puts on its changes). Changes made from then on are told apart from the original's, and both copies keep working. You need to do nothing. The [log](events-and-logs.md#log-what-the-database-does) has a `copied` entry at level `warn` when this happens, if you want to know.

Changes made after the backup are not in the restored file. With [sync](../sync.md), it gets back those that had reached the relay.

## Copy an encrypted database

```ts file=samples/run/copied-databases.ts region=encrypted
```

A database with [encryption at rest](../encryption-at-rest.md) opens only with its key file, `<path>-key`. Copy both files, keep them together, and put both back. You still need the key or passphrase.

## Copy a database that syncs

**Do not restore a database that syncs from a backup: pair the device again instead.** Delete the database on that device, open a new, empty one, and [pair it](../sync.md#add-a-device) from another device. It then gets everything the relay has. Use a backup only when no other device of the database is left.

A database that syncs also has **device keys**, kept in the device folder for the path the database is at. So if you restore or copy the file anyway, the place you put it decides what happens:

- **Back at the same path, on the same device:** the restored database makes new device keys and goes on syncing, with two risks. Changes that were in the backup but had never been sent stay in the restored file only: they do not reach other devices. And in rare cases the file holds the same changes twice, so a counter can count them twice. The status's `devices` list then has one entry more, for the device's earlier keys, with `earlierKeysOfThisDevice` set. Remove it with [`removeDevices`](../sync.md#remove-a-device) if no other copy still uses those keys.
- **At another path, or on another device:** the copy finds no device keys, and its sync calls fail with [`keyUnavailable`](../generated/errors.md#key-unavailable). To add a device, do not copy the file: open a new, empty database there and [pair it](../sync.md#add-a-device).

## Fix a copy that was not noticed

If the database file and the device folder are copied or put back **together**, CairnDB cannot tell. Restoring a whole machine from a snapshot does this. Both copies then give different changes the same numbers. A device that receives both keeps the first and refuses the second, and every later change under that device id, with [`writeIdReused`](../generated/errors.md#write-id-reused). Changes it already holds are not affected.

With sync, this can show in other ways, or not at all: the relay already holds a batch under the same number, so the status gets a `batchConflict` or `equivocation` notice, or a device takes a new change for an old one. So do not wait for an error: if you know that both were put back together, follow the steps below.

A device that learns that its device id is refused makes new device keys and continues under a new id. The changes that were refused stay refused, so devices may show different records. To put this right:

1. Choose the copy to replace, usually the restored one.
2. If it holds records the other devices lack, [export](export-import.md) them. Save its [attachments](../attachments.md) yourself: an export leaves them out.
3. [Delete](database.md#delete-a-database) that copy, which deletes its record of write numbers too.
4. Open a new, empty database in its place, and [pair it](../sync.md#add-a-device) as a new device. Then remove the old copy's entry from the device list, with [`removeDevices`](../sync.md#remove-a-device).
5. Once it is up to date, import the export with [`onExisting: "skip"`](export-import.md#import-into-a-database-that-holds-the-records), to add only the records the others lack. Records that both have but that differ are left as they are: compare those yourself.

If you restore a machine from a snapshot, do steps 3 and 4 before the database syncs again.

## Limits

- Two copies of a database that never synced cannot be joined later: a device joins only with an empty database, and otherwise fails with [`databaseNotEmpty`](../generated/errors.md#database-not-empty). Move the records with an export instead.
- In browsers, do not copy a database's files in the origin private file system: it is not supported. A browser profile that is copied or restored whole brings the record of write numbers with it, so such a copy is not noticed.
- A copied database holds every record in plain form, unless it is [encrypted](../encryption-at-rest.md).
- Copying a database that is open is not supported, and neither is a backup made by CairnDB itself, which is planned (see the [roadmap](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md)).

## Learn more

- [Glossary](../getting-started/glossary.md): the terms these pages use.
- [Node](../platforms/node.md): the device folder and the lock file.
- [Storage, section 4.5](../generated/spec/storage.md#45-a-copied-or-restored-database): how a copy is noticed, exactly.
- [Sync, section 7.9](https://github.com/cairndb/cairndb/blob/main/spec/sync.md#79-a-copied-or-restored-database): what a copy that syncs does.
