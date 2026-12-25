---
title: Sync
description: Keep a database the same on all of one person's devices, through a relay that cannot read it.
---

# Sync

**Sync** keeps one person's database the same on all their devices. Each device sends its changes through a **relay**, a small server you run, and merges the others' changes into its own copy. Everything is encrypted on the device first, so the relay cannot read your records.

New to it? [Sync two devices](sync/first-sync.md) goes through it step by step on your own computer.

:::warning Not reviewed yet

The encryption has **not been reviewed by an outside security expert**. See [Security](security.md).

:::

## Turn sync on

```ts file=samples/types/sync.ts region=open
```

`relay` is the relay's address: its scheme, host and port, with no path. It must start with `https:`; `http:` works only for a relay on the same machine. Every device of a database gives the same one.

A database that syncs is also encrypted on disk, so give `encryption` too ([Encryption at rest](encryption-at-rest.md)). To keep the file plain on purpose, for example on a server whose disk is encrypted already, give `encryption: false`. A database in memory takes neither.

Then, on the **first** device only:

```ts file=samples/types/sync.ts region=create
```

`create` starts syncing the database, with the records it already holds. It returns the **recovery words**. Show them once, for the person to write down: CairnDB keeps no copy.

From then on, the database syncs each time it opens. To add the person's other devices, [pair them](sync/devices.md#add-a-device).

:::danger The words are the only way back if every device is lost

