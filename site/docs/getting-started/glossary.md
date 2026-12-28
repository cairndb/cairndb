---
title: Glossary
description: Every term these pages use, each in a sentence or two.
---

# Glossary

The words these pages use, in alphabetical order. Every page uses them in these senses only.

**Account.** On a relay: one user of your app. All databases created with the same subject belong to one account. See [Limit what an account stores](../relay/accounts.md).

**Account key.** The secret with which your app's server reads, limits and deletes accounts on a relay. It is not the admission key.

**Admission.** Whether a relay lets a device create a new database on it: for anyone (`open`), for no one (`closed`), or only with a short-lived token that the app's own server signs (`token`). See [Run a relay](../relay/access.md).

**App token.** Your app's own sign-in token, which CairnDB passes to a relay for an access check its operator adds, without reading it. See [Sync](../relay/access.md#add-your-own-sign-in).

**Attachment.** A file, such as a photo, kept with a record under an id of its own; the record holds its media type, size and hash, and its content is kept apart from it. See [Attachments](../attachments.md).

**Attachment id.** The name of an attachment, unique in its record: `"photo"`.

**Base.** The value a field had before two devices changed it at the same time.

**Batch.** In sync: a group of one device's changes, sealed and signed together before they go to the relay.

**Change.** One thing a device does to the data: an insert, an update, a delete, an addition to a counter or a set, or resolving a conflict.

**Challenge.** 32 bytes that CairnDB gives a key that stays on the device, such as a passkey; the key's answer unlocks an encrypted database.

**Checkpoint.** Copying recent changes from the write-ahead log into the database file.

**Collection.** A group of records of the same kind, like a table: `products` or `orders`.

**Conflict.** The state of a field that two devices changed to different values at the same time, under the merge rule `keepBoth` (or a custom rule that failed): CairnDB keeps both values until your app chooses one.

**Counter.** A field that holds a whole number (or an exact decimal) that devices change only by adding or subtracting, so that every change counts.

**Cursor.** A position after the last record of a query result, which you give back to get the next page.

**Database.** Everything one app keeps on one device under one name: its collections and their records.

**Delete conflict.** The state of a record that one device deleted while another changed it, under `onDelete: "keepBoth"`: the record stays until your app keeps or deletes it.

**Development mode.** A database option for your app's debug builds: it warns about slow queries and makes a failing migration function stop the database from opening.

**Device.** One copy of a database on one machine: a browser profile, a phone, a laptop.

**Device id.** A random number that a database gets when it is created on a device, which tells that copy's changes apart from other devices'.

**Device folder.** In Node, the folder outside the database file where CairnDB keeps a device's write numbers, and the sync keys of a database that syncs: one per user, unless `deviceFolder` names another.

**Device list.** In sync: the signed list of a database's devices, current and removed, that every device keeps.

**Encryption at rest.** Keeping a database's file encrypted on the disk, so that it cannot be read without its secret: a key, a passphrase, a key that stays on the device or one a key store keeps.

**Event.** A message a database sends your app without being asked, such as `slowQuery` or `migrationFailed`; your app listens with `db.on`.

**Field.** One named value in a record, such as `name` or `price`, with a type.

**Field path.** The name of a field inside a nested object, with dots: `supplier.country`.

**File key.** The key an encrypted database's file is encrypted with. Its key file keeps it, locked under each secret; an app that keeps it safely itself can give it as `fileKey`.

**Fingerprint.** 64 hexadecimal digits that name one device's keys for one database that syncs; pairing shows its start on both screens. See [Sync](../sync/devices.md#name-a-device).

**Forward secrecy.** A property CairnDB does not have: that a key taken today cannot read what was sealed under it before.

**Functions build.** A name you give the current version of your custom rules and migration functions; changing it makes failed migrations run again.

**Hint.** A short sentence that every error carries, saying how to fix it.

**History.** The list of changes made to a record, which you can read back: what changed, when, and on which device.

**Index.** A sorted list of the values of one or more fields, which lets a query find records without reading the whole collection.

**Key.** The value of a record's primary key field, unique in its collection: `"tea"`. On the encryption page, a key also means 32 secret bytes that unlock an encrypted database.

**Key file.** A small file beside an encrypted database (`<path>-key` in Node) that holds the database's file key, locked under each secret that may open it.

**Key store.** Where an app keeps secret keys apart from the database, for example on its server. An encrypted database can be unlocked by a key kept there; the app gives CairnDB a `get` and a `put` function for it.

**Lock file.** In Node, a file beside a database file (`<path>.lock`) that marks it as open in one process.

**Live change.** One difference between a live query's result and the one before it: a record added, changed, removed or moved.

**Live query.** A query that keeps its result up to date and tells your app each time the result changes.

**Local-first.** Data lives on the device first; the app reads and writes it there, with or without a network.

**Local-only collection.** A collection whose records stay on the device that wrote them and are never sent to other devices.

**Log entry.** One message of the database's log, sent to your log callback: its level, the database name, a short tag to filter on such as `opened` (its `event` property) and a message for people. Not the same as an event.

