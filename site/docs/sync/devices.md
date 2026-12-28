---
title: Devices
description: Pair a new device, name devices, protect their keys, and remove one that is lost.
---

# Devices

A database that syncs keeps a signed list of its **devices**. This page shows how to add one, how to tell them apart, and how to remove one.

## Add a device

A new device joins by **pairing**: it reads a code from a device that already syncs, and a person checks that both screens match.

![A laptop shows a code, a new phone scans it, and both show the digits 3f9a 01c2 77de b450. The person presses Confirm on the laptop, and the records arrive on the phone.](../img/pairing.svg)

On the device that syncs, make a code and ask the person to compare:

```ts file=samples/types/sync.ts region=pair-current
```

On the new device, open an **empty** database and read the code:

```ts file=samples/types/sync.ts region=pair-new
```

The digits are the start of the new device's **fingerprint**, a name for its keys. Do not skip the comparison, and show at least 16 digits: it is what stops someone else who saw the code from joining first.

### Type a code instead

Where a camera is not at hand, `pairingCode("typed")` gives twelve characters to type. The person then compares a six-digit code, and confirms on **both** devices:

| On | Event | What to do |
|---|---|---|
| the device that syncs | `asksToJoin`, with `comparison` | Show `comparison`. If it is the same on both, call `confirmPairing(event.pairing)`. |
| the new device | `compare`, with `comparison` | The same. |