With them, a new device [gets the database back](sync/devices.md#recover-with-the-words) from the relay. Without them, no one can bring it back: not you, and not CairnDB's maintainers. Ask the person to write them down and keep them somewhere safe, away from the device.

:::

## What the relay sees

![On the left, a device sees a product with its name, price and photo. On the right, the relay sees three sealed boxes, each with a device's id, a number or kind, a size and a time.](img/relay-sees.svg)

The relay carries sealed boxes. It cannot open them, or change them without a device noticing. It can hold back the newest ones. It does see who sent each box, when, and roughly how large it is, and which device downloads which file. See [Run a relay](relay.md#what-the-relay-sees), and [the full list](security/claims.md#what-the-relay-sees).

## Show the status

```ts file=samples/types/sync.ts region=status
```

The `syncStatus` event gives the status each time it changes, and `db.sync.status()` reads it at any time. Most apps need three fields:

| Field | What it holds |
|---|---|
| `state` | `upToDate`, `syncing`, `connecting`, `joining`, `waiting` (before it tries again, or for a key from another device), `stopped` or `off` |
| `pendingUp` | How many of this device's changes the relay does not have yet, counted in transactions |
| `error` | The last error's name, and when sync tries again |

[Every field](sync/options.md#status) is on the options page.

## Choose when to sync

By default a device sends a write at once, or within two seconds while more follow, and gets others' changes as soon as the relay has them. During long editing it sends every ten seconds. Nothing waits for that: writes are stored on the device first.

| To | Do this |
|---|---|
| sync every 30 seconds, or only when you say so | give `when: "interval"` or `when: "manual"` |
| sync now | `await db.sync.syncNow()` |
| send the writes gathered so far | `await db.sync.flush()` |
| turn sync off, and on again | `await db.sync.stop()`, `await db.sync.start()` |

See all the [options](sync/options.md).

## Before you ship

- **Show the recovery words**, and say what they are for.
- **Protect the device's keys** in Node, with [`deviceKeysKey`](sync/devices.md#protect-a-devices-keys).
- **Let people see and remove their devices.** Read [what removing a device does not do](sync/devices.md#what-removing-does-not-do).
- **Run a relay with HTTPS**, and decide [who may create databases on it](relay/access.md).
- **For a web app, list its address on the relay** (`CAIRNDB_RELAY_ALLOWED_ORIGINS`), or the relay refuses its pages: see [Let web apps in](relay.md#let-web-apps-in).
- **If records hold secrets beside text that other people choose**, such as messages from outside, turn compression off: see [When to turn compression off](sync/options.md#when-to-turn-compression-off).
- **Show conflicts in your app.** A phone that was offline for months can bring some when it comes back: see the first limit below.

## Limits

- **A device that was offline for a long time can bring conflicts.** What a person changed on it stays as old as it is. Where another device changed the same field meanwhile, the record shows a [conflict](core/conflicts.md) that keeps both changes. With `lastWins`, only the change made later by the clock stays. A record that was deleted elsewhere comes back, by default with a conflict, if the person had edited it on that device. In a collection with `onDelete: "deleteWins"`, an old delete also hides the newer changes to that record. Counters add up, and each change counts once. Of two changes to one field that were both made on that device, the newer one replaces the older without a conflict.
- **A database only grows.** Its log keeps every value that a later change replaced, on every device. Deleting a record does not make the file smaller.
- **A database stays with its relay.** Moving to another relay is not supported. Given another `relay`, its logins fail until you give the first one again.
- **A relay with [token admission](relay/access.md#admission-by-token) does not work from the package yet.**
- **Never restore a machine from a snapshot of its disk and let it sync.** It would give new changes the numbers of old ones. Delete the database on it and pair it again: see [Copied databases](core/copied-databases.md).
- **A new device may have to wait for a good copy.** It downloads a sealed copy of the database from the relay. When that copy arrives damaged, or its download keeps breaking off, sync tries again after a minute, then after twice as long each time: up to an hour, or up to a day for a damaged copy. The status shows the error `snapshotRequired` with the time of the next try, and for a damaged copy the notice `snapshotNotTaken`. Opening the database again tries at once; so does `syncNow()`, except for a damaged copy. The same error, with the state `waiting`, shows on a device that missed changes the relay has deleted, until another device makes a copy that holds them. Changes that only lost devices held do not come back. When the app closes during the download, the part that came is lost. The next time, sync fetches the changes in small batches and keeps each one, while the relay still has them. A relay deletes changes that such a copy holds after 30 days, unless its operator sets another time; after that, the download has to finish while the app stays open.
- **A device whose copy does not match the others stops syncing.** That can happen when the sealed copy it started from was wrong. The status shows the notice `forkSuspected`. If you put this device's files or its whole computer back from a backup and `pendingUp` is above 0, do not delete the database: it holds changes that no other device has. Wait a day, and it goes on by itself. If you suspect one of your devices, [remove it](sync/devices.md#remove-a-device). In any other case, export what only this device has, delete its database, and pair it again.
- A database that syncs needs `durability: "full"`, the default. With `"normal"`, or with neither `encryption` nor `encryption: false`, `createDatabase` fails with [`invalidValue`](generated/errors.md#invalid-value).
- **A single large write needs a steady connection.** On a slow connection, CairnDB sends and fetches changes in smaller parts and keeps every part that arrives. But one write goes whole, up to 5 MB, and needs at least 16 KB a second; this device's later changes wait behind it. Keep large content in [attachments](attachments.md), which are sent in parts.
- Each database opens its own connection to the relay.
- A relay may send messages of at most 6 MiB. In Node, CairnDB ends the connection before a larger one is in memory, and never accepts compressed messages. A browser cannot be told either limit, so a hostile relay can make the tab that holds the database run out of memory. Your data is not harmed; use a relay you trust to stay up.
- An app that imports `cairndb/sync` downloads the build that can encrypt, which adds about 600 KB (gzipped) in a browser. [Encryption at rest](encryption-at-rest.md) and [attachments](attachments.md) use the same build.

## Learn more

- [Devices](sync/devices.md): add, name and remove devices.
- [Sync options and status](sync/options.md)
- [Files and sync](attachments/sync.md)
- [Run a relay](relay.md)
- [Glossary](getting-started/glossary.md)
- [Sync specification](https://github.com/cairndb/cairndb/blob/main/spec/sync.md)
