---
title: Sync options and status
description: Every option of sync(), every field of the sync status, and the methods of db.sync.
---

# Sync options and status

The full lists behind [Sync](../sync.md). Most apps give only `relay`.

## Options

Give them to `sync()`. An option outside its values makes the sync calls fail with [`invalidValue`](../generated/errors.md#invalid-value), naming it.

### The relay and the keys

| Name | Type | Default | What it does |
|---|---|---|---|
| `relay` | string or URL | required | The relay's address: scheme, host and port |
| `start` | boolean | `true` | Whether a database that synced before starts syncing when it opens. With `false`, it stays off until `db.sync.start()`. In [several tabs](#sync-in-several-tabs), only the first one to open the database decides |
| `appToken` | string | none | Your app's sign-in token, for a relay that [checks it](../relay/access.md#add-your-own-sign-in). `setAppToken` takes its place |
| `admissionToken` | function | none | Gets the token for a new database from your server, for a relay with [token admission](../relay/access.md#admission-by-token). It gets the database's sync id and returns the token's bytes, or a promise of them. Not together with a fixed `admission`: that fails with `invalidValue` |
| `deviceKeysKey` | `Uint8Array` of 32 bytes, or `false` | Node: none; browsers: a key the browser keeps | Seals this device's keys: see [Protect a device's keys](devices.md#protect-a-devices-keys). Give the same bytes at every open. The object `sync()` returns keeps a copy, so that the same options open the database again; CairnDB wipes its other copies when the database closes. `false` keeps the keys unsealed in Node, with no warning; browsers treat it as no value |

### When devices exchange changes

| Name | Type | Default | What it does |
|---|---|---|---|
| `when` | `"live"`, `"interval"` or `"manual"` | `"live"` | As soon as the relay has changes, on a timer, or only when you call `syncNow` |
| `interval` | number (ms) | 30,000 | Time between exchanges with `when: "interval"` |
| `batchWindow` | number (ms) | 2,000 | How long writes gather after a send, to go together. The first write after a pause goes at once. 0 makes none wait |
| `steadyBatchWindow` | number (ms) | 10,000 | The same after five sends in a row, so that long editing uses less data. Set it to 2,000 for changes to arrive sooner while someone keeps typing |
| `reportInterval` | number (ms) | 3,600,000 | How often a device tells the others which changes it holds, from 10,000. When others wait for it, it tells them after a minute. With a longer time, `devices` shows older report times, and old changes and files leave the relay later |
| `reconnect` | `{ first, max }` (ms) | 1,000 and 60,000 | How long to wait before connecting again, doubling each time |

### Files

| Name | Type | Default | What it does |
|---|---|---|---|
| `attachmentDownload` | `"onDemand"`, `"all"` or `{ upTo: bytes }` | `"onDemand"` | Which files are downloaded without a read |
| `attachmentRetryMax` | number (ms) | 3,600,000 | The longest wait before a file the relay does not have is asked for again |
| `attachmentStore` | `"sync"` or `"none"` | `"sync"` | `"none"` keeps each file on the device that put it |

[Files and sync](../attachments/sync.md#options) explains when to change them.

### Rarely needed

| Name | Type | Default | What it does |
|---|---|---|---|
| `pairingLifetime` | number (ms) | 600,000 | How long a pairing lasts, from 60,000 to 600,000 |
| `transferTimeout` | number (ms) | 300,000 | How long a request that moves up to 1 MiB of a file waits; for a copy of the database a new device downloads, as long for each MiB |
| `maxSnapshotBytes` | number | 1 GiB | The largest copy of the database a new device downloads when it joins. From 1 MiB; more than 1 GiB counts as 1 GiB. It counts at its full size, before compression, and opening it can take about twice that in memory. A larger one is not taken, and not asked for again while the database is open: the notice `snapshotNotTaken` gives the reason `tooLarge`. To take it, open the database again with a higher value. A device makes no copy larger than its own value either, so give every device the same value. If the database outgrows it, new devices start from the last copy that was made and the changes after it. Once the device that made that copy is removed, or leaves, new devices may be unable to join: they stay `joining`, and the others show `waiting`. Then open the database with a higher value on a device that has all the data, and on the new one |
| `compressBeforeEncryption` | boolean | `true` | Whether this device compresses the changes and the copies of the database it sends, before it encrypts them. Files are not compressed. See [when to turn it off](#when-to-turn-compression-off) |
| `wasmUrl` | URL or string | next to the package | The address of the encryption build's wasm file, if you serve it elsewhere |

`sync` also takes `catchUpMemory`, `deadAfter`, `joinRetry`, `keepAlive`, `maxBatchBytes`, `paddingMinimum`, `replyTimeout`, `retryLater`, `snapshotBytes`, `snapshotTransactions` and `waitingBatchAge`. The [specification, section 16](https://github.com/cairndb/cairndb/blob/main/spec/sync.md#16-options) gives their meaning and ranges.

### When to turn compression off

Compressed data is smaller when the text in it repeats. So the size of what a device sends says a little about its content, and the relay sees sizes.

That matters only for an app that does all of this:

- its records hold a **secret**, such as an access token
- its records also hold **text that someone else chooses**, such as messages from outside
- it sends both together, again and again

Data goes together more often than you may think. Changes made within a few seconds do, and so does everything a device writes while it is offline. A snapshot, the copy that a new device starts from, holds the whole database.

Someone who sends such text, and who also sees the sizes at the relay or on the network, could try texts until one makes the data smaller. That tells them a part of the secret. For such an app, give `compressBeforeEncryption: false`.

Turn it off **on every device**, not only on those that write the secret: the option is about what this device sends, and any device can make a snapshot of the whole database. Every device reads both forms, so you can change it at any time.

## Status

`db.sync.status()` gives these fields, and `undefined` while the database does not sync. The status is data: your app decides what to show.

| Field | What it holds |
|---|---|
| `state` | `off`, `joining`, `connecting`, `syncing`, `upToDate`, `waiting` (before trying again, for a key from another device before it can send, for one that opens another device's changes, for changes of another device that arrived damaged, for a copy of the changes the relay deleted, because the relay refused this device's changes or lost data, or because another device needs a copy of the database that this one cannot make) or `stopped`. `upToDate` does not count changes that only this copy of the database holds: the notice [`onlyInThisCopy`](devices.md#changes-that-only-this-copy-holds) tells of them |
| `pendingUp` | Transactions of this device the relay has not stored yet, without those the notice `onlyInThisCopy` counts |
| `pendingEntries` | Changes to the device list that this device sends and the relay has not stored yet |
| `pendingDown` | Batches (groups of transactions) on the relay this device has not taken in yet |
| `lastExchange` | When the last exchange with the relay succeeded, in milliseconds since 1970 |
| `error` | The last error's name, and when sync tries again. With `admissionUnavailable`, your [`admissionToken`](../relay/access.md#admission-by-token) function failed or took too long. With `admissionRefused` or `quotaExceeded`, the relay refused to create the database: sync is `stopped` until you call `syncNow()`. `quotaExceeded` also shows when [the relay has no room](../relay/accounts.md#in-your-app) for more of a database that exists. Then sync goes on, and tries again by itself after a minute, then less and less often, at the least every hour. When something fails on the device itself, such as its disk, sync starts itself again: `state` is `waiting` until that works, and each try waits longer than the one before, up to `reconnect.max`. With `cutoffBelowSnapshot`, this device shows fewer records than the others and cannot get the rest: [export](../core/export-import.md) what only it holds, then pair it again as a new device. A relay that works as it should prevents this. With `snapshotHeldBack`, another device waits for a sealed copy of the database that this one cannot make: the copy would be larger than `maxSnapshotBytes`, or work this device sent was set aside when a device was removed. Raise the option, or [reset](devices.md#recovery-words) with the recovery words. With `relayLostData`, the relay lacks changes that it had, as after its operator [put back an older backup](../relay/operate.md#what-a-restore-brings-back). Each device sends its own again by itself. If the error stays once all devices were online, some are gone for good: [start over](devices.md#start-over), unless the operator puts the newer data back. With `relayLostRemoval`, the relay lost the removal of a device, or a reset, so **a device that was removed may be let in again**. Tell the person at once. If it does not pass by itself, [this is what to do](../relay/operate.md#what-a-restore-brings-back). With `notDevice` and `state` `waiting`, the relay does not know this device, and it waits until another device brings it back. If there is no other, start over from it, or recover on a new device |
| `pendingAttachments` | [Files](../attachments.md) this device put that the relay does not hold yet: how many (`streams`) and their `bytes` |
| `devices` | Each device of the database: its fingerprint, whether it is this device, whether it is current or removed. With `holdsBackSnapshots`, the device has not reported yet: until it does, or is [removed](devices.md), the relay keeps every change and gets no new sealed copy |
| `change` | The removal, leave or reset your app asked for that is not made yet, or `null`: its `kind` (`remove`, `leave` or `reset`), the `devices` it removes, the devices a reset keeps (`keep`), [what it waits for](devices.md#while-a-removal-waits) (`waitsFor`), what it would leave out if it were made now (`missing`), and the files that a leave still waits for and that the relay refused, or this device cannot read ([`notUploaded`](devices.md#leave)) |
| `snapshot` | The id of the relay's current snapshot (a sealed copy of the database for new devices), as the device last learned it, or `null` |
| `needsWords` | `true` after a restart in the middle of a recovery: call `recover` again with the words, to go on |
| `waitingFor` | Transactions held back until changes they depend on arrive (`transactions`), and the device ids they wait for (`deviceIds`) |
| `notices` | Things that happened that your app may want to tell the person, until `clearNotices`. Each has a `kind`, such as `deviceRemoved`, `needsReset`, [`onlyInThisCopy`](devices.md#changes-that-only-this-copy-holds) or [`batchesLeftOut`](devices.md#changes-that-were-left-out) |

The [specification, section 15](https://github.com/cairndb/cairndb/blob/main/spec/sync.md#15-sync-status-for-the-app) lists every notice.

## Methods of `db.sync`

| Method | What it does |
|---|---|
| `create({ words, admission }?)` | Starts syncing this database, as its first device; returns the recovery words |
| `start()`, `stop()` | Turns sync on or off, in [every tab](#sync-in-several-tabs) |
| `syncNow()` | Asks for an exchange at once |
| `flush()` | Sends the writes gathered so far, without waiting for `batchWindow` |
| `status()` | The status above |
| `clearNotices()` | Clears the status's `notices`. `resetAdvised` stays until a reset ends its cause, and `onlyInThisCopy` until its changes are sent |
| `fingerprint()`, `syncId()` | This device's fingerprint; the database's id on the relay |
| `recover(words, { syncId }?)` | [Gets a database back](devices.md#recover-with-the-words) on a new, empty device, when every other is lost |
| `pairingCode(kind)`, `pairWithCode(code)`, `confirmPairing(pairing)`, `cancelPairing(pairing)` | [Add a device](devices.md#add-a-device) |
| `removeDevices(fingerprints, { anyway }?)`, `leave({ anyway }?)`, `reset(words, keep, { anyway }?)`, `sendReset(words)`, `cancelChange()` | [Remove a device](devices.md#remove-a-device) |
| `previewStartOver({ leaveOut, anyway }?)`, `startOver(token, { leaveOut, anyway, words, admission }?)` | [Start over](devices.md#start-over) as a new database, when the words or the relay cannot be used |
| `setAppToken(token)` | Gives a new [sign-in token](../relay/access.md#add-your-own-sign-in) |

## Sync in several tabs

The tabs of a browser that open the same database share it, and share its sync. One tab does the work. When it closes, another takes over, and sync goes on as your app last asked, in whichever tab it asked:

- After `stop()`, sync stays off until `start()`.
- After `start()`, or a call that turns sync on, such as `create` or `pairWithCode`, it stays on.
- After `setAppToken(token)`, that token is sent.

A tab that opens later finds the same: its own `start` and `appToken` options do not change what your app asked for. If your app called none of these, the tab that does the work follows its own options, so give the same ones in every tab, `admissionToken` too.

This lasts until the last tab closes the database. The next time it is opened, the options count again. CairnDB keeps the token in memory only, never on disk or in logs.

## Learn more

- [Sync](../sync.md)
- [Glossary](../getting-started/glossary.md)