[Sync two devices](first-sync.md#4-pair-the-phone) shows it in code. An app that skips this comparison lets a dishonest relay slip in keys of its own, or make the new device join a database of the relay's: see [Security](../security/claims.md#pairing).

### When pairing fails

- A pairing lasts at most 10 minutes. One that fails sends a `pairing` event of kind `failed` with the reason ([`pairingFailed`](../generated/errors.md#pairing-failed)). Start again with a new code.
- Pairing into a database that holds records fails with [`databaseNotEmpty`](../generated/errors.md#database-not-empty).
- If the first device never finishes adding the new one, the new one gets a `syncJoinFailed` event and stops syncing. Delete that database and pair again.

## Name a device

```ts file=samples/types/sync.ts region=device
```

A device keeps its fingerprint for as long as it keeps its keys. The same fingerprint is in the status's `devices` list and in pairing events, so you can store a name such as "Anna's phone" under it. `fingerprint()` gives `undefined` while the database does not sync.

## Protect a device's keys

Each device has keys of its own. Whoever has them can read and change this database's synced data, from anywhere, as this device. CairnDB never keeps them in the database file.

| Where | How they are kept | What to do |
|---|---|---|
| Node | in the [device folder](../platforms/node.md#the-device-folder), **unsealed**, with a warning printed once | Give `deviceKeysKey`: 32 bytes from the system's keychain or another secret store, the same at every open. |
| Browsers | encrypted under a key the browser keeps for your site | Works without a setting, but a copy of the whole browser profile holds the keys and what opens them. To protect against that, give `deviceKeysKey` from outside the browser, such as from your server. Page script cannot read the browser's key, but it can use it: see [Security](../security.md#in-the-browser). |

`deviceKeysKey: false` keeps them unsealed in Node on purpose, without the warning.

If you start giving `deviceKeysKey` later, CairnDB seals the keys under it, in Node and in browsers, and leaves no unsealed copy in its files. The first `deviceKeysKey` you give is taken as the right one, so give the same bytes at every open. A backup of the folder made before still holds one, and so may the disk itself, since many disks do not overwrite in place.

The keys belong to the place the database file is in. A file moved or copied elsewhere finds none, and its sync calls fail with [`keyUnavailable`](../generated/errors.md#key-unavailable): pair it again as a new device.

## Remove a device

```ts file=samples/types/sync.ts region=remove
```

Give the fingerprints of the devices to remove. You can call this at any time, also with no connection. CairnDB keeps the request, and makes the removal once it is connected and has what the removed device sent so far.

| Call | Use it when |
|---|---|
| `removeDevices(fingerprints, { anyway }?)` | another device was lost, sold or replaced |
| `leave({ anyway }?)` | this device should stop syncing |
| `reset(recoveryWords, keep, { anyway }?)` | a device was stolen, or a thief keeps adding devices: removes every device except this one and those in `keep`, and undoes what the removed ones cut off |
| `cancelChange()` | the person changed their mind before the removal, leave or reset was made |

**A removed device cannot come back.** To use it again, [pair it](#add-a-device) as a new device, with an empty database. So if a device was removed by mistake or by a thief, first [export](../core/export-import.md) **everything** from it, not only the changes it had not sent. A removal can also set aside changes that the device did send: the other devices then no longer show them. A reset brings those back if it does not keep the device that made the removal. Save its [attachments](../attachments.md) yourself, since an export leaves them out.

A device that was removed gets [`deviceRemoved`](../generated/errors.md#device-removed) from calls that need a current device. Its records stay readable, and it can still write, but nothing it writes reaches the others.

### While a removal waits

The status field `change` holds the removal, leave or reset that is not made yet, and `change.waitsFor` says why:

| `waitsFor` | What is missing | What helps |
|---|---|---|
| `connection` | A connection to the relay | Go online |
| `batches` | The last changes the removed devices sent | Nothing to do: it goes on without them after two minutes online with no progress. To go on at once, call again with `{ anyway: true }`. Changes that did not arrive are set aside |
| `unproven` | A reset would leave out changes that a removal cut off, since this device cannot fetch or check them. `change.missing` says from which device, and how many batches (groups of changes). After a theft the number can be far too high: a thief's device can name changes that never existed | Stay online, in case they come. This wait does not end by itself. `{ anyway: true }` goes on without them, and **they are lost for good** |
| `loading` | This device has not loaded the database, and the devices it removes may be the only ones that can give it the records | Open the app on another device. This wait does not end by itself. `{ anyway: true }` ends it, but **if no other device holds the records, all of them are lost for good** |
| `ownWrites` | This device still sends what it wrote, also what a relay [lost and needs again](../relay/operate.md#what-a-restore-brings-back): before it leaves, or before a removal or reset of its own earlier entry in the list | Stay online. A removal or reset goes on once nothing was sent for two minutes online. With `leave({ anyway: true })` it leaves once the number of unsent changes has not gone down for two minutes online. An app that writes as fast as it sends gets there too, so stop writing first. The other devices never get what was not sent |
| `attachments` | [Files](../attachments.md) this device put are not on the relay yet: before it leaves. `pendingAttachments` in the status counts them, and `change.notUploaded` names those the relay refused or this device cannot read | Stay online. This wait does not end by itself for a file that is refused, or cannot be read, each time. `leave({ anyway: true })` leaves without the files, and **the other devices never get them** |
| `otherDevice` | Another device has not said yet that it holds everything a leaving device holds | Open the app on another device. Or call `leave({ anyway: true })` |
| `words` | A reset waits for the recovery words again, after a restart. A `syncIdentityNeeded` event says so too | Call `sendReset(recoveryWords)` |
| `relay` | The relay's answer | Stay online |

If you call `removeDevices` again while a removal waits, the devices add up. `anyway` counts only for the devices you give it for: the others still wait for their last changes.

A reset takes the place of a removal that waits. If the reset is not made, or you cancel it, that removal waits again; call `cancelChange()` once more to give it up too.

CairnDB asks for one kind of removal itself: of this device's own earlier entry in the list, when someone put other bytes where this device's next changes belong on the relay. The device then takes new keys and sends its changes under them. If you cancel that removal, it comes back. A removal you ask for goes first.

What this device writes while a removal or a reset waits is stored as always, and sent once the change is made. The removed device cannot read it.

### Changes that were left out

The notice `batchesLeftOut` says that changes which a device wrote were left out, mostly by a removal or a reset. The other devices do not show them. It has two fields: `device`, the device that wrote them, and `batches`, how many groups of changes. One group can hold many changes.

There are three reasons for it:

- **They did not arrive in time.** The device that made the removal or the reset did not have them, and went on without them.
- **They were written before this device's files were copied or restored**, and the old entry in the list was removed before they were sent, by another device or while it was not clear that no other copy has them. This device cannot tell whether another copy sends them too. If it sent them again, a counter could count them twice.
- **The relay lost earlier changes of this device, and has others in their place.** The changes that waited behind them cannot go there any more. Some may have reached other devices before the loss, so this device does not send them again.

There can be several such notices for one device: add up their `batches`. In rare cases the app is told of the same groups again after a restart.

Show the person which device it was, and roughly when. If that device still opens, [export](../core/export-import.md) its records, compare them with the others, and write what is missing again. Then call `clearNotices()`. The notice stays until then, also after a restart.

More can be missing than the notice counts:

- **Later edits of a record that only a left-out group created.** The edit itself is sent, but the other devices have no record to show it on, so they show nothing.
- **Only groups written under the entry that was removed are counted.** What this device wrote later, under its new entry, is not in `batches`, also when it does not show for the reason above.

So compare whole records, not only the number.

### Changes that only this copy holds

The notice `onlyInThisCopy` says that this device holds changes that no other device has, and does not send them. It has two fields: `device`, the entry in the device list they were made under, and `changes`, how many there are.

It appears after a database file was [copied or put back from a backup](../core/copied-databases.md) while it held changes that were not sent yet. Another copy of the file may still send the same changes. If this one sent them too, a counter would count them twice, so this copy leaves them to the other one. `state` can say `upToDate` meanwhile.

- **The other copy still works:** open it and let it sync. The notice goes once its changes arrive.
- **The other copy is gone:** remove the entry in the notice's `device` with [`removeDevices`](#remove-a-device), **on this device**. It then sends the changes itself, and the notice goes.

Ask the person first. If the other copy still works, it is removed from the database, and what it has not sent is lost. Removing the entry on another device does not help: that device does not hold the changes.

In rare cases this device cannot be sure that no other copy has the changes. Then it keeps them out, and the notice becomes [`batchesLeftOut`](#changes-that-were-left-out).

`clearNotices()` does not remove this notice.

### Leave

`leave()` first sends what this device wrote, and uploads the [files](../attachments.md) it put. Then it waits until another device says that it holds everything this one does, which takes about a minute while another device is online. The two minutes in the table add up over connections, so they also pass in an app that is opened for a minute at a time.

The relay can refuse a file, for example because it is too large or the database has no room left there. `change.notUploaded` then names it while the leave waits: a list of `{ attachments, reason }`, where each attachment has its `collection`, `key` and `id`, and `reason` is an error name such as `tooLarge` or `quotaExceeded`. It also names a file this device cannot send: with the reason `tampered` the file is damaged, and with `storage` it could not be read several times in a row. Show the person which files they are, and let them choose:

- save the files elsewhere, then call `leave({ anyway: true })`
- remove the files from their records; the leave then goes on by itself
- stay, with `cancelChange()`

The last device of a database has no other to wait for, so it leaves only with `leave({ anyway: true })`. After that no device can sync the database. If another device exists but has not loaded everything yet, `anyway` can lose for it what only this device held.

### Two removals at once

The relay takes one change to the device list after the other. If two devices remove each other, the first removal to reach the relay counts, and the other device is removed.

So **remove a stolen device soon**: a thief with an unlocked device can remove the person's devices too, if they are first. Writing without pause does not save a thief's device from being removed, and neither does adding devices. Both can delay it: the relay may take up to 10 minutes to accept a removal when the thief's devices sent changes that no other device can read. The devices a thief added stay in the list until you remove them too, and each can go on adding others. If you cannot keep up with removing them one by one, use `reset`, which removes them all at once.

If a thief has removed all the person's other devices, the recovery words take the database back: see [After a theft](#after-a-theft).

### What removing does not do

Removing a device protects **what is written after the other devices learn of it**, and nothing before:

- **It keeps what it read**, and the keys it had. With the relay's help it can still fetch old changes and read them.
- **A device that is offline** goes on encrypting under the old keys until it learns of the removal, and the removed device can read what it writes meanwhile.
- **A relay that works with the removed device can let it go on.** It can hide the removal from other devices, which notice only when they compare their device lists. Through such a relay, a removed device can also remove the person's other devices, and set aside what they wrote. A reset with the recovery words brings those writes back; the devices that were removed are paired again.
- **A relay can keep refusing a removal.** This device then sends nothing more, so the removed device reads none of its writes. The status shows the removal in `change` and the relay's answer in `error`, and CairnDB tries again until you call `cancelChange()`.
- **There is no forward secrecy**: a key taken today also reads what was sealed under it before. Whoever gets one of the database's keys can read every change made under it until the key changes, at a removal, a reset, or after a `batchConflict`.

[Claims and limits](../security/claims.md#what-a-removed-device-keeps) has the full list.

## Which call helps

| What happened | What to do |
|---|---|
| A device is lost, sold or replaced, and you have another | [`removeDevices`](#remove-a-device) |
| Every device is lost, and you have the words | [`recover`](#recover-with-the-words) on a new device |
| A thief has a device, or removed some of yours, and you have the words | [`reset`](#after-a-theft) on a device that is still in the list |
| A thief removed all your devices, and you have the words | [`recover`](#recover-with-the-words) on a new device, then [`reset`](#after-a-theft) |
| The words are lost, or someone else has them | [Start over](#start-over) |
| The relay is gone for good, or you do not trust it | [Start over](#start-over) with another relay |
| Every device is lost, and so are the words | Nothing brings the data back |

## Recovery words

`create` gives 24 words (`create({ words: 12 })` gives 12) that only the person keeps.

- **They bring the database back** on a new device when every other device is lost, or when a thief removed them all.
- **They reset the device list**, for example when a thief keeps adding devices.
- **Keep them safe.** Whoever has them can get the whole database, and can reset the device list. Without them, and without a device, no one can bring the data back. If you lose them while you still have a device, [start over](#start-over).
- **Do not store them on the device.** A thief who takes the device then has them too.

If syncing cannot start, `create` still returns the words, and a `syncStartFailed` event gives the error. Call `start()` to try again.

### Recover with the words

On the new device, open the database under a name that has never been used there, so that it is empty. Then:

```ts file=samples/types/sync.ts region=recover
```

The `recovery` event says how it goes:

| `kind` | What it means | What to do |
|---|---|---|
| `joining` | The database is found. The device loads it, and `status().state` is `joining` until the records are there | Wait |
| `several` | The words made more than one database; `databases` names them, each with its `syncId` | Let the person choose, and call `recover` again with `{ syncId }` |
| `failed` | Nothing was changed. `reason` says why: `notFound` (this relay has no database of these words), `offline`, or the name of the relay's error | Check the words and the `relay` option, or try again later |

If the app closes before the device has loaded the database, the recovery goes on at the next start. If `status().needsWords` is `true` then, or a `syncIdentityNeeded` event arrives, ask for the words and call `recover` again. A recovery logs in to the relay three times, and the relay allows 10 logins a minute from one address. Leave a minute between tries when it answers `rateLimited`.

**To give up a recovery that waits for the words**, call [`db.deleteDatabase()`](../core/database.md) and open a new one. The words can still bring the database back later. If the device was already added, it shows in the device list: remove it there.

From then on the device is one like any other: it syncs, pairs more devices and removes others.

**Show the device list at once, and offer to remove the lost devices.** They are still in the list: each one can read what is written from now on, and holds back the clean-up of old data. Which call to use:

- `reset(recoveryWords, keep)` if a device may be **stolen**, or if you cannot tell. `keep` names the devices the person still has. `reset(recoveryWords, [])` keeps only this one: **every other device is then paired again**, with an empty database.
- `removeDevices` if a device was only mislaid. Nothing else changes, and a mislaid device that turns up before it is removed goes on as before. This does not undo what a thief's device removed. If the notice `resetAdvised` is there, use `reset`.

**The notice `resetAdvised`** stays until its cause is gone, also when your app clears it. Until the reset, a device you pair can wait in `joining`, and the relay cannot clean up old data.

**The notice `snapshotOfRemovedDevice`** means that the relay had only a copy of the database made by a device that was since removed. If that device may have been a thief's, let the person check the records.

What recovery does **not** bring back:

- **changes that a lost device had not sent.** Only what reached the relay comes back; attached files too;
- **changes under a key that the words do not open.** This happens only if someone else controlled one of the devices. The notice `keyNotRecovered` says so;
- **a database that is no longer on the relay**, for example when the relay lost its own data. Back the [relay](../relay.md) up.

### After a theft

**The usual case: one device is stolen, and another is still in the list.** On that other device, for example the laptop when the phone is stolen, call `reset(recoveryWords, keep)`, with the fingerprints of the devices the person still has. It removes the stolen device and every device the thief added, and brings back what the thief's removals had set aside. The devices in `keep` go on as they are.

**The thief removed all the person's devices.** Then:

1. On a new, empty device, [recover with the words](#recover-with-the-words). If the thief's device removes the new one before it is done, start again.
2. As soon as the status is no longer `joining`, call `reset(recoveryWords, [])`. It removes every other device, those the thief added too, and brings back what the thief's removals had set aside.
3. [Pair](#add-a-device) the person's other devices again, each with an empty database. First [export](../core/export-import.md) from a removed device what only it held.

Do this soon: 90 days after a removal, the relay deletes the changes that the removal set aside. A thief keeps what the device had read. What the thief wrote or deleted before the reset stays in the records.

The reset keeps nothing of what the devices it drops had decided. If one of them had removed another device for a good reason, what that device had sent counts again too. The device stays removed. The notice `removalUndone` names each such removal: `device` was removed, `by` had removed it. It stays in the status until you call `clearNotices()`, also after a restart.

If you kept the thief's device in a reset by mistake, and devices added since do not show all records, call `reset(recoveryWords, [])` and pair the others again. If it waits with `unproven`, and no other device or backup has more of the removed device's changes, call it again with `{ anyway: true }`. Only a reset that keeps no other device can undo every cut-off that the thief named.

Before the reset is made, the device checks everything the relay holds from the removed devices, so a long history takes a while. If some of it cannot be checked, the reset waits with [`unproven`](#while-a-removal-waits), and the person decides. Meanwhile the device asks the relay again from time to time, and goes on by itself if the rest can be checked after all.

If the device cannot load the database, a reset waits with `loading`. `{ anyway: true }` ends that wait, but **the records are then lost for good** unless another device holds them and `keep` names it.

## Start over

Starting over makes the records of **one device** the first of a new database, with new keys and new recovery words. Use it when the words are lost or stolen, or the relay is gone or not trusted. The old words, keys and devices cannot read or write the new database.

```ts file=samples/types/sync.ts region=start-over
```

The new database goes to the relay in the `relay` option. To use another relay, open the database with that one first.

**No other device follows.** So before you start over:

1. Choose one device, the one with the most complete records. Never start over on two: their databases cannot be joined.
2. Stop the others, and [export](../core/export-import.md) from each, with `setAside: true`. Keep the files, and save the [attachments](../attachments.md) that only that device holds.
3. Start over on the chosen device, and show the person the new words.
4. Wait until `status().pendingUp` is 0 before you close the app or pair a device.
5. [Pair](#add-a-device) each other device again, with an empty database. Import from its file what is missing.

Never start over without asking the person, also not when the notice `needsReset` arrives.

### What the preview shows

`previewStartOver()` changes nothing. Show the person what it returns, since only they can tell an honest device from a stolen one:

| Field | What it holds |
|---|---|
| `setAside` | For each device with changes that were set aside: its `fingerprint`, whether it is this device (`thisDevice`) or its earlier keys (`earlierKeysOfThisDevice`), who removed it (`removedBy`, below), the number of `transactions`, of `records` they change and of those they delete (`deleted`), and the time of the first and last (`firstWrite`, `lastWrite`), by that device's clock. `staysOut` says how many transactions the new database leaves out. `dependent` of these stay out only because they build on others that do. `maybeOwn` of them may be this device's own work, see [below](#work-with-earlier-keys) |
| `missingAttachments` | How many files the records name that this device has not downloaded. The new database never gets them |
| `unreadBatches` | How many groups of changes the old relay has that this device has not read, or `null` while it is offline |
| `token` | What to give to `startOver`. If the outcome has changed since, or the database already started over, the call fails with [`invalidValue`](../generated/errors.md#invalid-value) and changes nothing: show a new preview |

`removedBy` lists everyone who removed the device, each with a `kind`:

| `kind` | Who removed it | Its changes, by default |
|---|---|---|
| `thisDevice` | This device | stay out |
| `keysOfThisDevice` | Someone with this device's keys, but this device does not know that it was itself. A thief with a copy of its files can do that. So could this device, before its file was put back from a backup | come back |
| `device` | The device with the `fingerprint` given there. If that is its own, it left | come back |
| `recoveryWords` | Someone with the recovery words | come back |

With several kinds, `thisDevice` decides. Ask the person about every device that this device did not remove: a thief can remove honest devices, and also devices of their own.

#### Work with this device's earlier keys {#work-with-earlier-keys}

A device makes new keys when its file was [copied or put back from a backup](../core/copied-databases.md). If its earlier keys were removed later, changes made with them can be set aside. Who made those is not always clear: a copy of the file, which a thief may have, or this device before the backup was put back. `maybeOwn` says how many of these changes would stay out.

If `maybeOwn` is above 0, `startOver` without `leaveOut` fails with [`invalidValue`](../generated/errors.md#invalid-value). Ask the person, and call both functions again with `leaveOut`:

- They put back a backup, and know of no other copy: do not name the earlier keys, so the changes come back.
- Someone else has a copy: name the `fingerprint` of the earlier keys, so the changes stay out.

`leaveOut` replaces the default, so also name the other devices that must stay out: those with `leftOut` in the first preview.

A file that was put back from a backup does not know the keys this device made after that backup. It shows them as another device, and `maybeOwn` does not count their changes. So after putting back a backup, show the person every device with `staysOut` above 0 and ask whether it could be this one.

### Options {#start-over-options}

Give `leaveOut` and `anyway` to both calls, with the same values.

| Name | Type | Default | What it does |
|---|---|---|---|
| `leaveOut` | list of fingerprints | the devices that this device removed itself | Leaves out what these devices wrote after they were removed. `[]` leaves out nothing. A device that is not removed is refused with `invalidValue`, since nothing would be left out. Changes that build on something left out stay out too, also those this device made |
| `anyway` | boolean | `false` | Starts over although this device has not loaded the whole database, or a recovery waits for the words. The new database then has only what is here |
| `words` | `12` or `24` | `24` | Of `startOver`: how many recovery words to make |
| `admission` | bytes | none | Of `startOver`: a fixed value your relay asks for to accept a new database, as in `create`. For a relay with token admission, give the option [`admissionToken`](../relay/access.md#admission-by-token) instead: both together fail with `invalidValue` |

### Limits of starting over

- **`leaveOut` does not undo what a thief did before the removal**, or what a device did that nobody removed. Those changes are in the records.
- **The relay hears of the new database last.** If it refuses, the status shows `admissionRefused`, and the old sync is already gone. Call `syncNow()` to ask again, or start over with another `admission` or relay.
- **If the app ends before the person has the new words**, they are lost. Start over again.
- **If the status is `stopped` with the error `firstUploadStopped`**, someone put other data where this device's first upload goes. Nothing is lost here: start over again.
- **Do not copy the file before `pendingUp` is 0.** What a copy on another device had not sent, only the original sends.
- **A copy of the file made before**, on this device too, opens, but its sync calls fail with [`keyUnavailable`](../generated/errors.md#key-unavailable). Export from it instead.
- **The old database stays at the old relay** until its operator deletes it. If both databases are at one relay, it can tell that they belong together, by the attachments' addresses. Someone with the old records can open an old attachment that a relay gives them.
- **Changes of more than 512 devices** are too many, and the preview fails with `invalidValue`. Export the records, and import them into a new database.
- History and conflicts that your app shows have new device ids. Read them again.
- A large database takes a while. The event `startOverProgress` says how many transactions are done.

## Learn more

- [Sync options and status](options.md)
- [Security](../security.md)
- [Glossary](../getting-started/glossary.md)
- [Sync specification, sections 6 and 9](https://github.com/cairndb/cairndb/blob/main/spec/sync.md): the device list and pairing.
