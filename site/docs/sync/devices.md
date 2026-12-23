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

Give the fingerprints of the devices to remove. Call `syncNow()` first, and remove once the status is `upToDate`: writes of the removed device that this one has not received yet are set aside.

| Call | Use it when |
|---|---|
| `removeDevices(fingerprints)` | another device was lost, sold or replaced |
| `leave()` | this device should stop syncing; it first sends what it wrote |
| `reset(recoveryWords, keep)` | a device is lost and no other can remove it: removes every device except those in `keep` |

**Bring a removed device back with `reset` within 90 days, or not at all.** After that the relay has deleted what the device wrote after its removal. If you still keep it, it can no longer send its changes, and your other devices can show different records with no sign of it. If that happened, reset again without the device, and pair it as a new one. A device keeps at most 16 MiB of what a removed device wrote after its removal (64 MiB for all removed devices together, and nothing for a device that a removed device added); the rest is on the relay only.

A device that was removed gets [`deviceRemoved`](../generated/errors.md#device-removed) from calls that need a current device.

### What removing does not do

Removing a device protects **what is written after the other devices learn of it**, and nothing before:

- **It keeps what it read**, and the keys it had. With the relay's help it can still fetch old changes and read them.
- **A device that is offline** goes on encrypting under the old keys until it learns of the removal, and the removed device can read what it writes meanwhile.
- **A relay that works with the removed device can let it go on.** It can hide the removal from other devices, which notice only when they compare their device lists. Such a device, or a thief with a device, can also remove the person's other devices, until the person resets with the recovery words.
- **A relay can refuse a removal for good.** This device then seals nothing more, so the removed device reads none of its writes, but they wait to be sent, with no other sign, until you remove that device again or reset.
- **There is no forward secrecy**: a key taken today also reads what was sealed under it before. Whoever gets one of the database's keys can read every change made under it until the key changes, at a removal, a reset, or after a `batchConflict`.

[Claims and limits](../security/claims.md#what-a-removed-device-keeps) has the full list.

## Recovery words

`create` gives 24 words (`create({ words: 12 })` gives 12) that only the person keeps.

- **What they do:** a device that still has the database resets its device list with them, when another device is lost and no device can remove it.
- **What they do not do yet:** bring the database back on a new device. If every device is lost, the data is lost, even with the words. This is [planned](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md).
- **Do not store them on the device.** A thief who gets them holds the person's identity and can reset the device list whenever they like.

If syncing cannot start, `create` still returns the words, and a `syncStartFailed` event gives the error. Call `start()` to try again.

## Learn more

- [Sync options and status](options.md)
- [Security](../security.md)
- [Glossary](../getting-started/glossary.md)
- [Sync specification, sections 6 and 9](https://github.com/cairndb/cairndb/blob/main/spec/sync.md): the device list and pairing.
