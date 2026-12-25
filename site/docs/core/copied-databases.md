---
title: Copied databases
description: Back up, restore and copy a database file safely, also with encryption and sync.
---

# Copied databases

In Node, a database is a file, so you can copy it, keep it as a backup and put it back. This page shows how to do it safely, and what to do if a copy went wrong.

**Why it needs care:** each device numbers its own changes. Two copies that gave different changes the same number would confuse every device they sync with. So CairnDB has to notice that a file is a copy, and it does, as long as you copy only the database file.

The examples on this page use this database:

```ts file=samples/run/copied-databases.ts region=open
```

## Back up a database

```ts file=samples/run/copied-databases.ts region=back-up
```

1. **Close the database first.** While it is open, recent changes are in a file beside it (`<path>-wal`), and a copy of the database file alone would miss them. If the program crashed, that file is still there: open the database and close it once, then copy it.
2. **Never copy the [device folder](../platforms/node.md#the-device-folder).** CairnDB keeps a small record there of the numbers this device has used. That record is how it notices a copy.

## Restore a database

```ts file=samples/run/copied-databases.ts region=restore
```

**Delete `<path>-wal` and `<path>-shm` first**, if they are there. A program that crashed leaves them behind, and they belong to the file you replace: with them, the restored database shows the wrong data or is damaged.

If you forget, CairnDB often notices when it opens the database: it fails with [`storage`](../generated/errors.md#storage), says that the two files do not belong together, and changes nothing. Move `<path>-wal` and `<path>-shm` away and open it again. Do this only if you put a backup in place: otherwise the database file may have been cut short, so keep both files, as `<path>-wal` may hold your latest changes. CairnDB cannot notice every case, for example when little was written since the backup, or when the crash came soon after a [checkpoint](database-options.md#keep-the-write-ahead-log-small), so do not rely on it.

You need to do nothing more. CairnDB gives the copy a new **device id** (the name a device puts on its changes), and both copies keep working. The [log](events-and-logs.md#log-what-the-database-does) has a `copied` entry at level `warn` when this happens.

Changes made after the backup are not in the restored file. With [sync](../sync.md), it gets back those that had reached the relay.

## Copy an encrypted database

```ts file=samples/run/copied-databases.ts region=encrypted
```

A database with [encryption at rest](../encryption-at-rest.md) opens only with its key file, `<path>-key`. Copy both files, keep them together, and put both back before you open it: opened without its database file, the key file is set aside as `<path>-key.replaced-1`, or the next free number. You still need the key or passphrase.

## Copy a database that syncs

:::warning Pair the device again instead

Do not restore a database that syncs from a backup. Delete the database on that device, open a new, empty one, and [pair it](../sync/devices.md#add-a-device) from another device. It then gets everything the relay has. Use a backup only when no other device of the database is left.

:::

A database that syncs also has **device keys**, kept in the device folder for the path the database is at. So if you copy or restore the file anyway, the place you put it decides what happens:

| Where | What happens |
|---|---|
| At another path, or on another device | The copy finds no device keys, and its sync calls fail with [`keyUnavailable`](../generated/errors.md#key-unavailable). Open a new, empty database there and pair it. |
| At the same path on the same device | The database makes new device keys and goes on syncing, with the two risks below. |

- Changes that were in the backup but had never been sent stay in the restored file only. They do not reach other devices, and the notice [`onlyInThisCopy`](../sync/devices.md#changes-that-only-this-copy-holds) says so. If no other copy has them, remove the old entry on this device, as below: it then sends them.
- In rare cases the file holds the same changes twice, so a counter can count them twice.

The status's `devices` list then has one entry more, for the device's earlier keys, with `earlierKeysOfThisDevice` set. Remove it with [`removeDevices`](../sync/devices.md#remove-a-device) if no other copy still uses those keys.

## Fix a copy that was not noticed

If the database file and the device folder are copied or put back **together**, CairnDB cannot tell. Restoring a whole machine from a snapshot does this.

**What you see.** Both copies give different changes the same numbers. A device that receives both keeps the first and refuses the second, and every later change under that device id, with [`writeIdReused`](../generated/errors.md#write-id-reused). Changes it already holds are not affected. With sync, a copy that finds changes of the other copy on the relay makes new device keys and goes on, and the notice `equivocation` says so. Changes that both copies held and had not sent count once in most cases. They count twice if one copy sends only part of them, for example because its connection ends, and the rest more than 30 seconds later. No notice tells you which changes those are. This does not repair every case. So do not wait for an error. If you know that both were put back together, act.

**What to do:**

1. Choose the copy to replace, usually the restored one.
2. If it holds records the other devices lack, [export](export-import.md) them. Save its [attachments](../attachments.md) yourself: an export leaves them out.
3. [Delete](database.md#delete-a-database) that copy, which deletes its record of numbers too.
4. Open a new, empty database in its place, and [pair it](../sync/devices.md#add-a-device) as a new device. Then remove the old copy's entry from the device list, with [`removeDevices`](../sync/devices.md#remove-a-device).
5. Once it is up to date, import the export with [`onExisting: "skip"`](export-import.md#import-into-a-database-that-holds-the-records), to add only the records the others lack. Records that both have but that differ are left as they are: compare those yourself.

If you restore a machine from a snapshot, do steps 3 and 4 **before** the database syncs again.

A device that learns that its device id is refused makes new device keys and continues under a new id. The changes that were refused stay refused, so devices may show different records until you follow the steps.

## Limits

- Two copies of a database that never synced cannot be joined later: a device joins only with an empty database, and otherwise fails with [`databaseNotEmpty`](../generated/errors.md#database-not-empty). Move the records with an export instead.
- In browsers, copying a database's files is not supported. A browser profile that is copied or restored whole brings the record of numbers with it, so such a copy is not noticed.
- A copied database holds every record in plain form, unless it is [encrypted](../encryption-at-rest.md).
- Copying a database that is open is not supported. A backup made by CairnDB itself is [planned](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md).

## Learn more

- [Node](../platforms/node.md): the device folder and the lock file.
- [Glossary](../getting-started/glossary.md)
- [Storage specification, section 4.5](../generated/spec/storage.md#45-a-copied-or-restored-database): how a copy is noticed.
- [Sync specification, section 7.9](https://github.com/cairndb/cairndb/blob/main/spec/sync.md#79-a-copied-or-restored-database): what a copy that syncs does.
