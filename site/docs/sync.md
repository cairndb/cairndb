---
title: Sync
---

# Sync

Available from `0.1.0-alpha.1`, in Node and browsers.

**Sync** keeps a database the same on several devices of one person: each device sends the changes it made, through a **relay**, and takes in the others'. Every change is encrypted on the device, with keys the relay never sees, so the relay cannot read your records; it does see some details, such as how many devices a database has, when they sync, and when each file is downloaded (see [What the relay sees](relay.md#what-the-relay-sees)). Use it when the same person uses your app on a laptop and a phone.

:::warning Not reviewed yet

The encryption has **not been reviewed by an outside security expert**. See [Encryption at rest](encryption-at-rest.md) for what that means, and [Security](security.md).

:::

## Turn sync on

```ts file=samples/types/sync.ts region=open
```

Import `sync` from `cairndb/sync` and give its result as the `sync` option of `createDatabase`. A database that syncs is also encrypted on disk: give `encryption` too (see [Encryption at rest](encryption-at-rest.md)). The relay never sees your records, so they should not sit in the clear in the database file either. If you keep the file plain on purpose, for example on a server whose disk is encrypted already, give `encryption: false`. With neither, `createDatabase` fails with [`invalidValue`](generated/errors.md#invalid-value). A database in memory needs neither, and takes no `encryption`. `relay` is the relay's origin: its scheme, host and port, with no path; `https:`, or `http:` only for a relay on this machine. Every device of a database gives the same one. A database stays with the relay it started syncing with: given another `relay` later, its logins fail until the first one is given back. Moving to another relay is not supported. Sync is a separate part of the package: an app that never imports `cairndb/sync` (or `cairndb/encryption` or `cairndb/attachments`, which come in the same build) does not download it; it adds about 600 KB (gzipped) to what a browser loads.

```ts file=samples/types/sync.ts region=create
```

On the first device, `create` starts syncing the database, with the records it already holds. It returns the **recovery words**: 24 words that only the person keeps. Show them once, for the person to write down. They let a device that still syncs reset the database's device list when another device is lost and no device can remove it; CairnDB keeps no copy. Getting the database back from the words alone, after every device is lost, is [planned](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md): until then, keep a second device or an [export](core/export-import.md). If syncing cannot start, `create` still returns the words, and a `syncStartFailed` event gives the error; call `start()` to try again.

A database that synced before starts syncing again when it opens. Give `start: false` to `sync` to keep it off until you call `db.sync.start()`.

## Add a device

A new device joins by **pairing**: the device that syncs makes a **pairing code**, the new device reads it, and the person checks that both screens show the same thing.

```ts file=samples/types/sync.ts region=pair-current
```

On the device that syncs, `pairingCode("scanned")` gives bytes to show as a QR code; `pairingCode("typed")` gives twelve characters to type instead. When the new device asks to join, a `pairing` event of kind `asksToJoin` gives its **fingerprint**. Show its first characters, and confirm once the person saw the same on the new device. With a typed code, the event also has a six-digit `comparison` code for both screens.

```ts file=samples/types/sync.ts region=pair-new
```

On the new device, the database must be empty. `pairWithCode` takes the scanned bytes or the typed text, and gives the device's fingerprint to show. With a typed code, a `pairing` event of kind `compare` gives the comparison code; call `confirmPairing` there too. A `pairing` event of kind `joining` says the database joined: it syncs from then on. A pairing lasts at most 10 minutes; one that fails sends a `pairing` event of kind `failed`, with the reason ([`pairingFailed`](generated/errors.md#pairing-failed)). Pairing into a database that holds records fails with [`databaseNotEmpty`](generated/errors.md#database-not-empty). If the device that made the code never adds the new one in time, the new device gets a `syncJoinFailed` event and stops syncing: delete that database and pair again.

## Read the status

```ts file=samples/types/sync.ts region=status
```

The `syncStatus` event gives the status each time it changes; `db.sync.status()` reads it at any time. It is data: your app decides what to show.

| Field | What it holds |
|---|---|
| `state` | `off`, `joining`, `connecting`, `syncing`, `upToDate`, `waiting` (before trying again) or `stopped` |
| `pendingUp` | Transactions of this device the relay has not stored yet |
| `pendingDown` | Batches (groups of transactions) on the relay this device has not taken in yet |
| `lastExchange` | When the last exchange with the relay succeeded (milliseconds since 1970) |
| `error` | The last error's name, and when sync tries again |
| `pendingAttachments` | [Files](attachments.md) this device put that the relay does not hold yet: how many (`streams`) and their `bytes` |
| `devices` | Each device of the database: its fingerprint, whether it is this device, whether it is current or removed |
| `identityNeeded` | A reset waits for the recovery words again, after a restart: call `sendReset` |
| `notices` | Things that happened that your app may want to tell the person, until `clearNotices`; each has a `kind`, such as `deviceRemoved` or `needsReset` |

The [specification, section 15](https://github.com/cairndb/cairndb/blob/main/spec/sync.md#15-sync-status-for-the-app) lists every field and notice.

`syncNow()` asks for an exchange at once, `flush()` sends the writes gathered so far without waiting for `batchWindow`, and `stop()` turns sync off until `start()`.

## Store device details

```ts file=samples/types/sync.ts region=device
```

`db.sync.fingerprint()` gives this device's **fingerprint**, or `undefined` while the database does not sync. A fingerprint names a device's keys for this database: 64 hexadecimal digits. It is in the status's `devices` list and in pairing events, so your app can keep its own details about each device, such as a name the person gave it, under its fingerprint. A device keeps its fingerprint for as long as it keeps its keys; a database file moved or copied to another place cannot sync (see [Limits](#limits)).

## Add your own sign-in

```ts file=samples/types/sync.ts region=sign-in
```

A relay's operator can add a check of your app's own sign-in, in a program that embeds the relay (see the [relay program's README](https://github.com/cairndb/cairndb/blob/main/relay/server/program/README.md)). `appToken` is your app's token; CairnDB sends it to the relay in the header `cairndb-app-token` with each new connection and each download or upload of a database copy, and never reads it. Call `setAppToken` again when your sign-in refreshes the token; a connection that is already open keeps going. A browser cannot add a header to a WebSocket connection, so for a connection without the header the relay reads the cookie `cairndb-app-token` instead: in browsers, have your sign-in set that cookie for the relay's address too (with `SameSite=None; Secure` when the relay is on another site). Downloads and uploads still send the header. A relay that refuses the token shows as a connection that fails, in the status's `state` and `error`.

## Remove a device

```ts file=samples/types/sync.ts region=remove
```

`removeDevices` removes devices by their fingerprints: they stop syncing. Writes of a removed device that this device has not taken in yet are set aside, so call `syncNow()` first and remove once the status is `upToDate`. `leave()` removes this device, once what it wrote is sent. `reset(recoveryWords, keep)` removes every device but those in `keep`, for when a device is lost and no other can remove it.

Removing a device protects what is written after the other devices learn of the removal, and nothing before:

- **The removed device keeps what it read** before the removal, and the keys it had. With the relay's help it can still get old changes, and read them. Removal does not take back what was already shared.
- **A relay working with the removed device can let it go on.** It can hold back the removal from other devices, so that they keep encrypting under the old keys, which the removed device can read. The devices notice only when they compare their device lists. Such a device, or a thief with a device, can also remove the person's other devices, until the person resets with the recovery words.
- **A relay can refuse a removal for good.** This device then seals nothing more, so the removed device reads none of its writes, but they wait to be sent, with no other sign, until you remove that device again or reset.
- **A device that is offline when the removal is made** goes on encrypting under the old keys until it learns of it, and what it writes meanwhile can be read by the removed device.
- **There is no forward secrecy**: a key taken today also reads what was sealed under it before. Whoever gets one of the database's keys, from a device or from the relay together with a device's key, can read every change made under it, before and after, until the key is changed (at a removal, a reset, or after a `batchConflict`).

See [Security](security.md) for the full list.

## Run a relay

Devices sync through a relay you run, or one someone runs for you. See [Run a relay](relay.md). For a web app on another origin than the relay's, the relay must list your app's origin: see [Let web apps in](relay.md#let-web-apps-in).

## Options

Give them to `sync` with `relay`.

| Name | Type | Default | What it does |
|---|---|---|---|
| `relay` | string or URL | required | The relay's origin |
| `start` | boolean | `true` | Whether a database that synced before starts syncing when it opens |
| `appToken` | string | none | Your app's sign-in token, for a relay that checks it |
| `deviceKeysKey` | `Uint8Array` of 32 bytes, or `false` | Node: none; browsers: a key the browser keeps | Seals this device's sync keys where CairnDB keeps them; give the same bytes at every open. The object `sync()` returns keeps a copy of them, so that the same options open the database again; CairnDB wipes its other copies when the database closes. In Node, `false` keeps them unsealed on purpose, with no warning; browsers treat `false` as no value |
| `when` | `"live"`, `"interval"` or `"manual"` | `"live"` | When exchanges run: as soon as the relay has changes, on a timer, or only when you call `syncNow` |
| `batchWindow` | number (ms) | 2,000 | How long writes gather before they are sent together; 0 sends each at once |
| `interval` | number (ms) | 30,000 | Time between exchanges with `when: "interval"` |
| `reconnect` | `{ first, max }` (ms) | 1,000 and 60,000 | How long to wait before connecting again, doubling each time |
| `pairingLifetime` | number (ms) | 600,000 | How long a pairing lasts, from 60,000 to 600,000 |
| `attachmentDownload` | `"onDemand"`, `"all"` or `{ upTo: bytes }` | `"onDemand"` | Which [files](attachments.md#options) are downloaded without a read |
| `attachmentRetryMax` | number (ms) | 3,600,000 | The longest wait before a [file](attachments.md#options) the relay does not have is asked for again without a read |
| `attachmentStore` | `"sync"` or `"none"` | `"sync"` | `"none"` keeps each file on the device that put it |
| `transferTimeout` | number (ms) | 300,000 | How long a request that moves up to 1 MiB of a file waits; for a copy of the database a new device downloads, as long for each MiB |
| `maxSnapshotBytes` | number | 1 GiB | The largest copy of the database a new device downloads when it joins. From 1 MiB; more than 1 GiB counts as 1 GiB. Opening it takes about twice its size in memory |

`sync` also takes `catchUpMemory`, `deadAfter`, `joinRetry`, `keepAlive`, `maxBatchBytes`, `paddingMinimum`, `replyTimeout`, `reportInterval`, `retryLater`, `snapshotBytes`, `snapshotTransactions` and `waitingBatchAge`, as the [specification](https://github.com/cairndb/cairndb/blob/main/spec/sync.md#16-options) gives them with their ranges, and `wasmUrl`, the address of the build's wasm file if you serve it elsewhere. `create({ words: 12 })` gives 12 recovery words in place of 24. An option outside its values makes the sync calls fail with [`invalidValue`](generated/errors.md#invalid-value), naming it.

## Limits

- A new device downloads a copy of the database from the relay. When the copy arrives damaged, or its download keeps breaking off, sync tries again after a minute, then after twice as long each time: up to an hour, or up to a day for a damaged copy. The status shows the error `snapshotRequired` with the time of the next try, and for a damaged copy the notice `snapshotNotTaken`. Opening the database again tries at once; so does `syncNow()`, except for a damaged copy.
- A database that syncs needs `durability: "full"`, the default; `"normal"` fails with [`invalidValue`](generated/errors.md#invalid-value).
- A database file that syncs needs `encryption`, or `encryption: false`; with neither, `createDatabase` fails with [`invalidValue`](generated/errors.md#invalid-value).
- On a server or in a virtual machine, never bring the device folder and the database file back from a snapshot of the machine: the device would give new changes the numbers it had already given changes made after the snapshot was taken, and other devices may take a new change for an old one, or report `batchConflict`. Restore a machine from a snapshot as a new device: delete the database and pair again.
- The device's keys are kept beside the database's write numbers, never in the database file. In Node that is the [device folder](platforms/node.md#the-device-folder), unsealed unless you give `deviceKeysKey`: whoever can read that folder can read and change this database's synced data, from anywhere, as this device. Give `deviceKeysKey` from the system's keychain, or another secret store, to prevent that; without it, Node prints a warning once (`CAIRNDB_UNSEALED_DEVICE_KEYS`), which `deviceKeysKey: false` turns off. Keys kept unsealed and sealed later, when you start giving `deviceKeysKey`, leave no copy in the device folder's files, but a backup of that folder taken before still holds them unsealed, and the disk itself may keep old copies (file systems that write changes to new places, and SSDs, do not overwrite in place). A database file moved or copied to another path finds no keys there, and its sync calls fail with [`keyUnavailable`](generated/errors.md#key-unavailable); pair it again as a new device. In browsers, unless you give `deviceKeysKey`, they are encrypted under a key the browser keeps for your site, which page script cannot read but can use; see [Encryption at rest](encryption-at-rest.md) for what that protects against.
- A device that was behind changes the relay already deleted starts again from a snapshot and makes its unsent writes again; if the device that signed that snapshot is removed later, those writes count twice (a counter addition, an insert). Apps that use counters should expect this until it is fixed, planned after the alpha.
- A relay that admits new databases [by token](relay.md#admission-by-token) is not supported from the package yet. A token names the database's sync id, which `create` chooses itself, and `db.sync.syncId()` gives it only afterwards. So the `admission` option of `create`, whose bytes go to the relay as they are, helps only with a relay whose policy needs no sync id.
- Each database opens its own connection to the relay.
- On a slow connection, CairnDB fetches and sends changes in smaller parts and keeps every part that arrives, so a device far behind catches up over several minutes instead of starting again. A single large write goes whole, up to 5 MB, and needs at least 16 KB a second; until it is through, this device's later changes wait behind it. Keep large content in [files](attachments.md), which are sent in parts.
- The largest message a relay may send is 6 MiB. In Node, CairnDB ends the connection before a larger one is in memory, and never accepts compressed messages. A browser gives a page no way to set either: it reads and unpacks a whole message before CairnDB can drop it, so a hostile relay can make the tab that holds the database run out of memory. Your data is not harmed; use a relay you trust to stay up.
- A device that was removed gets [`deviceRemoved`](generated/errors.md#device-removed) from the calls that need a current device.

## Learn more

- [Sync specification](https://github.com/cairndb/cairndb/blob/main/spec/sync.md)
- [Run a relay](relay.md)
- [Glossary](getting-started/glossary.md)
