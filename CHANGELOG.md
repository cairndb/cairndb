# Changelog

Every notable change to CairnDB. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/). All crates and packages share one version number.

## [Unreleased]

## [0.1.0-alpha.2] - 2026-12-29

This alpha repairs faults of the first one in pairing, in creating databases and after a relay was restored from a backup. It also adds what an app with users needs from a relay: only your app's users can create databases, you limit what each may store, and the relay runs on Cloudflare too.

### Before you update

- **Update every device of a database**, and the relay. The formats of the database file, of exports and of sync did not change, so there is nothing to convert on devices.
- **Back up the relay's store first.** The relay upgrades it once, at the first start (to format 8). The relay of 0.1.0-alpha.1 refuses the upgraded store.
- **For Rust programs that embed the relay (breaking):** `RelayStore` has new required methods (`account`, `set_account_limit`, `set_account_reserve`, `drop_account`, `sessions_after`, `oldest_mailbox`). These structs have new public fields: `BlobInfo` (`object`), `Settings` (`account_bytes`, `silence_check`) and the program's `Config` (`account_keys`). The SQLite store is now a public crate, `cairndb-relay-sqlite`.
- **The encryption has still not been reviewed by an outside security expert.** The other [notes for 0.1.0-alpha.1](#notes-for-this-alpha) hold too, with two changes: token admission now works from the package, and the relay for Cloudflare is on npm. The relay's program is still built from the repository; its image was published after this release, as `ghcr.io/cairndb/cairndb-relay`.
- **After a relay lost data, a copied computer can count changes twice** in more cases than before ([threat model](spec/threat-model.md)).

### Added

- **Token admission from the package.** The option `admissionToken` gets a token from your app's server, so only the people you choose can create databases on your relay ([Who may use your relay](site/docs/relay/access.md#admission-by-token)).
- **Limits for each account.** Your server can limit what an account stores, read what it uses, and delete it ([Limit what an account stores](site/docs/relay/accounts.md)).
- **The relay on Cloudflare**, without a server to look after. One command sets it up: `npx @cairndb/relay-cloudflare@alpha setup` ([Run a relay on Cloudflare](site/docs/relay/cloudflare.md)). It needs a server of yours that makes admission tokens, and has no backup yet. Attachments in R2 are not tested on Cloudflare itself yet.
- **Attachment files in object storage.** The relay's program can keep them in S3-compatible storage. It has been tested with test servers, not with Amazon S3 or Cloudflare R2 themselves ([Keep files in object storage](site/docs/relay/object-storage.md)).
- The relay's option `CAIRNDB_RELAY_SILENCE_CHECK_MINUTES`: how often it looks for silent connections.

### Changed

- **Changes that the relay had no room for go again by themselves** once there is room. Before, the app had to ask.
- **After a relay was restored from an older backup, devices send again what it lost**: the list of devices, keys, and each device's own changes. What cannot come back is in [What a restore brings back](site/docs/relay/operate.md#what-a-restore-brings-back).
- The sync status has new errors: `relayLostData` and `relayLostRemoval` after such a restore, and `admissionUnavailable` when your `admissionToken` function fails.

### Fixed

- **A new device could stay in `joining` for good** when it was paired within about 30 seconds of a removal or reset that crossed with another change of the device list, such as two devices removing a lost one at the same moment. It never got its keys. A device that is stuck this way has to be removed and paired again.
- **A new database could not be opened, or deleted, when the app was stopped while creating it.** It opens again.
- **A journal file left by another database**, such as one that a backup replaced, no longer changes the database. Opening fails with `storage`, and nothing is changed.
- **The status said `upToDate` after a relay was restored from an older backup**, although a device could send nothing more, and a removal could be lost without a word.
- After the relay stopped, all devices came back at the same moment. They now come back spread out.
- A relay with all its connections in use still answers its health check, so it is not taken for a broken one.
- A restarted relay goes on deleting at once what is due.

## [0.1.0-alpha.1] - 2026-12-25

The first alpha: a database that lives on the device, for JavaScript and TypeScript in browsers and Node (npm `cairndb`), with React hooks (npm `@cairndb/react`), and end-to-end encrypted sync between the devices of one person through a relay you run. The [documentation](site/docs/getting-started/overview.md) describes each part.

### Notes for this alpha

**Before you rely on it**

- **The encryption has not been reviewed by an outside security expert.** This holds for encryption at rest, sync and attachments. [Security](site/docs/security.md) lists what they protect and what they do not.
- **Breaking changes will come between alphas**, in the API and in how data is stored and synced. A newer version is meant to upgrade the databases of an older one, but an upgraded database no longer opens in the older version. Keep an [export](site/docs/core/export-import.md) of records you need, and give every device of a database the same version.

**Not in this alpha** ([roadmap](ROADMAP.md))

- Sharing with other people, collaborative text and presence. A `text` field is refused with `notSupported`: use `string` for now.
- Direct sync between devices, and sync or attachments through your own server or storage in place of the relay.
- Backup made by CairnDB. In Node, you can [copy the closed file](site/docs/core/copied-databases.md).
- Swift, Kotlin and React Native packages. The Rust crates are not on crates.io, and the relay has no published program or image: build them from the repository.

**Not tested yet**

- Safari on macOS and iOS, mobile browsers, and web views in apps. The browser tests run in Chromium, Firefox and Playwright's WebKit, which is not Safari.
- The JavaScript packages on macOS. Their tests run on Linux in CI, and on Windows by hand; on macOS, only the Rust code is tested.

**Known limits**

- **A database only grows.** Its log keeps every value that a later change replaced, on every device ([Sync](site/docs/sync.md#limits)).
- **A device that was offline for months can bring conflicts.** Its old changes do not replace newer ones: where both changed the same field, the record shows a conflict, or the later one stands if the field uses `lastWins` ([Sync](site/docs/sync.md#limits)).
- **After several resets, two devices can end with different records.** One of the random tests showed this once, after five resets, and not in 60 repeats; its cause is not known. Deleting the database on one of them and pairing it again gives it a whole copy.
- **The relay's token admission does not work from the package yet.** The relay program then runs with `open` admission, which lets anyone who reaches it create databases, or `closed`, which lets no one create new ones. To check your own sign-in instead, embed the relay in a Rust program ([Sync](site/docs/relay/access.md#add-your-own-sign-in)).
- **In Node, the device's sync keys are kept unsealed** in the device folder, unless you give `deviceKeysKey`.
- **A device that was removed cannot come back.** Pair it again as a new device. What only it held must be exported from it first ([Devices](site/docs/sync/devices.md#remove-a-device)).
- **A thief with an unlocked device can remove the person's other devices, if they are first.** The recovery words then take the database back on a new device: recover, then reset ([Devices](site/docs/sync/devices.md#after-a-theft)). What the thief read stays read.
- **Recovery brings back what was sent, and nothing else.** What a lost device had not sent to the relay is gone, and so is a database whose words are lost along with every device ([Devices](site/docs/sync/devices.md#recover-with-the-words)).
- **Copies of a whole computer can count a change twice.** That happens when both copies are used and one sends the changes that both held in parts, more than 30 seconds apart. No notice names those changes ([Copied databases](site/docs/core/copied-databases.md#fix-a-copy-that-was-not-noticed)).
- **A thief can fill the relay's space for the database**, and removing the thief does not always free it. Other devices then cannot send until the relay's operator gives the database more space, or you start over ([threat model](spec/threat-model.md#53-an-unlocked-device)).
- Removing a device does not take back what it already read, and there is no forward secrecy: whoever gets a key of the database can read what was sealed under it before.
- A file attached to a record can become unavailable when a removed device's changes come back into use after the relay deleted the file ([Security](site/docs/security/claims.md#what-a-removed-device-keeps)).
- In an encrypted database, an attached file that the disk damaged is not repaired from the relay yet: reading it fails with `storage` ([Attachments](site/docs/attachments/sync.md)).
- **One of the person's own devices, if someone else controls it, can stop the others from taking in changes**, by writing one record or set too large to store. Nothing already stored is lost ([threat model](spec/threat-model.md#59-content-from-current-devices)).
- A database that syncs stays with the relay it started with, unless you [start over](site/docs/sync/devices.md#start-over).
- In Node, one process at a time opens a database file. In the app's own thread, opening a database blocks that thread, so `migrationProgress` events arrive once opening ends.
- Reads inside a transaction are not supported.

### Added

**Local database**

- Collections with typed schemas: strings, numbers, integers, booleans, dates, bytes, nested objects, lists, counters and sets. TypeScript takes the record types from the schema.
- Queries with conditions, sorting, paging, counting and indexes, and live queries that update after each change.
- Transactions that are stored whole or not at all, bulk writes and upsert.
- Merge rules per field for changes made at the same time: keep both values until the app chooses (the default), last change wins, counter, set, or your own function.
- A history of each record, with values you can restore.
- Schema versions and data migrations, which let devices on different versions of your app work together.
- Export and import as JSON Lines, local-only collections, several databases at once, events, logs, and errors that each carry a hint and a section on the [errors page](site/errors.md).
- In browsers, storage in the origin private file system, in a Worker, shared by the tabs of a site. When a tab closes, another takes over at once, and what the app saves as the page goes is stored if it finishes in time ([`leaveWait`](site/docs/platforms/web.md#save-as-the-page-goes)). In Node 22.18 or later, a file or memory, in the app's thread or a worker thread.
- `cairndb/testing`, which syncs databases in one process, for tests.

**React**

- Hooks for live queries, single records, counts and conflicts, typed by the database, with Suspense and server rendering. React 19.

**Encryption at rest** (`cairndb/encryption`)

- The database file, encrypted page by page. It opens with a key, a passphrase, a challenge (such as a passkey's PRF output) or your own key store, through a key file kept beside the database.
- Encrypt or decrypt an existing database, or change its secret.

**Sync** (`cairndb/sync`)

- Sync between the devices of one person through a relay. Changes are encrypted and signed on the device; the relay cannot read them, but sees metadata such as the number of devices, sizes and times.
- Pairing a new device with a scanned or a typed code, removing a device, and resetting the device list with the recovery words.
- Recovery: when every device is lost, the recovery words bring the database back on a new device (`db.sync.recover`). It is then a device like any other, and can remove the lost ones.
- Starting over: when the recovery words are lost or known to someone else, or the relay is gone, `db.sync.startOver` makes a new synced database from this device's records. `previewStartOver` first says what it keeps and what it leaves out.
- Sync status as data for your app.
- A device put back from a backup, or a copied one, makes new keys and goes on. The app is told of changes that only one copy holds ([copied databases](site/docs/core/copied-databases.md)).
- Changes, and the copies of the database that new devices download, are compressed before they are encrypted. The option `compressBeforeEncryption` turns it off ([when to do that](site/docs/sync/options.md#when-to-turn-compression-off)).

**Attachments** (`cairndb/attachments`)

- Files kept with records, stored in pieces and read as streams. They sync through the relay, encrypted, when a read asks for them or ahead.

**Relay**

- `cairndb-relay`, a program that keeps its data in one SQLite file, with a Dockerfile, quotas, limits per address and an [operator guide](site/docs/relay.md).

**Documentation**

- Guides, reference and a [specification](spec/) with test cases for other implementations.
