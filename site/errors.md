# Errors

Every CairnDB error has a **name** that is the same in every language, a **message** that says what was wrong and where, a short **hint** on how to fix it, and a **docs anchor** that links to its section on this page (`errors#invalid-value`). In JavaScript each name has its own class, all extending `CairnDBError`; `error.code` holds the name. The spec defines them: [data-model.md section 10](../spec/data-model.md#10-errors), [storage.md section 14](../spec/storage.md#14-errors), [query.md section 12](../spec/query.md#12-errors) and [migrations.md section 4.4](../spec/migrations.md#44-when-a-function-fails).

## Opening a database

### Format too new

`formatTooNew` (`FormatTooNewError`). The database was written by a newer version of CairnDB, in a storage format this version does not know. The file is left untouched.

**Fix:** Update the app to a version of CairnDB that knows this storage format.

### Schema too old

`schemaTooOld` (`SchemaTooOldError`). The database holds a schema version newer than the newest the app gives: a newer build of the app has opened it.

**Fix:** A newer version of the app has used this database: update the app.

### Database locked

`databaseLocked` (`DatabaseLockedError`). The database is open in another connection, in this process or another, and a database file is open once at a time. In browsers, deleting a database fails so while another tab has it open, or when a tab that does not answer, such as a frozen one, still holds it after 5 seconds (or the `wait` given to `db.deleteDatabase()`). In JavaScript, opening fails so too when it takes longer than the `timeout` option.

**Fix:** Close the other connection to this database first: a database file is open once at a time.

In Node, the message can also name a **lock file** (`<path>.lock`) that a process left behind and that CairnDB cannot take over by itself, for example after a container or host restart, from another host or container, from a worker thread ended by `terminate()`, from a lock file that does not name a process, or with a `<path>.lock.break` file left by a process that ended while taking over a lock. Once you are sure that no process uses the database, delete the files the message names. See [The lock file](docs/platforms/node.md#the-lock-file).

In Rust, with a lock wait set on the native platform (`SystemPlatform::with_lock_wait`), a write also fails with `databaseLocked` when another process, with a copy of the same database open, held the record of write numbers for longer than that wait. Nothing of the write is kept; try it again.

### Migration failed

`migrationFailed` (`MigrationFailedError`). In development mode, a custom migration function failed, or its examples did not match, while the database moved to a new schema version. Opening fails and the database stays on the version it had. Outside development mode the same name arrives as an event (`db.on("migrationFailed")`), and opening goes on.

`restore` also fails with it when a migration step gave the old value and CairnDB cannot work that value out again, because a migration function or merge rule it needs now fails, is not registered or gives another result. Nothing is written.

**Fix:** Fix the migration function the message names, or its examples; in release builds the step's outputs keep older values until a retry succeeds.

## Encrypted databases

### Wrong key

`wrongKey` (`WrongKeyError`). The key, passphrase or other secret given does not open the encrypted database's key file. Nothing was changed. A key that is right but a key file that is damaged is a [`storage`](#storage) error instead.

**Fix:** Give the key, passphrase or other secret this database was encrypted with; nothing was changed.

### Key unavailable

`keyUnavailable` (`KeyUnavailableError`). The platform's key store has no key for this database, or the person cancelled the prompt that asks for it. In JavaScript, also when the `answer` function of an `encryption` challenge throws or rejects, when a key store's `get` gives no key, or when either gives back anything but 32 bytes. For a database that syncs, also when this device's sync keys cannot be found or opened: the file was moved or copied to another path, or `deviceKeysKey` is missing or different.

**Fix:** The key store has no key for this database, or the person cancelled: ask again, or unlock it another way. For sync keys, give the same `deviceKeysKey` as before, or pair the database again as a new device.

### Unsupported suite

`unsupportedSuite` (`UnsupportedSuiteError`). The encrypted database's key file names an encryption suite this version of CairnDB does not know. In sync, a newer version of CairnDB on another device encrypted, signed or compressed a change or a snapshot in a way this version does not know, which counts as another suite.

**Fix:** Update the app to a version of CairnDB that knows this encryption suite.

## Sync

### Database not empty

`databaseNotEmpty` (`DatabaseNotEmptyError`). The app asked to join a database that syncs with a database that already holds data.

**Fix:** Join with a new, empty database: one that holds data cannot join a database that syncs.

### Device removed

`deviceRemoved` (`DeviceRemovedError`). A sync step needs this device to be one of the database's devices, and it was removed.

**Fix:** This device was removed from the database: reset with the recovery words to keep it, or pair it again with a new, empty database.

### Pairing failed

`pairingFailed` (`PairingFailedError`). A pairing did not finish. The message says why.

**Fix:** Start the pairing again with a new code; the message says why this one failed.

## Closed databases

### Database closed

`databaseClosed` (`DatabaseClosedError`). A call was made on a database after `close()` or `deleteDatabase()`, or was still running when the database closed. Live queries that were running end with it, and so do exports still being read.

**Fix:** Open the database again, or make the call before closing it: a closed database takes no calls.

## Schemas

### Invalid schema

`invalidSchema` (`InvalidSchemaError`). A schema breaks a rule of the data model: for example a field type that does not exist, a primary key that is not a field, an index on a field that cannot be indexed, or schema versions that do not start at 1. In JavaScript, also a schema that throws when it is read, such as a `Proxy`. Nothing in the schema was applied.

**Fix:** Fix the schema as the message says; nothing in it was applied.

### Schema change not allowed

`schemaChangeNotAllowed` (`SchemaChangeNotAllowedError`). A schema version that the database already holds was changed, or a new version makes a change that is not allowed, such as changing a field's type.

**Fix:** Never change a schema version once used; add a new version. To change a field's type, add a new field and fill it with a migration.

### Not supported

`notSupported` (`NotSupportedError`). The schema or a call uses something this database cannot do. Either the schema turns [attachments](https://github.com/cairndb/cairndb/blob/main/site/docs/attachments.md) on, or a call uses them, and `createDatabase` was not given `attachments()` from `cairndb/attachments` (in Rust: the feature `attachments` is off). Or the schema has a `text` field (collaborative text), which this version does not offer yet: declare the field as a `string`.

**Fix:** Give `createDatabase` the add-on the message names, or leave out of the schema what this version does not offer.

## Writes

### Invalid value

`invalidValue` (`InvalidValueError`). A value does not fit its field, or a write is malformed. For example: a string holding U+0000, a field the schema does not have, a field given twice or no field at all, a changed primary key, a counter or set given in an update, `null` for a counter or set in an insert, a collection the schema does not have, a database name of the wrong form, an upsert without a key, an import that is not an export of this schema's collections, a file to open or delete that is not a CairnDB database (it is left as it is), on Windows a path with a `:` anywhere but right after the drive letter, a transaction larger than 4 MiB less 64 bytes once encoded, or in JavaScript a value nested more than 64 levels deep, one that contains itself, a value in a write that throws when it is read (such as a `Proxy`), or a call holding more than a million values. For attachments: content larger than the collection's `maxSize` or not of its `size`, a media type or an attachment id of the wrong form, a collection that does not turn them on, or a prepared attachment that was put, discarded or lost already, or prepared for another collection. A received change with such a value is not taken in.

**Fix:** Check the value against the field's type, and the collection and field names, in the schema.

### Required

`required` (`RequiredError`). A write leaves a `required` field without a value.

**Fix:** Give the field a value, or make it optional in a new schema version.

### Exists

`exists` (`ExistsError`). An insert gives a key that a live record already has on this device.

**Fix:** Use update or upsert to change a record that exists, or leave the key out to get a new one.

### Not found

`notFound` (`NotFoundError`). An update, delete, counter addition, set change or restore names a record that does not exist: it was deleted, here or on another device, or never made. A restore that names a write which did not set that field fails so too, and so does reading or removing an attachment the record does not have.

**Fix:** Check the key: the record may have been deleted, on this device or another.

### Counter overflow

`counterOverflow` (`CounterOverflowError`). This device's own total of a counter would no longer fit in 64 bits, in units of the counter's scale.

**Fix:** Keep each device's total of the counter within 64 bits, for example with a smaller scale.

### Storage full

`storageFull` (`StorageFullError`). The device's storage is full. The transaction was rolled back: nothing of it was written, and the database stays usable.

**Fix:** Free space on the device or remove data, then try again; nothing was written and the database is still usable.

### Storage

`storage` (`StorageError`). The database file or the platform's storage failed: SQLite reported an error, a file could not be read or written, or the file does not hold what CairnDB wrote. In JavaScript, also when the `get` or `put` of an `encryption` key store throws, and when a call to the database takes longer than the `timeout` option (a write may still have been saved). In browsers, also when the tab that held the database closed while another tab stored an attachment or read one: do it again. The message says what failed.

**Fix:** Check that the database file can be read and written and is not damaged; the message says what failed.

## Conflicts

### No conflict

`noConflict` (`NoConflictError`). `resolve`, `resolveDelete` or `resolveAttachment` found no open conflict on the record: another write, here or on another device, may have resolved it already.

**Fix:** Read the record's conflicts again: another write may have resolved this one.

## Attachments

An **attachment** is a file, such as a photo, kept with a record. See the page [Attachments](https://github.com/cairndb/cairndb/blob/main/site/docs/attachments.md).

### Tampered

`tampered` (`TamperedError`). An attachment's content does not match the attachment: it was damaged or changed on this device, or the device that put the attachment made it wrong. CairnDB does not say which. A read fails before it gives the end of the content, and every later read of that attachment fails the same way until the database is opened again.

**Fix:** The content does not match the attachment: it was damaged or changed on this device, or the device that put it made it wrong. Put the attachment again from a good copy.

### Attachment unavailable

`attachmentUnavailable` (`AttachmentUnavailableError`). An attachment's content is not on this device and cannot be had. The message starts with the reason, which JavaScript also gives as the error's `reason`: `noStore` (the content is on another device only, and the database keeps content on each device only: it does not sync, or `attachmentStore` is `none`), `notFound` (the remote store does not have it, or bytes of it are missing from this device's store), `downloading` (Rust only, whose reads cannot wait; in JavaScript `readAttachment` waits: sync is downloading it; read it again once it is held), or `offline` (sync is stopped, or the store could not be reached; the content stays asked for).

**Fix:** With `downloading`, read it again once sync has downloaded it; with `noStore`, read it on the device that put it, or put it again from there; with `notFound`, put it again from a good copy, or read it again later if the device that put it has not uploaded it yet; with `offline`, start sync if it is stopped, and read again once the store can be reached.

## Queries

### Invalid query

`invalidQuery` (`InvalidQueryError`). The query's shape is wrong, a path does not name a field, an operator does not fit the field's type, a value does not fit the field, or a cursor does not fit the sort. In JavaScript, also a query that throws when it is read, such as a `Proxy`.

**Fix:** Fix the part of the query the message names.

### No index

`noIndex` (`NoIndexError`). `requireIndex` is on, and no index of the collection can serve the query.

**Fix:** Declare an index the query can use, in a new schema version, or turn off requireIndex.

## Received changes

These come with sync, from changes other devices made. A change refused so is not taken in, and the app is told. A change found to differ only when this device moves to a newer schema version is quarantined instead, and the database opens.

### Schema mismatch

`schemaMismatch` (`SchemaMismatchError`). A received change was made under another schema with the same version number: two builds of the app gave different schemas one number.

**Fix:** Two builds of the app use different schemas under one version number: give every change a new version.

### Invalid encoding

`invalidEncoding` (`InvalidEncodingError`). A received change is not in the exact encoding CairnDB writes: it was damaged on the way, or made by faulty code. A received transaction larger than 4 MiB is refused so too, before it is read.

**Fix:** The entry was damaged on the way or made by faulty code: get it again from the sender.

### Write id reused

`writeIdReused` (`WriteIdReusedError`). A received change uses write ids that this device already holds for a different change. This happens when a copy of a database file writes under the same device id as the original.

**Fix:** A copy of a database wrote under another copy's device id; the docs on copied databases say what to do.

The change is not stored, and this database refuses every later change made under that device id, because those changes may build on the refused one. Changes it already holds are not affected. It happens when a database file was copied, backed up or restored together with its record of write numbers, so the copy could not tell that it is a copy. What to do, and how to prevent it: [Copied databases](docs/core/copied-databases.md#fix-a-copy-that-was-not-noticed). It can happen through [sync](docs/sync.md), or in tests that exchange changes with `cairndb/testing`. With sync, the copy whose device id is refused takes a new device id on its own.
