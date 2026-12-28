# Data model

- **Status:** draft (phase 0)
- **Covers:** databases, collections, schemas, records, keys, field types, deletion, history, schema changes, errors, upsert and bulk writes, export and import, logging.
- **Related:** [merge-rules.md](merge-rules.md) (what happens when devices change the same data), [migrations.md](migrations.md) (transforming records when the schema changes), [ADR 0005](../decisions/0005-field-merge-rules.md).

The key words MUST, MUST NOT, SHOULD, SHOULD NOT and MAY are used as described in [RFC 2119](https://www.rfc-editor.org/rfc/rfc2119). Each rule that can be tested has a case in [`vectors/merge/`](vectors/merge/).

## 1. Terms

- **Device:** one copy of a database on one machine, with its own **device id**: 16 bytes, chosen at random when the copy is created, or, for a device added to a database that syncs (phase 2), derived from the device's keys ([sync.md section 6.1](sync.md#61-entries)). Device ids are compared byte by byte.
- **Author:** the person who made a change. Without the shared spaces add-on, the author is unknown (`null`).
- **Write:** one change made on one device: an insert, a change to fields, a delete, or a conflict resolution.
- **Sync:** two devices exchange the writes the other lacks. The order in which writes arrive MUST NOT change the result.

## 2. Database

A database holds collections. It has:

- a **name**: 1 to 64 characters from `a-z`, `0-9`, `-` and `_`, starting with a letter;
- a **schema version**: a whole number, starting at 1, raised by every schema change (section 9);
- an optional default **merge rule** (`conflicts`) for its collections.

The app gives the name each time it opens the database. A name not of this form fails with `invalidValue`. The name is recorded when the database is created and never changes; a later opening does not compare the name it gives with the recorded one.

An app MAY open several databases at once. Each is independent: it has its own file, device id, schema versions, write numbers and sync. A database file is open in one connection at a time: opening it while it is open elsewhere, in the same process or another, fails with `databaseLocked`, without waiting for it to be closed. On native platforms the lock is SQLite's own lock on the database's lock file `<path>-lock`, an empty file beside it that is never deleted, made by any open or delete before the file is judged, so it stays beside a file that is refused as not CairnDB's, and beside a location where a delete found nothing (an open may create a database there meanwhile); a lock file that is not empty, or is not a file, fails the open or delete with `storage`, changing nothing, and the message names it to delete; the system releases the lock when the process ends, however it ends, and taking it may wait up to 50 milliseconds so that of two opens at the same moment one succeeds ([encryption.md section 5.6](encryption.md#56-required-settings-and-the-files-that-reach-the-disk), [ADR 0013](../decisions/0013-locks-the-system-releases.md)). A lock that a binding cannot prove was left by a process that has ended (one held by another host or container, or left over from before a restart) also gives `databaseLocked`, until it is deleted by hand; the error's message names the file to delete. A binding never takes such a lock over by itself, so a database never has two writers.

Once a database is closed, every call on it fails with `databaseClosed`.

A database's **location** is a file path, as the platform names files. It is never read as a SQLite URI: a path that holds `?` or `#`, or on systems other than Windows starts with `file:`, names exactly that file. On Windows, a `:` anywhere but right after the drive letter (`report.txt:db`, or `file:shop`) names a data stream inside another file, so opening or deleting such a path fails with `invalidValue`, before anything is stored.

**Opening** a location with nothing at it, and no swap marker of an interrupted change of encryption beside it ([encryption.md section 5.8](encryption.md#58-turning-encryption-on-or-off-and-changing-the-file-key)), creates a new database there; with a marker, opening finishes that change. Opening a file that is not a CairnDB database fails with `invalidValue` and leaves the file as it was, so CairnDB never adds its tables to another app's data. Such files are:

- a file that is not SQLite;
- a SQLite database with tables of its own;
- an empty SQLite database that another app has marked (with an application id or a user version);
- an empty main file beside a write-ahead log that holds writes.

A file is judged as SQLite will read it once it has recovered it from a stop. A main file left part-way through a checkpoint is read with its write-ahead log. One left part-way through a commit in rollback-journal mode, as those that create a CairnDB database are, has a journal beside it and no write-ahead log, and may not read alone.

SQLite plays back any journal it finds beside a file, also one left by another file. So the main file's own bytes decide whether a journal counts.

**A main file that reads as a whole CairnDB database in WAL mode** (bytes 18 and 19 of its page 1 are 2). It takes its writes through its log, so the only journal of its own is that of a change of the mode, which every new database makes once. Playing that journal back changes nothing but the mode. A journal is the file's own if both hold:

- it cuts the file to the number of pages that the file's page 1 gives; and
- each page it puts back is the same as in the file, except in page 1 the bytes that a change of the mode writes: 18 and 19 (the mode), 24 to 27 (the change counter), and 92 to 99 (the counter and the SQLite version of the last write). A journal that was still being written puts no page back.

Beside any other journal (a backup put in the place of a cut create, say), opening fails with `storage` and changes nothing. The message says that the journal does not match the database, and asks to keep and copy both files. Deleting removes that journal first, then the database.

**A main file that reads as a whole CairnDB database in another mode.** CairnDB leaves a file so only while it creates or first opens it, but another tool may have changed the mode. The journal is played back, as SQLite does for any file.

**A main file that does not read.** The journal counts only if the file's page 1 shows that both belong to one commit:

- the change counter of the file's page 1 is the same as in the page 1 that the journal puts back, or the next;
- the journal cuts the file to the number of pages that the page 1 it puts back gives; and
- the file itself lists the table `cairn_meta`, by its exact row in the list of tables: in its page 1. If the list that the journal's page 1 begins has its rows in other pages, the first of those pages must list `cairn_meta` once the journal is played back, and must hold rows of CairnDB's tables in the file as it is. Or the file's page 1 was itself cut short: its counter is the next, its last sector is still blank, and it names no table that is not CairnDB's.

| The page 1 it puts back | The file is |
|---|---|
| lists `cairn_meta`, or begins a list whose first page does, as above | a CairnDB database, whose last commit is undone |
| is that of a SQLite database of one page that holds nothing, and the main file's page 1 lists `cairn_meta` | a CairnDB database's cut create: an empty file, which deleting removes |
| is that of a SQLite database of one page that holds nothing, and the main file's page 1 was cut short | an empty file with a journal beside it (below) |

With any other journal the file is refused, as it is without one. So is a file that holds another app's tables, whatever journal lies beside it.

**A main file that reads as empty.** With a rollback journal beside it, it is opened as any empty file. Deleting refuses it, changing nothing but the lock file, unless its page 1 still lists `cairn_meta` from a cut create that was being undone. If the file has bytes, the journal must be one that puts no page back, or that puts back a database of one page that holds nothing. Otherwise the file is refused before SQLite reads it, since what comes back may be another app's tables.

After a power cut the sectors of page 1 may have reached the disk in any order, so a new database whose create was cut off may still be refused. Nothing is lost: its first open had not finished, and it held no data.

Judging a file writes nothing to it or beside it (on native platforms the lock file, empty, is made beside it first). A journal that cannot be judged this way (it does not put page 1 back, names a super-journal, holds more than the records of one commit, or is longer than the core reads) counts as any other journal above. Where the platform cannot read the journal, the file is judged on its main file alone.

An encrypted database (phase 2, [encryption.md section 5](encryption.md#5-encryption-at-rest)) is a main file with a key file beside it (its name with `-key` added) that has at least one readable copy ([encryption.md section 5.2](encryption.md#52-opening-the-key-file)); its main file is not readable as SQLite without the key, and is a CairnDB database for opening and deleting. Deleting needs no key, so it recognises the key file by its form alone: 8,192 bytes, with copy A or copy B starting with the magic `"CAIRNKEY"` (a key file of a newer version counts, so that a database a newer version made can be deleted). A main file that is not SQLite and has no such key file is treated as another app's file, even if it is an encrypted database whose key file was lost ([encryption.md section 5.7](encryption.md#57-creating-an-encrypted-database)).

**Deleting a database** removes this device's copy: the database file, the files SQLite keeps beside it, for an encrypted database its key file, any file an interrupted change of encryption left (`.next`, `.next-key`, `.old`, `.old-key`, `.swap`, [encryption.md section 5.8](encryption.md#58-turning-encryption-on-or-off-and-changing-the-file-key); `.old` first, which may be a plain copy), and the platform's record of its write numbers ([storage.md section 4.5](storage.md#45-a-copied-or-restored-database)). Other devices keep their copies. An open database is closed and deleted; a closed one is deleted by its location, without opening it as a database, so a database that fails to open (one that is damaged, or made by a newer version) can still be deleted. Deleting fails with `databaseLocked` while the database is open elsewhere; with `invalidValue`, changing nothing but the lock file, if the file is not a CairnDB database (as for opening; the empty file a create cut off while it committed leaves, once its journal is played back, is deleted); and with `storage`, changing nothing but the lock file, if something is at the location that cannot be opened at all, such as a file this device may not read, or a folder. A location with nothing at it is nothing to delete (on native platforms the delete still takes the lock, which leaves the empty lock file): the files SQLite left beside it after a crash (its `-wal`, `-shm` and `-journal` files) are removed, whoever made them, and deleting succeeds. Whether or not a main file is there, and whatever kind of database it is, deleting also removes the files an interrupted change of encryption may have left, in an order that a stop cannot turn into a database that comes back: `.old` and `.next` first (either may be a plain copy), with their key files, then the main file and its side files, then its key file, and the swap marker last. `.old` and `.old-key` are removed only when the swap marker of a change is there: without it they are not CairnDB's ([encryption.md section 5.8](encryption.md#58-turning-encryption-on-or-off-and-changing-the-file-key)), and stay.

A key file that may be another database's is not deleted, since a database file moved elsewhere cannot be opened without the one it left behind ([encryption.md section 5.7](encryption.md#57-creating-an-encrypted-database)):

- **A plain database:** a key file beside it is not its own, and stays. The swap marker, if any, is removed before the main file here, so that a stop leaves no marker that says otherwise.
- **An encrypted database:** a swap marker of kind 4 is written before its main file is removed, and removed after its key file. After a stop, deleting again, or opening the location, then finds the marker and removes the key file left. If the marker cannot be written (a full disk), the delete goes on without it; a stop then leaves the key file, which the next rule keeps.
- **No main file:** a key file there is removed only when the swap marker of a delete is there, or that of a change whose copy (`<name>.next`) is still there. In the second case the delete removes `<name>.old` and `<name>.old-key`, then writes 4 over the marker's byte, then removes the copy, so that a stop at any point, with or without an open after it, leaves nothing that is not finished or deleted later. Otherwise it may be that of a database moved away, and stays; a new encrypted database made there keeps it aside, or uses it if a creation that did not finish left it. So deleting a location twice leaves nothing of an encrypted database, and never removes another's key file.

Two cases cannot be told apart, and the key file goes in both:

- An encrypted database file put at the location from elsewhere, beside a key file that is not its own: a delete takes the key file for its own, since only the key could say otherwise.
- A marker of kind 4 beside a database that is still there (the program stopped between writing the marker and removing the main file): if that file is then moved away before anything opens or deletes the location, the next open there finds no main file and deletes the key file. An open that finds the main file removes the marker.

A database moves with all its files: the main file, its `-wal` file if there is one, which can hold the last writes, and its key file. The files SQLite left are not kept as a key file is: deleting the location a database was moved from removes a `-wal` file left there.

A closed encrypted database is deleted the same way, without its key: deleting fails with `databaseLocked` while a connection holds SQLite's lock on its main file. The platform's record of its write numbers is removed where the platform keeps it by the database's location (in a browser, beside the database; in Node, by the path); where it is kept by the device id (native platforms), it stays, since the id is inside the sealed file: a few bytes, never read again. The lock file stays (encryption.md section 5.6 says why). Opening the location again creates a new, empty database with a new device id.

## 3. Collection

A collection holds records of one shape. It has:

- a **name**: 1 to 64 characters from `a-z`, `A-Z`, `0-9` and `_`, starting with a letter, unique in the database;
- a **primary key** field (section 5);
- **fields** (section 6);
- an optional default merge rule (`conflicts`) for its fields;
- a **delete rule** (`onDelete`): `keepBoth` (the default), `editWins` or `deleteWins` ([merge-rules.md section 8](merge-rules.md#8-deleted-on-one-device-edited-on-another));
- a **history** setting (section 8);
- optional **indexes** (`indexes`), lists of field paths that queries use ([query.md section 10](query.md#10-indexes));
- an optional **local** setting (`local`): `true` makes the collection local-only (section 3.1). The default is `false`.
- an optional **attachments** setting (`attachments`): turns attachments on for the collection's records (section 4.1). The default is off.

A schema that breaks a rule of this document or of [query.md section 10.1](query.md#101-declaring-indexes), such as a name, type, primary key or index that is not allowed, MUST be rejected with `invalidSchema`, and nothing in it is applied. A change from one valid schema to another that section 9 does not allow fails with `schemaChangeNotAllowed` instead.

A write, read or query that names a collection the device's current schema does not have fails with `invalidValue`.

### 3.1 Local-only collections

A collection with `local: true` is **local-only**: its records stay on the device that wrote them and never sync. It suits data that belongs to one device, such as its settings, drafts or a cache.

- Its records are written, read, queried, merged and kept in history like any others, but its writes are never sent to other devices, and a device never takes in another device's write to it ([storage.md section 4.7](storage.md#47-local-only-collections)).
- One transaction MAY write to local-only and other collections. It is still stored whole or not at all, and only its writes to the other collections are sent.
- `local` is `true` or `false`; any other value is rejected with `invalidSchema`. It cannot change between schema versions (section 9.1): to move data between a local-only collection and another, add a new collection and copy the records with ordinary writes.
- Exports include local-only collections (section 12).
- History shows a local-only record's writes as made by the device's local id, a second device id that never leaves the device ([storage.md section 4.7](storage.md#47-local-only-collections)).

## 4. Record

A record is one entry in a collection: a primary key and a value for each field that is set.

- A field that is not set has no value. Reading it gives the language's "absent" value (`undefined` in JavaScript, `nil` in Swift, `null` in Kotlin).
- Writing `null` to an optional field unsets it. Absent and `null` are the same thing in CairnDB: an insert that gives `null` for a field is an insert that leaves it out, so the field gets its `default`, if it has one. A counter or a set cannot be `null` (`invalidValue`).
- Counters and sets always have a value: a counter starts at 0, and a set with nothing in it reads as an empty list. Their value comes only from additions (and, for sets, removals). A `default` on a counter or a set is the starting value of an insert that leaves the field out, given as additions, not a value the field shows: a record that existed before the field was added reads 0 or an empty list (section 9.1).
- A record MAY hold values for fields the device's schema does not know (written by a device with a newer schema). The device MUST keep and pass on those values unchanged, and MUST NOT show them to the app (section 9.4).

### 4.1 Attachments

With the attachments add-on, a record can keep files, such as photos, scans and documents, as **attachments** ([ADR 0008](../decisions/0008-attachments.md)). An attachment belongs to a record, not to a field. A record has zero or more, each under an **attachment id** that is unique in the record.

**Turning them on.** A collection turns attachments on in its schema:

| Setting | Values | Default |
|---|---|---|
| `attachments` | `false`, `true`, or an object with either or both of the settings below | `false` (off) |
| `attachments.maxSize` | the largest content a write on this device may put, in bytes, from 1 to 4 GiB (4,294,967,296) | 64 MiB (67,108,864) |
| `attachments.conflicts` | `keepBoth` or `lastWins` ([merge-rules.md section 5.7](merge-rules.md#57-attachments)) | `lastWins` if the collection's `conflicts`, or else the database's, is `lastWins`; otherwise `keepBoth` |

`true` is the object with both defaults; a setting left out of the object takes its default. Any other value is rejected with `invalidSchema`. Without the add-on, a schema that turns attachments on is rejected with `notSupported`. A local-only collection (section 3.1) may turn them on; their content then never leaves the device.

**What an attachment is:**

- its **id**: 1 to 255 bytes of UTF-8, without U+0000, compared byte by byte. The app gives it, or CairnDB generates a [UUIDv7](https://www.rfc-editor.org/rfc/rfc9562#section-5.7) as for keys (section 5). Another device may have written it, so an app that uses an id as a file name checks it first (`/`, `..`);
- its **media type**, as the app gives it: 3 to 255 characters from U+0020 to U+007E, with a `/`, such as `image/jpeg`. CairnDB does not check that the content is of that type;
- its **size**: the content's length in bytes;
- its **hash**: the SHA-256 of the content;
- its **content**, which is kept apart from the record and encrypted ([encryption.md section 10](encryption.md#10-attachments)). The record holds only the attachment's metadata, about 150 bytes, so the size limit of a transaction (section 6.2) counts the metadata, not the content.

**Writing:**

- `prepareAttachment(collection, mediaType, size, content)` stores content on the device, encrypted, and returns a **prepared attachment** to put in that collection. The content is a stream of exactly `size` bytes, read once (a JavaScript `Blob` or `File` gives its size). A `size` above the collection's `maxSize` fails with `invalidValue` before any byte is read, and so does a stream that ends at another length. It runs outside any app transaction, since content can be large: called inside one, it fails with `invalidValue`. Prepared content stays until a committed write puts it, the app discards it (`discardAttachment`), or the database closes (its bytes go when it opens next, [storage.md section 15.2](storage.md#152-attachments-phase-2)).
- `putAttachment(record, id, attachment)` adds a prepared attachment to a record that exists, or replaces the one with that id. The id may be left out, and is then generated. A prepared attachment is put by one committed write; after a transaction that failed, it can be put again.
- `removeAttachment(record, id)` removes it. It fails with `notFound` when the record shows no attachment of that id and has no open conflict on it; with an open conflict, it removes the attachment and closes the conflict, as any write that saw every version does ([merge-rules.md section 7](merge-rules.md#7-resolving-a-conflict)).
- An insert may put prepared attachments with the record. Each put or removal is a write of the record (history kind `update`, or `insert` with an insert), and may be part of an app transaction with other writes.
- A collection that does not turn attachments on in the device's schema fails these with `invalidValue`.

**Reading:**

- `attachments(record)` lists the record's attachments, in order of id, each with its id, media type, size, hash and **content state**: `local` (the content is on this device), `uploading` (this device put it in a collection that syncs, and the remote store does not have it yet), `remote` (not on this device, in a database that syncs: in the remote store, or to be uploaded there by the device that put it), or `unavailable`, with a reason: `notFound` (a download found the store does not have it, or has wrong bytes: the device that put it has not uploaded it yet, or it was lost), `noStore` (the database keeps attachment content on each device only), or `tampered` (the content does not match the attachment, [encryption.md section 10](encryption.md#10-attachments), or its bytes on this device are damaged, [sync.md section 7.10](sync.md#710-attachment-content)). A database that does not sync has no remote store: content that is not on the device is `noStore`.
- `readAttachment(record, id)` returns the content as a stream. Content that is not on the device is downloaded first ([sync.md section 7.10](sync.md#710-attachment-content)): a binding with asynchronous reads waits for the download (it asks again when the record shows other content meanwhile or another tab holds the database, and fails with `notFound` only once a download made for it found nothing); one whose reads cannot wait, such as Rust's, fails the read with `attachmentUnavailable` (`downloading`), asks sync for the download, and tells the app when it is held, so the app reads again; when equal versions of the attachment are current ([merge-rules.md section 5.7](merge-rules.md#57-attachments)), a read whose content is unavailable or does not check uses the next equal version's; when it cannot be, the read fails with `attachmentUnavailable` and the reason (`downloading`, `notFound`, `noStore` or `offline`). A read of content that does not fit its attachment fails with `tampered`: the stream fails before it ends the first time, and every later read fails with `tampered` at once.
- `releaseAttachment(record, id)` removes the device's copy of content that the remote store is known to hold, so the next read downloads it again, and returns whether it removed any. It does nothing to other content (`uploading`, never uploaded, or with no remote store). The store is known to hold what it said it held when the content was uploaded or downloaded; it is not asked again, so content it lost since is lost. With `attachmentDownload` ([sync.md section 16](sync.md#16-options)), released content may be downloaded again without a read.

**Merging.** Each attachment id of a record merges as a field does, under the collection's attachment rule ([merge-rules.md section 5.7](merge-rules.md#57-attachments)). A record with an attachment in conflict is in conflict, and `hasConflicts` finds it ([query.md section 9](query.md#9-conflicts-in-queries)). The app reads an attachment's conflict as it reads a field's, apart from field conflicts and by attachment id, so a field and an attachment of one name never mix, and resolves it with `resolveAttachment(record, id, choice)`, where `choice` is one of the conflict's versions, a prepared attachment, or none to remove it; it fails with `noConflict` if that attachment has no open conflict on the device.

**What the app sees.** History, conflict and resolve reads give an attachment's id, media type, size and hash, never its key, address or stream length, which stay in the core. `resolveAttachment` names a version by the write that holds it, and the core takes its key and address from the log. A prepared attachment is an opaque handle: its key is held only in the core's memory and wiped when it is put, discarded, or the database closes. Only test builds can give the key and nonce prefix of a put, as the vectors do. The raw change log, whose entries hold them, is for tests and for the sync host only: an implementation gives it to test databases, and to a build with sync only among the host's unstable calls, never among the calls an app is meant to use.

**Lives and history.** A deleted record shows no attachments; a record kept by an open delete conflict shows its own. An insert that starts a new life (section 7) starts with only the attachments it puts. History shows each put with the attachment's metadata, and each removal; restoring (section 8.3) is for fields only. Content that no record shows any more is deleted ([storage.md section 15.2](storage.md#152-attachments-phase-2)), so history keeps metadata, not content.

Exports (section 12) leave attachments out.

## 5. Primary keys

Every collection names one field as its primary key. That field MUST be at the top level and have type `string`. It MUST NOT have a `default` or `conflicts`, and MUST NOT be named in a declared index (it always has an index, [query.md section 10.1](query.md#101-declaring-indexes)); a schema that breaks this is rejected with `invalidSchema`. It MAY say `required`, which changes nothing: a key always has a value.

- A key is 1 to 512 bytes of UTF-8, without U+0000, like every string (section 6.2). Keys are compared byte by byte.
- A key never changes. To "rename" a record, insert a new one and delete the old one.
- **Chosen by the app:** an insert that gives the key uses it.
- **Generated:** an insert that leaves the key out gets a new [UUIDv7](https://www.rfc-editor.org/rfc/rfc9562#section-5.7), written in lower case with hyphens (`0193b0d2-8f4e-7c3a-9d21-5e6f7a8b9c0d`). UUIDv7 values start with the time, so records created close together sit close together in indexes. Implementations MUST use a cryptographically secure random source for the random part. An app MAY give a **key generator** when it opens the database (`keyGenerator`): a function that gets the collection's name and returns the key. An insert that leaves the key out then gets that key in place of a UUIDv7, checked as a key the app gives (`invalidValue` if it is not a valid key, `exists` as below); a generator that fails, or gives something that is not a string, fails the insert with `invalidValue`, and nothing is written. Keys it gives that two devices both use merge as below.
- An insert MUST fail with `exists` if the device already holds a live record with that key.
- Two devices that insert the same key without seeing each other's insert do not fail: their values merge field by field, as concurrent writes ([merge-rules.md section 9](merge-rules.md#9-inserts)). Apps that want separate records SHOULD let CairnDB generate keys.

## 6. Fields

### 6.1 Declaring a field

Each field has a **name**, a **type**, and these optional settings:

| Setting | Meaning | Default |
|---|---|---|
| `required` | The field MUST have a value. Inserts without it fail with `required`; this device's writes that unset it fail with `required` (for writes from other versions, section 9.4). | `false` |
| `default` | Value used when an insert leaves the field out. | none |
| `conflicts` | Merge rule for this field ([merge-rules.md](merge-rules.md)). | the collection's, then the database's, then `keepBoth` |

Field names: 1 to 64 characters from `a-z`, `A-Z`, `0-9` and `_`, starting with a letter. A **field path** names a field inside nested objects with dots: `address.city`.

Every field also has a **field id**, fixed when the field is added and never changed, not even by a rename. Implementations MUST store values by field id, not by name (section 9.3). The field id is internal; apps use names.

### 6.2 Types

| Type | Values | Notes |
|---|---|---|
| `string` | Unicode text, UTF-8, at most 1 MiB, without U+0000 | Not normalised: CairnDB stores exactly what the app gives. A string with U+0000 (the null character) is rejected with `invalidValue`, because many platforms end a string there. |
| `number` | 64-bit floating point | MUST be finite. `-0` is stored as `0`. A whole number that no 64-bit float holds exactly, such as 2⁵³ + 1, is rejected with `invalidValue`, never rounded. An implementation MAY also reject a whole number written with more than 39 digits (beyond 2¹²⁸) even when a float holds it exactly; apps write such values with an exponent. |
| `integer` | whole numbers from −2⁶³ to 2⁶³−1 | |
| `boolean` | `true` or `false` | |
| `date` | a moment in time, in milliseconds since 1970-01-01T00:00:00Z, as a 64-bit integer | No time zone is stored. |
| `bytes` | up to 1 MiB of binary data | |
| `object` | nested fields, declared with their own types | Each nested field has its own merge rule (section 6.3). |
| `array` | an ordered list of values of one declared item type | Replaced as a whole, or merged as a set (section 6.4). |
| `text` | collaborative text | Always merged with the `text` rule. Not available yet: until the text algorithm is chosen ([merge-rules.md section 5.5](merge-rules.md#55-text)), a schema with a `text` field MUST be rejected with `notSupported`. |
| `counter` | a whole number changed only by adding and subtracting | Always merged with the `counter` rule (section 6.5). |

Values that do not fit the type MUST be rejected with `invalidValue`, and the write MUST NOT happen.

A binding converts the app's values from its language's own types. It refuses some values with `invalidValue` before it converts them: no schema could hold them, and converting them would be costly. The JavaScript binding refuses:

- a value nested more than 64 levels deep, or one that contains itself;
- a value in a record, a query or a schema that throws when it is read, such as a `Proxy`;
- one call that writes (an insert, update or other write, a bulk write or a transaction) with more than 1,000,000 values in all, counting a value each time it appears (a shared value counted at each place) and each hole of a sparse array as one.

The same limits apply to queries (`invalidQuery`) and schemas (`invalidSchema`) given as such values.

**How large a write can be.** A transaction in a collection that syncs is sent to other devices whole, so its encoding ([storage.md section 5.6](storage.md#56-canonical-encoding-and-digest)) is at most 4 MiB less 64 bytes ([storage.md section 5.5](storage.md#55-taking-in-a-transaction-from-another-device)); a larger one fails with `invalidValue`, and nothing is written. So the largest record one write can produce is one whose values, with the write's own fields, encode within that limit: a little under 4 MiB. A larger record is built by several writes in several transactions, or its large values are kept as attachments (phase 2). A transaction that writes only to local-only collections ([storage.md section 4.7](storage.md#47-local-only-collections)) never leaves the device, and has no size limit. These are limits of the JavaScript binding: a binding that takes values in another form may accept a value with more than 1,000,000 values that the JavaScript binding refuses.

Files are not a field type. They are attachments, which belong to a record and come with the attachments add-on ([ADR 0008](../decisions/0008-attachments.md)).

### 6.3 Nested objects

An `object` field declares its own fields. Each nested field is merged on its own, with its own rule: two devices that change `address.city` and `address.street` do not conflict.

A nested field takes its rule from, in order: its own `conflicts`, the `conflicts` of the enclosing object fields (innermost first), the collection, the database, then `keepBoth`.

Objects MAY be nested up to 8 levels deep. An `object` field at the top level is level 1, an `object` field inside it level 2, and so on; a schema with an `object` field at level 9 is rejected with `invalidSchema`. An `object` field MUST NOT give `required` or `default`, not even `required: false`; its `conflicts`, if any, is passed on to the fields inside it.

An update MAY give an `object` field an object. It changes only the nested fields that object lists; the others keep their values. `null` for an `object` field unsets every field inside it, at any depth, except counters and sets, which keep their values (section 4). An update that gives one field twice, by its path and inside an object, fails with `invalidValue`.

### 6.4 Arrays

An `array` field holds a list of values of its declared `items` type. The `items` type MUST be one of `string`, `number`, `integer`, `boolean`, `date` or `bytes`: arrays of objects, arrays, counters or `text` are not allowed. An array is merged in one of two ways:

- **As one value** (the rule `keepBoth`, `lastWins` or custom): a change replaces the whole list. Use this for lists whose order matters and which one person edits at a time.
- **As a set** (the rule `set`): the list is unordered and holds each value at most once. Devices add and remove single values. The `items` type MUST then be `string` or `integer`. A set is read in a fixed order: strings by their UTF-8 bytes, integers from smallest to largest.

**How large a record can grow.** Several writes together can build a set, and a record, larger than one write can be. SQLite stores at most 1,000,000,000 bytes in one value, and in one row. This version sets no lower limit: a record that would pass SQLite's cannot be stored, so taking in the transaction that would make it so fails, for every transaction taken in with it. A set is stored as JSON text ([storage.md section 6.2](storage.md#62-in-record-columns)), in which some characters take six bytes for one, so about 167 MB of such text is enough. Apps SHOULD keep a set far smaller, and keep many values as records of their own.

### 6.5 Counters

A `counter` field holds a whole number that devices change by adding or subtracting an amount. It never conflicts: all additions count.

- A counter MAY declare a `scale` from 0 to 9 (default 0). With scale *s*, the stored whole number counts units of 10⁻ˢ: with scale 2, the stored value 1250 means 12.50. This gives exact decimal amounts, such as money, without floating point.
- Bindings MUST accept and return scaled counters exactly: as a decimal string or the language's exact decimal type, never as a floating-point number. An amount is a whole number, at any scale, or a decimal string `-?[0-9]+(\.[0-9]+)?`, also at scale 0. An amount written with more decimal places than the scale MUST be rejected with `invalidValue`. The places are counted as written, trailing zeros included: with scale 2, `"1.230"` is rejected although it equals `"1.23"`. So is an amount that does not fit a 64-bit signed integer in units of the scale.
- An insert's value for a counter counts as an addition from zero. A counter's `default` is the amount an insert adds when it leaves the field out (section 4).
- Each device's own total MUST fit in a 64-bit signed integer; an addition that would overflow it MUST be rejected with `counterOverflow`. The merged total MUST be computed exactly (at least 128 bits). A binding that cannot represent a merged total MUST report `counterOverflow` on read rather than return a wrong value.
- A counter cannot be set to a value directly. To set it, add the difference; another device's concurrent addition still counts.

Floating-point counters are not offered: adding the same floating-point numbers in a different order can give a different result, so two devices could disagree.

## 7. Deletion

Deleting a record removes it from reads and queries. The device MUST keep a marker for the deleted record (a **tombstone**: key, delete write, time), so that devices that were offline learn of the delete. A tombstone MUST be kept until every device in the database is known to have it; how devices learn that is part of the sync protocol, not this document.

A device that holds a tombstone MAY insert the key again. The new insert starts a new record: nothing from before the delete carries over, counters and sets included ([merge-rules.md section 9](merge-rules.md#9-inserts)).

What happens when one device deletes a record and another edits it at the same time is set per collection by `onDelete` ([merge-rules.md section 8](merge-rules.md#8-deleted-on-one-device-edited-on-another)).

## 8. History

Every record keeps a history of its writes, so that a value can be inspected or restored.

### 8.1 What is kept

Each history entry holds:

- the field path (or the whole record, for inserts and deletes);
- the value written (for counters, the amount added; for sets, the value added or removed; for `text`, the edit);
- the author, the device id and the time of the write (the write's clock reading, [merge-rules.md section 3](merge-rules.md#3-clocks-and-order));
- the kind of write: `insert`, `update`, `delete`, `resolve`, `keep` (a deleted record kept).

A record's history holds the writes of every life of the key: those before a delete, those made while it was deleted, and those after an insert started it again (section 7).

A write made under an older schema version is shown as a migration translates it, if one does ([migrations.md section 6](migrations.md#6-history)).

History is part of the record: it syncs with it, and every device that holds the same writes and runs the same schema version holds the same entries. History reads return those that the record's history setting keeps (section 8.2).

### 8.2 How long it is kept

| Setting | Keeps |
|---|---|
| `history: { days: n }` | entries whose time is at most *n* days before the device's current time |
| `history: { changes: n }` | the *n* most recent writes per record, with all their changes |
| `history: "forever"` | all entries |
| `history: "off"` | nothing |

The default is `{ days: 90 }`. *n* is a whole number from 1 up; any other setting is rejected with `invalidSchema`.

The setting decides what history reads return. Entries it does not keep are **expired**: history reads leave them out. Merging may still need an expired entry, because a write made at the same time on another device can arrive later, so the setting does not remove anything from storage. Nothing else removes them either ([storage.md section 12](storage.md#12-history), [ADR 0009](../decisions/0009-format-1-keeps-the-whole-log.md)). Whatever the setting, the values an open conflict refers to (its base and its versions, [merge-rules.md section 6](merge-rules.md#6-conflicts)) stay readable through the conflict until it is resolved.

### 8.3 Restoring a value

Restoring writes an old value again as a new, ordinary write. It does not undo later writes or rewrite history. Like any write, it can conflict with a concurrent write on another device.

- The value is the one a given write of the record set the field to, as history shows it: in the write's shape at the device's version, translated by migrations if any are ([migrations.md section 6](migrations.md#6-history)). That write may be any write in the log, from any life of the record, also one the history setting no longer shows: the setting limits what history reads return, not what can be restored.
- Restoring works on a record that exists; otherwise, or if the write did not set that field of that record, it fails with `notFound`.
- Only value fields can be restored. Counters and sets change only by additions and removals, so restoring one fails with `invalidValue`.
- A value that a migration step gave may have to be worked out again ([storage.md section 13](storage.md#13-migrated-writes)). If a function or merge rule it needs fails now, is not registered or gives another result, restoring fails with `migrationFailed` and writes nothing. It also fails when history then shows, for that field, the change the write itself made in its older version: that is not the value the entry had.
- Restoring "no value" to a `required` field fails with `required`, as any write that unsets it.

## 9. Schema changes

The schema is versioned. Each change raises the database's schema version by one. Devices MAY run different schema versions at the same time; sync MUST still work between them.

The changes in section 9.1 need no change to data. A version MAY also transform records written under the version before it, with a migration (section 9.6).

### 9.1 Allowed changes

| Change | Rule |
|---|---|
| Add a field | The field MUST be optional or have a `default`. Records that existed before read the default, or have no value. A counter reads 0 and a set an empty list in those records, whatever their `default` (section 4). |
| Remove a field | Values stay stored, so devices on older versions keep working, but are no longer shown. The field id MUST NOT be reused. |
| Rename a field | Changes the name only; the field id stays (section 9.3). |
| Change a merge rule | Allowed between `keepBoth`, `lastWins` and custom rules (section 9.2). |
| Change `onDelete` or `history` | Allowed. A changed `history` applies to all the record's writes once the device runs the new version. `onDelete` is chosen per record from the competing writes, as in section 9.2. |
| Change a field's `default` | Allowed. Inserts under the new version use the new default, and a field with no write in a record's current life shows the default of the device's version. Counters and sets are the exception: they show their additions, so a new default changes only later inserts. The base of a conflict that is a default keeps the default of the oldest version among those the competing writes were made under, stored by value ([storage.md section 8](storage.md#8-conflicts-and-counter-totals)). |
| Add or remove a collection | Allowed. A removed collection's records stay stored, as for a removed field. |
| Turn attachments on, or change their `maxSize` or `conflicts` | Allowed (section 4.1). `maxSize` limits only later writes on the device that has it. A changed `conflicts` is chosen as in section 9.2: each put or removal records its rule. |
| Add or remove an index | Allowed. Changes no data, and does not affect other devices ([query.md section 10.1](query.md#101-declaring-indexes)). |

These changes MUST be rejected with `schemaChangeNotAllowed`:

- changing a field's type;
- making an optional field required;
- changing a field's rule to or from `text`, `counter` or `set`, which are bound to how the data is stored. Add a new field and move the data instead;
- changing the primary key field;
- changing a collection's `local` setting (section 3.1).
- turning a collection's attachments off once a version has turned them on (section 4.1).

To change a field's type, add a new field and fill it from the old one with a migration (section 9.6). A migration cannot fill a counter or a set ([migrations.md section 8](migrations.md#8-limits)); the app moves such data with ordinary writes.

### 9.2 Changing a merge rule

Every write records the schema version it was made under, and the rules that version gave it: the merge rule of each field it sets, and the collection's `onDelete`. A device uses these recorded rules, never its own schema's, so it can merge writes made under a version it does not have ([storage.md section 5](storage.md#5-the-change-log)). When competing writes were made under different rules:

1. if any of them was made under `keepBoth`, `keepBoth` applies;
2. otherwise, the rule of the newest schema version among them applies. If several were made under that version, the latest of them in write order ([merge-rules.md section 3.3](merge-rules.md#33-write-order)) gives the rule.

The competing writes are all the field's current versions ([merge-rules.md section 4](merge-rules.md#4-what-at-the-same-time-means)), counted before equal values count as one ([merge-rules.md section 10](merge-rules.md#10-equal-values)). So a version made under `keepBoth` makes the rule `keepBoth` even when its value equals another version's.

The delete rule `onDelete` is chosen the same way, from the open deletes and the edits they did not see ([merge-rules.md section 8.1](merge-rules.md#81-several-deletes-and-what-counts-as-an-edit), [storage.md section 9.3](storage.md#93-computing-a-record-from-the-log)): if any of them recorded `keepBoth`, `keepBoth` applies; otherwise the `onDelete` recorded by the latest in write order of those made under the newest version among them.

So a conflict that was open before the change stays open until someone resolves it, and a device still on an older version never makes a change win quietly where the newer schema says "keep both".

### 9.3 Renaming a field

Values are stored by field id, so a rename moves nothing. A device on an older version writes the field under its old name; a device on the newer version reads the same value under the new name.

### 9.4 Devices on different versions

- A device MUST keep values for field ids its schema does not know, and MUST pass them on unchanged when it syncs.
- A device MUST NOT show those values to the app, and MUST NOT let the app write them.
- A device MUST accept writes made under a newer schema version for fields it knows, and merge them by the rules in section 9.2, using the merge rule and delete rule each write records.
- A device MUST accept a write made under another version that unsets a field its own version makes `required`: a later version may have made the field optional. The field then shows no value. `required` is checked on the device's own writes only.
- Writes to fields a device does not know still count as edits when a record is deleted at the same time ([merge-rules.md section 8.1](merge-rules.md#81-several-deletes-and-what-counts-as-an-edit)).
- A device MAY ask the app to upgrade when it sees writes from a newer schema version.

### 9.5 Adding collections without writing a version

A binding MAY let an app give its collections without schema versions (for example, the collections to create the database with, then more collections added later). The versions it stores are then built by one rule, so that every binding builds the same versions and two devices of one app agree on them:

- the first collections given (those the database is created with, if it is created with any) are version 1, holding exactly those collections;
- each later addition is the next version: every collection of the newest version, without its `migrate` list (which translates only from the version before it, [migrations.md section 3](migrations.md#3-declaring-a-migration)) and without the `renamedFrom` of any of its fields, nested ones included (which names a field of the version before it, [storage.md section 4.3](storage.md#43-schema-versions-and-ids)), with the new ones added; the newest version's `conflicts` setting is carried over, and nothing else is set;
- adding a collection that the newest version already has fails with `invalidSchema`: changing a collection needs a version written out in full.

An app that later writes its versions out MUST write these same versions, in the same order, before its own.

### 9.6 Transforming data

A collection in a schema version MAY have a `migrate` list: steps that set fields from the record as it was in the version before, or delete records the new version does not keep. A migration never writes. Each device reads the writes made under older versions as the migration translates them, including writes that arrive after it moved up, so devices agree and nothing that was written at the same time is lost. [migrations.md](migrations.md) has the rules.

## 10. Errors

Every binding reports these names, so apps can tell errors apart in any language. Errors of storage are in [storage.md section 14](storage.md#14-errors), errors of encryption in [encryption.md section 12](encryption.md#12-errors), errors of queries in [query.md section 12](query.md#12-errors), and `migrationFailed` in [migrations.md section 4.4](migrations.md#44-when-a-function-fails). The rows marked **phase 2** come with encryption and sync, which are not built yet ([ADR 0011](../decisions/0011-encryption.md), [ADR 0012](../decisions/0012-sync-protocol.md)): no binding reports them today. Sync's own protocol errors and notices ([sync.md sections 13 and 15](sync.md#13-errors)) reach the app as data in the sync status, not as these errors.

Every error carries four things, and bindings MUST pass all four on:

- its **name**, from these tables;
- a **message** for people, saying what was wrong and where. It MAY quote keys and values, so logs leave it out by default (section 13);
- a short **hint** for people on how to fix it, one per name;
- a **docs anchor**: `errors#` and the name in lower case, with a hyphen before each word that started with a capital (`errors#invalid-value` for `invalidValue`). It names the error's section on the error page of the documentation.

| Error | When |
|---|---|
| `invalidSchema` | A schema breaks a rule of this document (section 3). |
| `schemaChangeNotAllowed` | A change between schema versions that section 9.1 does not allow. |
| `notSupported` | A schema uses something this version of CairnDB does not offer yet: a `text` field (section 6.2), or attachments without the attachments add-on (section 4.1). |
| `invalidValue` | A value or a key does not fit its field (sections 5 and 6.2); a write names a field the schema does not have, gives a field twice, gives no field at all, or changes the primary key; an update or restore gives a counter or a set, or an insert gives one `null` (sections 4, 5, 6.3, 6.4, 6.5 and 8.3); a write, read or query names a collection the schema does not have (section 3); a database name is not of the form of section 2; an upsert gives no key (section 11); an attachment id or media type is not of the form of section 4.1, its content is larger than `maxSize`, or its collection does not turn attachments on; an import's input is not an export of collections the schema has, or has a line longer than its `maxLineBytes` or with more values than that allows, or its `onExisting` or `maxLineBytes` is out of its form or range, or, in a binding, a staged import that is not under way is used (section 12); a database to open or delete is not a CairnDB database (section 2); an app transaction in collections that sync is too large to be sent, its encoding over 4 MiB less 64 bytes (section 6.2, [storage.md section 5.5](storage.md#55-taking-in-a-transaction-from-another-device); a later version may give this case its own name, `transactionTooLarge`); on Windows, a database path with a `:` anywhere but right after its drive letter (section 2); in the JavaScript binding, a value nested more than 64 levels deep, containing itself or throwing when it is read, or a write call with more than 1,000,000 values, holes of sparse arrays counted (section 6.2); an open option out of its range (`batchWrites`, `statementCache`, `durability`, `checkpoint`, `cacheSize`, `pageSize`; [storage.md section 3](storage.md#3-the-sqlite-database)); an app's key generator that fails or gives a key that is not valid (section 5); in the JavaScript binding, an option of where and how a database runs out of its form or range (`thread`, `timeout`, `folder`, `opfsRetry`, `workerUrl`, `wasmUrl`, `onListenerError`, a delete's `wait`), or a database to keep in OPFS run in the page rather than a Worker; in phase 2, a key slot that the key file has no room for, or removing its last slot, or a new or newly encrypted database whose pages are under 1,024 bytes ([encryption.md section 5.1](encryption.md#51-the-key-file)), or sync started on a database opened with `durability` `normal` ([storage.md section 4.5](storage.md#45-a-copied-or-restored-database)). |
| `required` | A write leaves a `required` field without a value (section 6.1). |
| `exists` | An insert gives a key the device already holds as a live record (section 5); so does an import, unless its `onExisting` is `skip` or `replace` (section 12). |
| `notFound` | An update, delete, counter addition, set addition or removal, or restore names a record that does not exist (deleted or never made); or a restore names a write that did not set that field of that record (section 8.3); or a removal or read names an attachment id the record does not have (section 4.1). A record kept by an open delete conflict exists. |
| `counterOverflow` | A device's own counter total would leave 64 bits (section 6.5). |
| `noConflict` | `resolve`, `resolveDelete` or `resolveAttachment` finds no open conflict to resolve on this device ([merge-rules.md sections 7 and 8](merge-rules.md#7-resolving-a-conflict)). |
| `databaseLocked` | A database is opened or deleted while it is open in another connection, or while a lock is left that the binding cannot prove stale (section 2); or a write waited longer than the app allows for the record of its write numbers, which another process with a copy of the database holds ([storage.md section 4.5](storage.md#45-a-copied-or-restored-database)); in the JavaScript binding, an open that took longer than the app's `timeout` (it waited for another tab or process that holds the database, for the app's answer to an encryption question, or for a long step such as making a key); in whichever thread it runs, such an open asks the app nothing more and stops at its next step, and holds the database only until the step it is on and the app's answers still running end, while another open of it in the same process is refused with `databaseLocked` saying so. |
| `databaseClosed` | A call is made on a database that was closed or deleted (section 2), or was still running when it closed. |
| `storage` | The database file or the platform failed: SQLite reported an error, the platform's storage could not be read or written, the file does not hold what the core wrote, or a database to open or delete is at a location that cannot be opened (section 2); in the JavaScript binding, a file of the package (its Worker module or WebAssembly) could not be loaded, or a call got no answer within the app's `timeout`, after which a write may still have been saved. The message says what failed. |
| `wrongKey` | **Phase 2.** The key the app gives, or the secret given for a key slot (passphrase, passkey, platform key), does not open an encrypted database's key file ([encryption.md section 5.2](encryption.md#52-opening-the-key-file)). |
| `keyUnavailable` | **Phase 2.** The platform's key store holds no key for the database, or the person cancelled the prompt (encryption.md section 5.2). |
| `unsupportedSuite` | **Phase 2.** A key file, sealed object or signature names an encryption suite this version of CairnDB does not know ([encryption.md section 2.2](encryption.md#22-suite-1)). |
| `badSignature` | **Phase 2.** A received batch or grant has a signature that is not valid, or one made by keys that were not a current device's (or the identity's) when it was made ([encryption.md sections 8.3 and 9.4](encryption.md#94-taking-in-a-batch)). |
| `tampered` | **Phase 2.** A received batch, grant or attachment fails its seal, padding, chain or content hash ([encryption.md section 12](encryption.md#12-errors)). An encrypted page that fails on the device's own disk is `storage`. |
| `attachmentUnavailable` | **Phase 2.** Reading an attachment whose content is not on the device and cannot be read yet, or at all (section 4.1). The reason says why: `downloading` (a binding whose reads cannot wait has asked sync for the content; read again once it is held), `notFound`, `noStore`, or `offline` (sync does not run, or the remote store could not be reached; the content stays asked for, and the read may work once sync reaches the store). Content that does not fit its attachment is `tampered` instead. |
| `databaseNotEmpty` | **Phase 2.** The app asks to join a database that already syncs with a database that holds data ([sync.md section 7.3](sync.md#73-joining)). |
| `deviceRemoved` | **Phase 2.** The app makes a pairing code or removes a device on a database whose device was removed ([sync.md section 15](sync.md#15-sync-status-for-the-app)). |
| `pairingFailed` | **Phase 2.** Pairing did not finish ([sync.md section 9.3](sync.md#93-ending-a-pairing)). The reason says which: `expired` (its lifetime passed, 10 minutes by default), `tampered` (it ran out of time after a slot held a body that failed its MAC or commitment), `slotTaken` (someone else wrote a slot first), `addRefused` (the relay refused the current device's `addDevice`), `notAdded` (the new device joined, but after 10 minutes from the pairing's end the relay showed that it is not added; its keys and the joining database are dropped), `interrupted` (the current device restarted before the relay stored its `addDevice`, which it stored since: the new device is added, though its pairing was lost), `invalidValue` (the new device already syncs that database, or cannot join it), or the name of the relay's error for a mailbox request. |

## 11. Upsert and bulk writes

- An **upsert** takes a record with its key. If the device holds no live record with that key, it is an insert (section 5). Otherwise it is an update of the fields the record gives (section 6.3): fields it leaves out keep their values, and a counter or a set in it fails with `invalidValue`, as in any update. An upsert without a key fails with `invalidValue`. An upsert that gives only the key of a live record writes nothing.
- A **bulk insert, upsert or delete** takes a list of records (of keys, for a delete) and makes one write per item, in list order, in one transaction. Each item has its own result: its key, or the error that left it out.
  - An item that fails a check (`invalidValue`, `required`, `exists`, `notFound`, `counterOverflow`) is left out, and the others go on. Each item is checked against the state the items before it left, so a key given twice in one bulk insert fails the second time with `exists`.
  - The items that pass are stored together, as one transaction.
  - A failure of the storage itself (`storage`, `storageFull`) fails the whole call, and nothing is stored.
  - Inside a larger transaction, the items are part of it, and an item left out does not stop the transaction from committing.

## 12. Export and import

An **export** writes the records of a database, or of the collections the app chooses, as text that other programs can read. An **import** reads an export into a database. They move data between databases and apps. An export is not a backup: it holds each record's current values, not its history or change log, its conflicts only when the app asks for them (`conflicts`), and no attachments (section 4.1) or their content.

A database may hold transactions **set aside** ([storage.md section 5.7](storage.md#57-quarantine)), which its records do not show. By default an export has what the database shows, and MUST say how many transactions it leaves out: to the caller, with the number of records written, and in the header. The app can ask for the set-aside work (`setAside`, off by default). The records are then written as they would be if no cut-off applied: with every transaction quarantined for a cut-off, as dependent or as waiting taken back in, as storage.md section 5.7 takes them back. The database itself MUST stay as it was. A transaction that still cannot go in, for `schemaMismatch` or `invalidValue`, because it waits for one the device lacks, or because it stayed out when the database started over (`startedOver`), is left out and counted. The count is of transactions, over all collections, also when only some are exported.

An export is UTF-8 text in JSON Lines form: one JSON object per line, written as canonical JSON ([storage.md section 6.3](storage.md#63-canonical-json)), each line ended by a line feed.

1. The first line is the **header**, with:
   - `cairndbExport`: the export format, `1`;
   - `database`: the database name;
   - `schemaVersion`: the schema version the device ran;
   - `collections`: the names of the exported collections, sorted by code point;
   - `setAside`: how many set-aside transactions the export leaves out, a whole number. Left out when it is 0. An import ignores it.
2. Then comes one line per **record**: the header's collections in order, and each collection's records sorted by key, byte by byte. A record line has:
   - `collection`: the collection's name;
   - `key`: the record's key;
   - `values`: the record's fields that have a value, except the primary key, with nested objects as objects;
   - `conflicts`, only when the app asked for conflicts (`conflicts: true`, off by default) and the record is in conflict ([merge-rules.md section 6](merge-rules.md#6-conflicts)): an object with `fields`, each field in conflict by its path (dotted for a field in a nested object) with its `base` and its `versions` (their values in write order, latest last), an absent value written as `null`; and `delete`, `true` when the record has a delete conflict (merge-rules.md section 8). It does not change the format: the header stays as it is, `cairndbExport` stays `1`, and an import ignores it.

Each value is written in its field's form:

- `string` and `boolean` as JSON strings and booleans;
- `number` as [storage.md section 6.3](storage.md#63-canonical-json) writes numbers;
- `integer` and `date` as exact whole numbers;
- `bytes` as standard base64 with padding;
- `array` as a JSON array, a set's values in set order;
- `counter` as an exact decimal string with exactly as many decimal places as its scale (`"12.50"` at scale 2, `"7"` at scale 0).

A field in conflict is exported with the value it shows ([merge-rules.md section 6](merge-rules.md#6-conflicts)). Deleted records are left out; a record kept by an open delete conflict exists and is exported. Local-only collections are exported like the others. For example:

```
{"cairndbExport":1,"collections":["notes"],"database":"shop","schemaVersion":2}
{"collection":"notes","key":"n1","values":{"pinned":true,"stars":"4.5","title":"Hello"}}
```

With conflicts asked for, a record whose `title` two devices changed at once:

```
{"collection":"notes","conflicts":{"delete":false,"fields":{"title":{"base":"Hello","versions":["Hi","Hey"]}}},"key":"n2","values":{"title":"Hey"}}
```

An import:

- inserts each record (section 5) into the collection of the same name in the database's current schema, checking it like any insert, from its `collection`, `key` and `values`; it ignores a record line's other members, such as `conflicts`. Fields are matched by name, so the schema may differ from the exporting database's as long as each record fits it. A `number` is read as the float its text gives, as written by section 6.3 of storage.md (`1152921504606847000` is 2⁶⁰), and a counter's value is the insert's starting amount. `values` MAY give the primary key, but only with the value of `key`;
- when the database holds a live record with the line's key (a record kept by an open delete conflict is live), does what the app's `onExisting` option says:
  - `fail`, the default: the import fails with `exists`;
  - `skip`: the record is left as it is, and the line is not written. Its values are not checked against the schema; the line must still be a record line of a collection the header lists;
  - `replace`: the record is made to show the values an insert of the line would give it. Fields the line leaves out get their default, or no value; a counter gets the line's amount, and a set exactly the line's values. The import does it with ordinary writes of this device, in its transaction, which sync like any edit and stay in the record's history (section 8). In this order: one update of every value field whose value differs, or that has an open conflict, which the update closes ([merge-rules.md section 7](merge-rules.md#7-resolving-a-conflict)); then, for each counter whose total differs, in the order of the UTF-8 bytes of the fields' dotted paths, a counter addition of the difference (two, the first of the largest amount of its sign, if the difference does not fit 64 bits: this device's total stays within 64 bits throughout); then, for each set in that order, an addition of each value it lacks, then a removal of each value the line does not have, each value its own write, in set order. A record that already shows the line's values, with no field in conflict, gets no write. A delete conflict stays open. Since these are edits, an addition another device makes to a counter or a set at the same time is kept on top of the replaced value once the devices sync.

  A key given twice in one import meets, the second time, the record the first line wrote;
- is all or nothing: if any line fails, nothing is stored. The error's message names the line (`line 7: …`). The rule is that an import writes its records in as many transactions as it needs, each within the size limit of section 6.2, all inside one SQLite transaction that is committed only when every line is in, so that an export of any size can be imported again, given a `maxLineBytes` its longest line fits;
- reads its input a line at a time, so that it holds no more than one line in memory. A line ends with a line feed, or a carriage return and a line feed; the last line may have no end. A line holding only spaces, tabs and carriage returns is blank. The app chooses the longest line an import reads (`maxLineBytes`, from 1 byte to 64 MiB, default 4 MiB, its end not counted). A longer line fails with `invalidValue`, and so does a line with more than one value for each 16 bytes of that limit (262,144 at the default), counting each `[`, `{`, `,` and `:` outside strings, or nested 128 levels deep or more (the line's own object is the first level). A field the schema does not have fails the line before any of its value is converted. These limits bound the memory an import needs for a line. Implementations SHOULD keep it within 20 times `maxLineBytes`, and SHOULD state their own factor: this core's measured worst case, a set of very many short strings, is about 19 times (some 80 MiB at the default, 1.2 GiB at 64 MiB). A record near the size limit of a transaction (section 6.2) may need a higher `maxLineBytes`: bytes are written in base64, a third larger, and control characters as `\u0001` escapes; so may a large field in conflict exported with `conflicts`, or a large record of a local-only collection;
- fails with `invalidValue` if the first line is not a header, the header lists a collection the schema does not have, or a line is not JSON or not a record of a listed collection; with `formatTooNew` if `cairndbExport` is higher than the newest export format the implementation knows; with `exists` as above; and with the other errors of an insert, of an update and of a counter addition (`counterOverflow`). Blank lines after the header are skipped; the header is the first line. An `onExisting` or `maxLineBytes` out of its form or range fails with `invalidValue`.

Imported records are new writes of the importing device, and sync like any others. Implementations SHOULD write exports as streams, so their size is not limited by memory, and MUST read imports as streams. A binding whose input arrives in pieces while the database serves other requests, such as a JavaScript stream, MAY first store the pieces in the database ([storage.md section 4.9](storage.md#49-staged-import-text)) and import them once the last has come, as one import: it is still all or nothing, and for a database in a file memory holds one piece at a time (for a database in memory, the pieces are in memory). The file grows by the input's size while the import runs, and gives the space back as storage.md section 4.9 says. The records show only once the import ends, and other requests wait while that last step runs.

## 13. Logging

Bindings let the app connect a **log callback**. The implementation sends it entries, each with a level (`error`, `warn`, `info` or `debug`), the database name, an event name and a message. The app chooses the most detailed level it wants.

- Log entries MUST NOT hold record data: no values and no keys. Error messages, which can quote both, are left out, and an entry names only the error, unless the app turns record data on for its callback; then entries MAY hold error messages.
- Event names are fixed words that apps can filter on, such as `opened`, `formatUpgraded`, `copied`, `deviceMoved`, `schemaMoved`, `quarantined`, `takenBack`, `committed`, `applied`, `refused`, `writeFailed`, `exported`, `imported`, `importCleanup` and `attachmentCleanup` (at level `warn`), `ownIdReused` (at level `warn`, storage.md section 5.5) and `deleted`. Encrypted databases add `keyFileRepaired`, `keyFileNotRepaired`, `walFrameDropped`, `pageOneHealed`, `creationDiscarded` and `keyFileReplaced` ([encryption.md section 5](encryption.md#5-encryption-at-rest)), each at level `warn`. A database that syncs adds `keyCheckpointFailed` (level `warn`) where its device keys are kept in a write-number record: a device key was replaced or forgotten, but the record's WAL could not be cut at once, so the old value stays in it until the next checkpoint.
- `slowQuery` (level `warn`) names a query that read a whole collection because no index was usable, in development mode ([query.md section 10.3](query.md#103-queries-with-no-usable-index)). An app MAY give its own handler for these warnings instead; without one, they are log entries like the others, and the core itself writes them nowhere else.