**Merge.** Combining the changes that two or more devices made apart, so that every device ends with the same data.

**Merge rule.** The rule a field follows when two devices changed it at the same time: `keepBoth`, `lastWins`, `counter`, `set` or one you write.

**Migration.** Steps in a new schema version that turn records written under the version before into records of the new one.

**Migration step.** One entry of a migration's `migrate` list: it reads fields of the version before and sets fields of the new version, or deletes records.

**OPFS.** The origin private file system: storage a browser gives each site, where CairnDB keeps its databases in browsers.

**Page.** Of a database file: one of the blocks of the same size (4096 bytes by default) the file is made of. Not the same as a page of query results (see *cursor*).

**Pairing.** Adding a device to a database that syncs: the new device reads a pairing code that a device already syncing makes, and the person checks that both screens match. See [Sync](../sync/devices.md#add-a-device).

**Pairing code.** What a device that syncs shows for a new device to read: bytes for a QR code, or twelve characters to type.

**Prepared attachment.** A file's content already stored on the device, ready for one write to put on a record. See [Attachments](../attachments.md#put-files-in-a-transaction).

**Provisional value.** The value a field in conflict shows until the conflict is resolved: the later of the competing values.

**Object storage.** A service that stores files of any size, such as Amazon S3. Each stored file is an **object**, and objects are kept in a **bucket**, a named container. A storage is **S3-compatible** if it answers the same requests as Amazon S3. A relay can keep attachment files there. See [Keep files in object storage](../relay/object-storage.md).

**Proxy.** A server in front of the relay that holds its certificate, so that devices reach it over HTTPS.

**Query.** A description of the records you want from one collection: conditions, an order, how many.

**Record.** One entry in a collection: a key and a value for each field that has one.

**Recovery words.** 24 (or 12) words that the person writes down when a database starts syncing. They bring the database back on a new device when every device is lost, and reset the database's device list after a theft. See [Devices](../sync/devices.md#recovery-words).

**Relay.** A server that carries changes between devices, encrypted so that it cannot read them. See [Sync](../sync.md) and [Run a relay](../relay.md).

**Removal.** In sync: taking a device out of a database's device list. The database's key changes, so the removed device cannot read what the others write after they learn of it.

**Restore.** Writing a field's old value again, taken from the record's history, as a new write. Of a database file: putting it back from a backup (see [Database](../core/database.md#copy-or-restore-a-database-file)).

**Scale.** The number of decimal places of a counter: with `scale: 2`, `"12.50"` is kept exactly as 1250 hundredths.

**Schema.** The description of a collection: its fields, their types and merge rules, its primary key and its indexes.

**Schema version.** A numbered version of all the schemas of a database. Your app adds a new one each time it changes a schema.

**Seal.** To encrypt and sign data so that only the devices that hold its key can read it, and a change to it is noticed. What the relay keeps is sealed.

**Secret.** What unlocks an encrypted database: a key, a passphrase, a challenge's answer, a key store's key or the file key.

**Set.** A list field whose items each appear at most once, changed by adding and removing single items, so that changes from several devices combine.

**Snapshot.** In sync: a sealed copy of a database that a device puts on the relay, for devices that join or fall far behind to start from. Not a snapshot of a virtual machine.

**Subject.** In a relay's admission token: the app's own opaque id for the account a database is created for. The relay can [limit what one account stores](../relay/accounts.md). See [Admission by token](../relay/access.md#admission-by-token).

**Sync.** Devices exchanging the changes the other lacks, through a relay. See [Sync](../sync.md).

**Sync id.** The random 16-byte id of a database that syncs, the same on each of its devices and on the relay.

**Transaction.** Several changes stored together: all of them, or none.

**Translate.** What a migration does to a change made under an older schema version: the database reads it through the migration's steps as a change of the new version, without rewriting what is stored.

**Upsert.** A write that inserts a record, or changes the fields it gives if a record with that key exists.

**UUIDv7.** The key CairnDB makes for a record inserted without one: 36 characters, starting with the time, the rest random, so records made close together sort close together.

**Version.** In a conflict, one of the competing values, with the device that wrote it and when. In a schema, see *schema version*.

**Worker.** A browser thread apart from the page, where CairnDB runs the database so the page stays responsive.

**Worker (Cloudflare).** A program that Cloudflare runs when a request comes, without a server of yours. A relay can run as one. See [Run a relay on Cloudflare](../relay/cloudflare.md).

**Worker thread.** In Node, a thread apart from the app's own, where CairnDB can run a database (`thread: "worker"`) so that the app's thread is not held up.

**Write.** A method call that changes data (`insert`, `update`, `delete`, `add` and so on), and the change it stores.

**Write-ahead log.** A file beside the database file (`<path>-wal` in Node) where recent changes go first; the database copies them into its file from time to time.

**Write numbers.** The numbers a device gives its own changes, one after another. A small record of them is kept apart from the database file, so a copied file is never taken for the same device.
