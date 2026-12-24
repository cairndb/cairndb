# Storage

- **Status:** draft (phase 1)
- **Covers:** how one CairnDB database is laid out in one SQLite database: metadata, the schema and its ids, the change log, how values are encoded, record tables, conflicts, counter totals, writing, history, values from newer schemas, migrated writes.
- **Related:** [ADR 0006](../decisions/0006-records-and-queries-foundation.md), [ADR 0009](../decisions/0009-format-1-keeps-the-whole-log.md), [data-model.md](data-model.md), [merge-rules.md](merge-rules.md), [query.md](query.md), [migrations.md](migrations.md).

The key words MUST, MUST NOT, SHOULD, SHOULD NOT and MAY are used as described in [RFC 2119](https://www.rfc-editor.org/rfc/rfc2119).

## 1. Overview

Each CairnDB database is one SQLite database. It holds three parts:

1. **Metadata and schema** (section 4): the device id, the clock, the schema versions, and the ids given to collections and fields.
2. **The change log** (section 5): every write this device made or received, with what it saw. The log is the source of truth. Sync sends it, and merging, conflicts and history are computed from it. In formats 1 and 2 nothing is ever removed from the log (section 12).
3. **Derived tables** (sections 7, 8 and 13): one record table per collection with the value each field shows now, the open conflicts, counter totals, and the shapes of writes translated by migrations. Queries read these.

While a staged import runs, the file also holds its waiting text (section 4.9), which is none of these parts.

The derived tables are a function of the log: two devices that hold the same writes, run the same chain of schema versions (section 4.3) and have the same custom rules and migration functions registered MUST hold the same derived tables, whatever order the writes arrived in. An implementation MUST be able to rebuild them from the log and the schema chain, and a rebuild MUST give the tables it already holds. This is the main test of an implementation of this document. The columns and rows of removed fields and the tables of removed collections are no longer derived tables (section 10): a rebuild leaves them out.

Only the core writes to the database ([ADR 0006](../decisions/0006-records-and-queries-foundation.md)). Apps read and write through the API, never with their own SQL.

## 2. Terms

- **Transaction:** one app transaction. It holds one or more writes, is stored in one SQLite transaction, and is sent to other devices as one unit. A device applies another device's transaction whole or not at all.
- **Write:** one operation by the app: an insert, an update, a delete, a conflict resolution, a delete-conflict resolution, a counter addition, or a set addition or removal ([data-model.md section 1](data-model.md#1-terms)). Each write has a write id: the device id and the device's write number ([merge-rules.md section 3.1](merge-rules.md#31-write-ids)).
- **Change:** what one write does to one field. An update of three fields is one write with three changes.
- **Collection id, field id:** whole numbers that name a collection or a field in the log and in table and column names (section 4.3). Apps never see them.
- **Current life of a record:** the record's writes that no insert of the record saw, other than the insert itself. An insert after a delete starts a new life ([merge-rules.md section 9](merge-rules.md#9-inserts)). Two concurrent inserts are both in the current life.

## 3. The SQLite database

- Every table this document defines has a name starting with `cairn_`. Implementations MUST NOT create other tables with that prefix, and apps MUST NOT create tables in the database.
- Tables are created as SQLite `STRICT` tables, so a column holds only its declared type.
- Text columns use SQLite's default `BINARY` collation. It compares UTF-8 bytes, which is the code-point order of [query.md section 4.1](query.md#41-strings).
- Implementations SHOULD use the write-ahead log journal mode (`PRAGMA journal_mode = WAL`), so that queries can read while a write runs.
- A new file is made with `PRAGMA auto_vacuum = INCREMENTAL`, so that the pages compaction frees (section 5.8) go back to the file system: the file shrinks at the next checkpoint. A file made without it reuses those pages for later writes and keeps its size. It changes nothing a device reads.
- How durable a commit is, when the write-ahead log is copied back into the file, the page cache's size and the page size of a new file are the app's options (`durability`, `checkpoint`, `cacheSize`, `pageSize`), with SQLite's defaults: `synchronous = FULL`, a checkpoint every 1000 pages with no size limit, a cache of 2000 KiB and pages of 4096 bytes. None of them changes what the file holds, so devices and later versions read a file whatever they were. With `durability` `normal` (`synchronous = NORMAL`, in WAL mode only) a commit may be lost in a power cut or a crash of the operating system, never half kept; section 4.5 says why that is safe and what it forbids.
- **File permissions.** Where the file system has owner, group and other permissions (Linux, macOS), a platform SHOULD keep a database's files for their owner only, because they hold the records, and in a database that syncs the record outside the file may hold the device's keys unsealed: it makes a missing database file empty with mode `0600` before SQLite opens it (SQLite gives the write-ahead log and shared memory it makes the same mode), makes every other file it writes (the key file, the lock file, the record outside the file, a copy that turns encryption on or off) `0600` and its own folders `0700`, and at each open, once the file is known to be CairnDB's, takes the group's and others' permissions away from the database file and the files beside it, keeping the owner's. It changes only regular files, and its own folders: a symbolic link is not followed, and the folder that holds the database is left as the app made it. An open refused before SQLite opens the file makes no file. A mode that cannot be changed, for any reason (a file system that refuses, a file owned by another user), is left as it is. It is a floor, not an option: an app that wants others to read the files has them read an export or a backup instead.
- The storage format has a version, kept in `cairn_meta` as `format`. This document describes format 2. A core MUST refuse with `formatTooNew` to open a database whose format is higher than the newest it knows, and MUST upgrade a database in an older format it knows, in one transaction, as section 4.6 says.

## 4. Metadata and schema

```sql
CREATE TABLE cairn_meta (
  name  TEXT PRIMARY KEY,
  value ANY
) STRICT, WITHOUT ROWID;

CREATE TABLE cairn_devices (
  dev  INTEGER PRIMARY KEY,   -- local number for the device, never sent
  id   BLOB NOT NULL UNIQUE,  -- the 16-byte device id
  held INTEGER NOT NULL,      -- highest write number held from this device
  refused INTEGER NOT NULL DEFAULT 0,  -- 1 once a transaction of this id was refused with writeIdReused
  local INTEGER NOT NULL DEFAULT 0,    -- 1 for the local id of local-only collections (section 4.7)
  own  INTEGER NOT NULL DEFAULT 0      -- 1 for each id this device writes or wrote under (section 15.1)
) STRICT;

CREATE TABLE cairn_schemas (
  version INTEGER PRIMARY KEY,
  schema  TEXT NOT NULL,      -- the version's resolved form, canonical JSON (section 4.3)
  hash    BLOB NOT NULL       -- the version's chained schema hash (section 4.3)
) STRICT;

CREATE TABLE cairn_collections (
  collection INTEGER PRIMARY KEY,  -- collection id
  name       TEXT NOT NULL,
  added      INTEGER NOT NULL,     -- schema version that added it
  removed    INTEGER               -- schema version that removed it, or NULL
) STRICT;

CREATE TABLE cairn_fields (
  collection INTEGER NOT NULL,
  field      INTEGER NOT NULL,     -- field id
  path       TEXT NOT NULL,        -- path in the newest version that has the field
  type       TEXT NOT NULL,        -- type name from data-model.md section 6.2
  added      INTEGER NOT NULL,
  removed    INTEGER,
  PRIMARY KEY (collection, field)
) STRICT, WITHOUT ROWID;

CREATE TABLE cairn_rules (
  rule INTEGER PRIMARY KEY,   -- 1 keepBoth, 2 lastWins, 3 and up: custom rules
  name TEXT NOT NULL UNIQUE   -- "keepBoth", "lastWins" or "custom:<name>"
) STRICT;
```

### 4.1 Metadata

`cairn_meta` holds one row per item:

| `name` | `value` |
|---|---|
| `format` | The storage format, `2` (section 4.6). |
| `database` | The database name ([data-model.md section 2](data-model.md#2-database)), recorded when the database is created. A later opening does not compare it with the name the app gives. |
| `device` | The `dev` number of this device in `cairn_devices`. |
| `clockWall`, `clockCount` | The device's last clock reading (*l*, *c*) ([merge-rules.md section 3.2](merge-rules.md#32-hybrid-logical-clock)). |
| `schemaVersion` | The schema version the device runs now. |
| `functionsBuild` | The functions build the app gave when it last opened the database ([migrations.md section 4.4](migrations.md#44-when-a-function-fails)). |
| `migrating`, `migratingHash`, `migratingBuild` | While a move to a version with migration steps is under way: that version, its chained schema hash (section 4.3) and the functions build. Absent otherwise (section 10). |
| `logMoves` | How many times quarantine or a take-back moved transactions out of the log or back in (section 5.7), or a start from a snapshot made them again (section 5.9). Absent until the first. |
| `cutoffs` | With sync: the cut-off of each removed device id sync gave last, as the deterministic CBOR of a map from device id (16-byte byte string) to the last write number it accepts (section 5.7). Absent when none. |
| `lateFrontiers` | With sync: the frontiers sync gave last that make transactions late, as the deterministic CBOR of an array of such maps, sorted, none twice (section 5.7). Absent when none. |
| `compacted` | With sync: for each device id, the highest limit a compaction that removed anything used, as the deterministic CBOR of a map from device id to write number (section 5.8). Absent until the first removal. |
| `compactCursor` | With sync: the local transaction number a compaction that stopped at its bound looked at last (section 5.8), as an integer. Absent when the last compaction looked at every transaction. A value that does not read is taken as absent. |
| `pinned` | With sync: for each device id, the lowest `first` of its transactions that the last change of the cut-offs or late frontiers left in the log, pinned (section 5.8), as the deterministic CBOR of a map from device id to write number. Absent when none is. |

The device's own write counter is its `held` value in `cairn_devices`: its last write number.

### 4.2 Devices

`cairn_devices` gives each device a small local number, `dev`, used in every other table in place of the 16-byte id. These numbers differ from device to device and MUST NOT be sent. A row is added the first time a device id appears, in a transaction or in a version vector. This device's own row is added when the database is created, with `held` 0, and so is the row of its local id, with `local` 1 (section 4.7).

`held` is the highest write number held from that device. A device always holds a contiguous run of each device's writes, from write 1 to `held` (section 5.5). So the `held` column, read across all rows but the local id's, is the device's **version vector**: what it has seen.

### 4.3 Schema versions and ids

The app gives the core **every schema version it has had**, oldest first, each a complete schema in the form of [data-model.md](data-model.md). The list MUST start at version 1 and hold every version up to the newest, with no gap: 1, 2, 3 and so on. A list that does not MUST be rejected with `invalidSchema`.

The core walks the list in order and gives out ids. The steps depend only on the list, so every device that has the same list gives out the same ids, even a device that moves from version 1 straight to version 5.

**Collection ids** start at 1. In each version, the collections whose names were not in the version before get the next unused ids, in order of name by code point. A collection removed and later added again with the same name gets a new id; the old records stay under the old id.

**Renames.** A field renamed in version *v* is marked `renamedFrom` in version *v*. `renamedFrom` holds the field's **name** in version *v* − 1, not a path: a rename keeps the field in the same object of the same collection, and a field cannot move to another object. A field's **old path** is the old path of the object it is in (or nothing, at the top), followed by its `renamedFrom` if it has one, otherwise by its own name. So a field inside a renamed object is found under the object's old path. A version MUST be rejected with `invalidSchema` if a `renamedFrom` names no field of version *v* − 1 in that object, or if two fields in one object name the same field.

**Field ids** are numbered per collection, from 1. In the version that adds a collection, every field path of the collection gets an id, in order of path by code point. This includes the primary key and `object` fields. In each later version, a field keeps the id of the field at its old path in the version before, with two exceptions, so that `renamedFrom` always comes first:

- a field without `renamedFrom` does not take the old path that a `renamedFrom` in the same object names. A new field that takes the old name of a renamed field is a new field;
- a field inside an object that got a new id is new too.

Every other field path gets the next unused id of its collection, in order of path by code point. Ids of removed fields are never given out again.

**Schema hash.** Each version *v* has a hash that covers it and every version before it. Ids depend on the whole list, so two devices with equal hashes for a version also give out equal ids:

- *hash*₁ = SHA-256(*canonical*₁);
- *hash*ᵥ = SHA-256(*hash*ᵥ₋₁ ‖ *canonical*ᵥ), where ‖ joins the 32 bytes of the previous hash and the bytes of *canonical*ᵥ.

*canonical*ᵥ is version *v*'s **resolved form**, written as canonical JSON (section 6.3) and encoded as UTF-8. The resolved form states each setting as it takes effect, so two schemas that mean the same have the same form however they are written. It is a JSON object with exactly these keys:

- `version`: the version number.
- `collections`: an object from collection name to an object with exactly these keys:
  - `primaryKey`: the name of the primary key field;
  - `onDelete`: the delete rule, `"keepBoth"` when not set;
  - `local`: only when the collection is local-only ([data-model.md section 3.1](data-model.md#31-local-only-collections)), `true`;
  - `attachments`: only when the collection turns attachments on ([data-model.md section 4.1](data-model.md#41-attachments)), `{"conflicts":<rule>,"maxSize":<bytes>}`, with the effective rule and size after defaults;
  - `history`: the history setting, `{"days":90}` when not set;
  - `indexes`: the declared indexes, each a list of field paths in its declared order, the list sorted by the canonical JSON of each index; `[]` when there are none;
  - `fields`: an object from field path to an object. There is one entry for every path of the collection, nested fields and `object` fields included, as for field ids above. Each entry has:
    - `type`, always. The primary key field and `object` fields have nothing else but `renamedFrom` (below). Every other field also has `rule` and `required`, and some have `scale`, `items` or `default`.
    - `rule`: the field's effective rule after inheritance ([merge-rules.md section 2](merge-rules.md#2-choosing-a-fields-rule)). An explicit rule equal to the one it would inherit, or to the fixed rule of a `counter` or `text` field, gives the same form as leaving it out.
    - `required`: `true` or `false`.
    - `scale`: `counter` fields only, `0` when not set.
    - `items`: `array` fields only.
    - `default`: only when the field has one, in the field's typed canonical form: canonical JSON as in section 6.3, with a scaled counter as its stored whole number (`"12.50"` with scale 2 is `1250`), `bytes` as base64, `integer` and `date` values as exact decimals, and a set's values in set order without repeats.
    - `renamedFrom`: only when the field has it in this version, as written (a name in version *v* − 1). It is part of the form because it decides field ids: a version that renames a field and one that removes it and adds a new one can be otherwise equal, yet give different ids, so they MUST have different hashes.
  - `migrate`: only when the version has migration steps for the collection ([migrations.md section 3](migrations.md#3-declaring-a-migration)). The steps, each with `from` and `to` sorted by code point, the list sorted by the canonical JSON of each step. Every other part of a step, `value` and `deleteIf` values and `examples` included, is kept as written, in canonical JSON (section 6.3); it is not turned into a field's typed form. Two devices get the same hash when their apps write the same steps, which apps built from one codebase do. It is part of the form because it decides what the device shows.

The database name is not part of the form. Nor is the database's `conflicts`: it takes effect through each field's `rule`.

*canonical*ᵥ, the input of the hash, is the resolved form without each collection's `history` and `indexes`, and without `maxSize` in `attachments`, which limits only the device's own writes. Both settings act only on the device that has them (history only filters reads, section 12; indexes change no data, [query.md section 10.1](query.md#101-declaring-indexes)), so two builds whose versions differ only in them MUST get the same hash. `cairn_schemas` still stores them as part of the resolved form.

`cairn_schemas` holds each version's resolved form and its chained hash. `cairn_collections` and `cairn_fields` hold the ids and what each one names. Wherever this document compares schema hashes (sections 4.4, 5.5 and 10), it compares these chained hashes.

### 4.4 Opening a database

When the app opens a database with its list of schema versions:

1. If the list does not start at 1 or has a gap, opening MUST fail with `invalidSchema` (section 4.3). Versions start at 1 in the database too: if `cairn_schemas` holds one below 1, or `schemaVersion` in `cairn_meta` is not the newest version `cairn_schemas` holds (0 if it holds none), the file is damaged and opening MUST fail with `storage`.
2. If the database holds a version newer than the newest in the list, opening MUST fail with `schemaTooOld`. An app MUST NOT run against data written for a schema it does not know.
3. Each version the database already holds MUST have the same chained hash as the app's version with the same number (section 4.3). If one differs, opening MUST fail with `schemaChangeNotAllowed`: a schema version, once used, never changes, and neither do the versions before it.
4. The versions the database does not hold yet are applied in order, as schema changes (section 10). The device may already hold transactions made under such a version, received from a device that has it (section 11). A transaction whose hash differs from the app's chained hash for its version was made under another schema with the same version number. It is quarantined, with every transaction that depends on it, and opening goes on (section 5.7).
5. If the app gives a functions build other than `functionsBuild`, the core stores it, and computes again, with all their translations, the records with writes listed in `cairn_migration_failures` (section 13, [migrations.md section 4.4](migrations.md#44-when-a-function-fails)). It does the same when the app asks for a retry.

### 4.5 A copied or restored database

A device never uses a write number twice ([merge-rules.md section 3.1](merge-rules.md#31-write-ids)). A database file copied to another machine, or restored from a backup, would break this: the copy, or the restored file, would hand out write numbers that its device id has already used. So the core keeps one record outside the database file, in the platform's local storage: the device id and the highest write number it has used. That storage MUST NOT be copied, backed up or restored together with the database file (for example, storage kept for this device only). Each binding says which storage it uses.

- When the database is created, the core records write number 0. Before each local transaction commits, it records the transaction's `last`.
- On opening, the core reads the record for the database's device id. If there is none, or its write number is higher than this device's `held`, the database was copied or restored. The core MUST then take a new device id (16 new random bytes) before any write: it adds a row to `cairn_devices` with `held` 0, points `device` in `cairn_meta` to it, and records write number 0 for it. The old id's writes stay in the log as another device's writes, and nothing is ever written under the old id again.

A crash between recording and committing leaves the record ahead of the file, so the device takes a new id the next time it opens. That costs one row and is safe.

**Commits a power cut may lose.** With `durability` `normal` (section 3), SQLite does not wait for the disk at each commit, only at each checkpoint, so a power cut may lose every transaction the device committed since the last checkpoint, while the record (synced to the disk before each commit) keeps their numbers. The file is then like a backup made a moment earlier, and opens as one: if a lost transaction was one of the device's own, the device takes a new id and never uses the lost numbers again. Losing only received transactions, or only writes to local-only collections, keeps the id; local-only write numbers are then given again, as after a restore (section 4.7), so a write id an app kept from a lost write may later name another write. Two rules make this safe:

- The platform MUST put the record on the disk before the commit, whatever the `durability`. A record that could be lost with the commit could fall behind the file.
- A database that syncs MUST use `durability` `full`, and sync MUST refuse to start on a database opened with `normal`, with `invalidValue` (the core tells it how the database was opened). What sync keeps in the file and acts on with others would otherwise be lost unnoticed: a transaction received from another device moves no record, yet a report ([sync.md section 8.1](sync.md#81-reports)) may already say this device holds it; and device keys, list entries, epoch keys, grants and sealed batches kept until acknowledged may already have been sent or acted on. Any later relaxation of this rule needs its own review.

**Copies on the same machine.** The record is kept by device id, so two copies of one database file on the same machine share one record. If both are open at the same time, each opened before the other wrote, both pass the check at opening, and both would hand out the same next write numbers. So the check is also made for every local transaction:

- Before the transaction commits, the core updates the record with an atomic compare-and-set: it records the transaction's `last` only if the record still holds the `held` the device had before the transaction. Each binding's platform storage MUST offer this, and the start of a shared record only where there is none (section 15.1). A platform whose record another process can hold MAY let the app limit how long it waits for it (`lockWait`, no limit by default); past the limit the write fails with `databaseLocked` and nothing of it is kept.
- If the record holds anything else, another copy has used write numbers of this device id. The core MUST NOT commit the transaction under that id. It takes a new device id, as above, and does steps 2 and 3 of section 9.1 again under the new id: the writes get write numbers from 1, and the transaction's `saw` gains the old id with the `held` the device had under it, so the writes still show that they saw this device's earlier writes. Then it computes the digest (section 5.6) and records the transaction's `last` for the new id, all before the transaction commits.

So two copies on one machine never commit writes under the same write ids; the second to commit moves to a new id.

In a database that syncs, the record holds the write number plus the batch numbers claimed under the id (section 15.1, "The record outside the file"), and each comparison above is made with that sum. The old id's writes the file holds when it moves are shared with the id's other holder, or, after a restore, may be held by no other device: what a write under the new id saw of the old id is then capped at the last write of a batch the file holds for it (its own batches, and those it took in), so that no device waits for a write that may never be sent. The records such a write touches are computed again from the log, as other devices compute them. A database that does not sync caps nothing.

**A backup beside the log of a crash.** A crash leaves the write-ahead log beside the database file, and SQLite reads whatever file is at the path through it. If a backup was put in the file's place and the log left, the two do not belong together, and the database is damaged. So before it reads anything else or writes, a core that opens a file through SQLite's write-ahead log MUST fail with `storage` when the database counts a page (up to the page count in its header, read through the log, and other than the page SQLite never uses) that is past the end of the file and in no frame of the log with the log's current salts. It MUST leave the files as they are: it copies nothing from the log and deletes nothing. The same check comes before a change of encryption copies the log into the file ([encryption.md section 5.8](encryption.md#58-turning-encryption-on-or-off-and-changing-the-file-key)). Deleting such a database is still allowed. The same sign shows a file that was cut short, whose log may hold the only copy of the latest changes, so the error MUST NOT advise moving the log away except after putting a backup in place.

- No stop leaves a healthy database like this. SQLite writes every page it adds to a database to the log, and starts the log again only once every page in it is in the file, and on the disk. A failure to read the file or the log is reported as that failure.
- It does not notice every such backup. Nothing is missing when the log alone holds all the changes since the backup: the database then opens as it was at the crash, whole. But a log can also lack changes that added no page, or not hold page 1, where the page count is: such a database opens with wrong or damaged data. So whoever restores a backup still has to move the log away first.

**In a database that syncs** (phase 2), a new device id alone is not enough: other devices know a device by its keys, and two copies under one set of keys would mix their reports and could seal two batches under one number. A copy, or a device whose write ids another device refuses, makes new device keys and adds itself to the device list, and its new device id is the one derived from its new keys ([sync.md section 7.9](sync.md#79-a-copied-or-restored-database)). Likewise, a device added to a database that syncs takes the device id derived from its keys ([sync.md section 6.1](sync.md#61-entries)), not a random one.

### 4.6 Storage format upgrades

The format number changes only when the layout this document describes changes in a way an older core would misread. A core knows every format from 1 up to the newest it writes. When it opens a database:

1. If `format` is higher than the newest it knows, opening MUST fail with `formatTooNew`, and nothing in the file changes.
2. If `format` is lower, the core MUST upgrade the database to its newest format before the steps of section 4.4: in one SQLite transaction, one format at a time (from 1 to 2, then from 2 to 3, and so on), setting `format` last. If a step fails, the transaction is rolled back, the database keeps its old format, and opening fails with the step's error.

An upgrade is one way: an upgraded database refuses older cores with `formatTooNew`. An upgrade changes how the device stores what it holds, never the log's content: transactions keep their canonical encoding and digest (section 5.6), the derived tables keep their values, and other devices see no difference.

| Format | Changes from the format before |
|---|---|
| 1 | The first format. |
| 2 | Adds the `local` column of `cairn_devices` and the row of the local id (section 4.7), the tables of migrated writes (section 13), role 4 of `cairn_conflicts` (section 8), and the index `cairn_writes_deletes` (section 5). Rows of `cairn_conflicts` are kept. Files made before the first release may lack that index, or have an index `cairn_writes_txn` of the writes by `txn`: a core MUST create the first when it opens a file without it, and drops the second, which nothing reads. |
| 2 (with attachments) | Adds the tables of section 15.2, created empty when a core that has them opens a format 2 file without them (a file whose `cairn_attachment_changes` or `cairn_attachments` lacks the `address` column gains it, filled from each row's attachment, then the two address indexes; a file whose `cairn_unused` lacks the `asked` column gains it, empty), and the eighth part of a write, without a new format number, for the reason given in the next row. The same holds on the wire: no core that syncs may be released without the eighth part's parser, so no released device refuses a write that has one. |
| 2 (with sync) | Compaction (section 5.8) removes writes and changes and adds the `compacted` row, without a new format number: no core that writes format 2 has been released, so no older core can open a compacted file. For the same reason, sync's tables (section 15.1) and the `own` column of `cairn_devices` come without a new number: a core that syncs creates the tables if they are missing when it creates or opens a database, and adds `own` with the current device id marked. A format change after the first release that writes format 2 gets a new number. |

### 4.7 Local-only collections

Writes to a local-only collection ([data-model.md section 3.1](data-model.md#31-local-only-collections)) are stored like any others, in the log and the derived tables, but under the database's **local id**: a second device id of 16 random bytes, chosen when the database is created or upgraded to format 2. Its row in `cairn_devices` has `local` 1, and it numbers its writes from 1, apart from the device's own id.

- An app transaction that writes to local-only collections and to others is stored as two transactions in the log, one under each id, in one SQLite transaction (section 9.1): both are stored, or neither. A transaction under the local id saw nothing (`saw` is the empty map): it depends on no other device's writes, and its own earlier writes it saw as any device does (section 5.4).
- Transactions under the local id MUST NOT be sent to other devices. The local id is never part of the version vector the device sends, nor of any `saw`, and its write numbers are not recorded in the platform's storage (section 4.5): no other device can ever hold them.
- A received transaction with a write to a collection that the device's schema marks local-only is refused with `invalidValue` (section 5.5). A device with the same schema never sends one.
- A received transaction made under this device's local id is refused with `writeIdReused`, and one whose `saw` names the local id with `invalidEncoding` (section 5.5). The app can see the local id in history, so a faulty device could send one.
- A copied or restored database keeps its local id. Its writes never leave the device, so another copy's writes under the same id can never meet them.

### 4.8 A full storage

When the device's storage is full (SQLite reports `SQLITE_FULL`, for example because the disk or the web browser's quota for the site is used up), the operation that needed the space fails with `storageFull`:

- The whole SQLite transaction is rolled back, as when a check fails (section 9.1): nothing of it is stored, live queries are not told, and the device's `held` and clock stay as they were. A received transaction that fails so is not taken in, and is not refused: the sender sends it again later. When several received transactions share one SQLite transaction (section 9.2), only the failing one's savepoint may be rolled back.
- If the core had already recorded the transaction's `last` in the platform's storage (section 4.5), it puts back the number it replaced, with the same compare-and-set, so the next transaction need not take a new device id. If that fails too, the next opening takes a new id, which is safe.
- The database stays open and usable: reads work, and writes work again once there is space.

### 4.9 Staged import text

An import whose input arrives in pieces while the database serves other requests ([data-model.md section 12](data-model.md#12-export-and-import)) MAY keep the pieces in this table until the last has come:

```sql
CREATE TABLE cairn_import (
  piece  INTEGER PRIMARY KEY,  -- the pieces of all imports under way, in the order they came
  import INTEGER NOT NULL,     -- the import the piece belongs to
  text   BLOB NOT NULL         -- the piece: UTF-8 bytes, split anywhere
) STRICT;
```

- It exists only while an import is staged. A core creates it at the first staged import, reads an import's pieces in `piece` order when the import ends, deletes them whether the import succeeds or fails, and drops the table when no staged import is left. Imports are numbered by the core that runs them; the numbers mean nothing to another opening of the file.
- It is not part of the database's content: not metadata, log or derived table. A rebuild, compaction, a snapshot (section 5.9), an export and sync never read it.
- Text left by a database that was not closed belongs to no import: a core MUST NOT read it as an import's, SHOULD drop the table when it opens a database and when it closes one, and drops it at the latest when its next staged import ends. A drop that fails on open, on a full disk say, does not stop the open. A file made with incremental vacuum (section 3) gives the freed pages back to the file system, as compaction does.
- Dropping the table is not erasure. The staged text, a skipped line's or a failed import's too, can stay in the file's free pages and in the write-ahead log until SQLite writes over them; in a file made without incremental vacuum the free pages stay in the file for later writes. An app that imports data it must not leave behind uses encryption at rest ([encryption.md](encryption.md)), which encrypts these pages too.
- The storage format does not change: a file holds the table only while an import is staged, and an older core that finds it opens the file as usual and never reads it.

## 5. The change log

```sql
CREATE TABLE cairn_transactions (
  txn    INTEGER PRIMARY KEY,  -- local number
  dev    INTEGER NOT NULL,     -- the device that made it
  first  INTEGER NOT NULL,     -- write number of its first write
  last   INTEGER NOT NULL,     -- write number of its last write
  saw    BLOB NOT NULL,        -- what it saw: version vector, CBOR (section 5.4)
  schema INTEGER NOT NULL,     -- schema version it was made under
  hash   BLOB NOT NULL,        -- that version's chained schema hash (section 4.3)
  digest BLOB NOT NULL,        -- SHA-256 of its canonical encoding (section 5.6)
  UNIQUE (dev, first)
) STRICT;

CREATE TABLE cairn_writes (
  dev        INTEGER NOT NULL,
  number     INTEGER NOT NULL,  -- write number
  txn        INTEGER NOT NULL,
  wall       INTEGER NOT NULL,  -- clock reading
  count      INTEGER NOT NULL,
  kind       INTEGER NOT NULL,
  collection INTEGER NOT NULL,  -- collection id
  key        TEXT NOT NULL,     -- primary key of the record
  onDelete   INTEGER NOT NULL,  -- the collection's delete rule in the write's schema (section 5.2)
  PRIMARY KEY (dev, number)
) STRICT, WITHOUT ROWID;

CREATE INDEX cairn_writes_record ON cairn_writes (collection, key);
CREATE INDEX cairn_writes_deletes ON cairn_writes (collection, key) WHERE kind = 3;  -- a record's deletes

CREATE TABLE cairn_changes (
  dev    INTEGER NOT NULL,
  number INTEGER NOT NULL,
  field  INTEGER NOT NULL,      -- field id
  op     INTEGER NOT NULL,
  rule   INTEGER,               -- the field's rule, from cairn_rules (section 5.3)
  value  BLOB NOT NULL,         -- deterministic CBOR (section 6.1)
  PRIMARY KEY (dev, number, field)
) STRICT, WITHOUT ROWID;
```

### 5.1 Transactions

A transaction's writes have consecutive write numbers, `first` to `last`. So its writes are found by the primary key of `cairn_writes`, and need no index of their own. They share:

- the device that made them;
- what they saw (section 5.4);
- the schema version they were made under, and that version's chained hash (section 4.3). The hash lets a receiving device check that it means the same schema chain by that number (section 5.5).

These are stored once, in `cairn_transactions`, not on every write, with the transaction's digest (section 5.6).

### 5.2 Writes

Each write has its own write number and its own clock reading. A device takes a new clock reading for each write, as [merge-rules.md section 3.2](merge-rules.md#32-hybrid-logical-clock) says, so the writes of one transaction have increasing readings.

`kind` is one of:

| `kind` | Write | History kind ([data-model.md section 8.1](data-model.md#81-what-is-kept)) |
|---|---|---|
| 1 | insert | `insert` |
| 2 | update, counter addition, set addition or removal, attachment put or removal (section 15.2) | `update` |
| 3 | delete, or `resolveDelete(false)` | `delete` |
| 4 | `resolve` | `resolve` |
| 5 | `resolveDelete(true)` | `keep` |

A write names one record: its collection id and primary key.

`onDelete` records the delete rule that the write's schema version gives the collection: 1 `keepBoth`, 2 `editWins`, 3 `deleteWins`. Every write records it, because any write can compete with a delete (section 9.3). A device then chooses the delete rule from the writes alone, also for writes made under a schema version it does not hold. It costs about one byte per write; a column on the transaction would need one value per collection the transaction touches.

### 5.3 Changes

Each change names a field by id and holds one operation:

| `op` | Operation | `value` |
|---|---|---|
| 1 | set the field's value | the new value, or CBOR `null` to unset |
| 2 | add to a counter | the amount, in units of the counter's scale |
| 3 | add a value to a set | the value |
| 4 | remove a value from a set | the value |

Attachment puts and removals are not changes of a field; they are kept beside them (phase 2, section 15.2). Operations for `text` fields will be added with the text algorithm ([merge-rules.md section 5.5](merge-rules.md#55-text)).

A write has at most one change per field. Which changes each kind of write has:

- **Insert:** a change for every field its schema knows, except the primary key and `object` fields. Value fields get op 1, with `null` for a field left unset. Counters get op 2 with the starting amount, left out when it is 0. Sets get one op 1 change whose value is the CBOR array of the starting values, in set order ([data-model.md section 6.4](data-model.md#64-arrays)) with no value twice, left out when empty; it counts as one addition of each value.
- **Update:** op 1 for each field given. An update that gives a counter or set field MUST fail with `invalidValue`: a counter changes only by counter additions, a set only by set additions and removals.
- **Resolve:** op 1 for the resolved field.
- **Counter addition:** op 2. **Set addition or removal:** op 3 or op 4.
- **Delete** and **keep:** no changes.

`rule` records the merge rule the write's schema gave the field. It is set on op 1 changes to fields whose rule is `keepBoth`, `lastWins` or a custom rule, and is `NULL` on every other change: ops 2 to 4, and the op 1 change that holds a set's starting values in an insert. Counters and sets need no rule on their changes, because a field cannot change to or from those rules ([data-model.md section 9.1](data-model.md#91-allowed-changes)). A device can then apply [data-model.md section 9.2](data-model.md#92-changing-a-merge-rule) to writes made under a schema version it does not have. The stored rule wins: a device MUST merge a change by its `rule`, even when it holds the change's schema version and that version gives the field another rule. `cairn_rules` numbers 1 and 2 are fixed; custom rules get local numbers from 3 up, which MUST NOT be sent: other devices get the name.

### 5.4 What a write saw

A transaction stores one **version vector**: for every other device, the highest write number of it that this device held when the transaction began. A device that held nothing of a device is left out. The transaction's own device is never in it.

Write *n* of device *D*, in a transaction with vector *V*, saw:

- every write of *D* numbered below *n*, including the earlier writes of the same transaction; and
- every write *m* of each other device *E* with *m* ≤ *V*[*E*].

Nothing arrives while a transaction runs, so one vector is exact for all its writes. This is the exact tracking [merge-rules.md section 4](merge-rules.md#4-what-at-the-same-time-means) requires. "Saw passes on" holds for the writes of honest devices, since a device holds everything each write it holds saw (section 5.5); it is not checked for received ones.

`saw` is stored as a deterministic CBOR map (section 6.1) from device id (a 16-byte byte string) to write number (an unsigned integer), keys in order of their bytes. It uses device ids, not local `dev` numbers, so it is sent as stored.

### 5.5 Taking in a transaction from another device

A device applies another device's transaction only if it does not hold it yet and holds everything it saw:

- **Held already.** If the transaction's `first` is at most the device's `held` for the sending device, it holds those write numbers already. If it holds a transaction with the same device and `first`, and with the same `last` and digest (section 5.6), the arriving one is that transaction sent again, and it is ignored. Otherwise the device MUST refuse it with `writeIdReused` and report it to the app: two different transactions use the same write ids, as happens when a database was copied or restored without taking a new device id (section 4.5). It then sets `refused` on that device's row and MUST refuse every later transaction of that device id with `writeIdReused` too: its later writes may have seen the other copy of those write numbers, so taking them in could make devices disagree without notice. With sync (phase 2), the device lists that device id in its reports (`refused`), which tells the device that made them to make new keys and take a new id ([sync.md sections 8.1 and 7.9](sync.md#81-reports)).
- **This device's own id.** If the transaction was made under this device's own id and the device does not hold it, or under its local id (section 4.7), the device MUST refuse it with `writeIdReused` and report it to the app. A transaction whose `saw` names the local id MUST be refused with `invalidEncoding`. Only a copy of this database can have made it (section 4.5). In this case, and in the one above for its own id, the device does not set `refused` on its own row: its own writes stay its own.
- **Gap.** If its `first` is not `held` + 1, it is not applied yet.
- **Quarantined under the same write ids.** If its `first` is `held` + 1 and the device holds in `cairn_quarantine` a transaction of the same device and `first` with another digest, the device MUST refuse it with `writeIdReused` and set `refused`, as for a transaction held already: the two use the same write ids. A transaction that sync sets aside before the core takes it in (one a cut-off or a late frontier excludes, section 5.7) is checked the same way and never kept when it fails: one whose `first` is at most `held` and that is not held already (the same `last` and digest, as above), one that uses the write ids of a different quarantined one, and one under this device's own or local id. Moving a transaction out of the log never replaces a different quarantined one either: the quarantined one stays, as the evidence, the device's row gets `refused` (not this device's own), and the one moved out leaves the log all the same, so the rule that excludes it applies. Its body is discarded, not kept: the device is now `refused`, so neither body is ever taken in again, and the quarantined one is enough evidence of the reused ids. When the device is this one (only a copy of this database can have made the quarantined one), the core logs `ownIdReused` (level `warn`), since its own transaction is the one dropped.
- **Waiting.** If, for some device in `saw`, this device's `held` is lower than the vector's number, it is not applied yet.
- **Excluded.** With sync, if the cut-offs or late frontiers the device keeps exclude it (section 5.7), it is not applied yet. The device reports it as excluded, apart from those held back by a gap or by waiting: sending it again is of no use until those rules change.

A transaction held back by a gap, by waiting or as excluded is **not stored**: the device drops it, and the sender sends it again later. So the log never holds a transaction that the derived tables leave out, every device holds a contiguous run of each device's writes, and it holds what each of those writes saw. How devices find and send missing transactions is in [sync.md sections 7.4 to 7.6](sync.md#74-learning-what-is-new).

A transaction that passes these tests is still **refused**, and nothing of it is stored, if one of these checks fails. A device MUST make all of them. Check 1 comes first, on every transaction that arrives: one that fails it is refused at once, before the tests above, even if it would also be held back or held already, since its parts cannot be read.

1. **Encoding** (`invalidEncoding`): the transaction is one data item of well-formed CBOR in the deterministic encoding of section 6.1, with nothing after it, and every text string in it is valid UTF-8. No item in it is nested more than 64 levels inside the transaction's array (the array is level 0 and a change's value level 5), so that decoding needs a bounded depth. It has the shape of section 5.6: a device id of 16 bytes; `first` from 1, with the write number of its last write at most 2⁶³ − 1; `schema` from 1 to 2³² − 1; a hash of 32 bytes; at least one write; each write an array of seven parts (eight with attachment changes, section 15.2) whose key is a text string, and each change an array of four parts whose rule is a text string or `null`; a write's changes in increasing order of field id, so at most one per field; collection and field ids from 1 to 2⁶³ − 1, since ids start at 1 (section 4.3) and a smaller one names nothing any version has; and every other number in a write or a change (the clock's *wall* and *count*, kind, `onDelete` and op) a whole number from −2⁶³ to 2⁶³ − 1. `saw` is a map from 16-byte byte strings to whole numbers from 1 to 2⁶³ − 1, with no key twice, and without the sending device's own id. Its canonical encoding is at most 4 MiB (4,194,304 bytes), the largest transaction there may be ([sync.md section 14](sync.md#14-limits)); a larger one is refused before it is decoded. A device refuses, with `invalidValue`, an app transaction whose encoding would be larger than 4 MiB less 64 bytes (4,194,240 bytes), so that every transaction it writes can be taken in: the 64 bytes leave room for the `saw` entry a move to a new device id adds (section 4.5), at most 28 bytes.
2. **Schema** (`schemaMismatch`): if the device holds the transaction's schema version, the transaction's hash equals the device's chained hash for that version (section 4.3). Otherwise the two devices run different schemas under the same version number.
3. **Values** (`invalidValue`): each write's `kind` and `onDelete` are numbers from section 5.2, and its key is a valid primary key ([data-model.md section 5](data-model.md#5-primary-keys)). The transaction's writes are only to collections, and its changes only to fields, that its own schema version (`schema`) has, and to no collection that version marks local-only (section 4.7); below it says what a device that does not hold that version yet checks. For each change:
   - the op fits the field: op 2 only on `counter` fields; op 3 and 4 only on sets; op 1 on a set only in an insert; op 1 never on a `counter` field;
   - `rule` is set exactly where section 5.3 says, and is not `counter`, `set` or `text`;
   - the value fits the field's type and range ([data-model.md section 6.2](data-model.md#62-types)): for example, a `number` is a float (never NaN or infinite, which check 1 refuses), an `integer` and a counter amount fit 64 bits, a string has no U+0000 and is at most 1 MiB, and `null` appears only as an op 1 value of a field that is neither a counter nor a set;
   - a set's starting values (op 1 in an insert) are not empty, and are in set order with no value twice (section 5.3);
   - `null` is accepted as an op 1 value even for a field the device's schema makes `required`: a later version may have made the field optional ([data-model.md section 9.4](data-model.md#94-devices-on-different-versions)).

   Each write, whatever its fields, MUST also have changes that fit its kind (section 5.3) and a clock reading in range:
   - an insert (kind 1) has only op 1 and op 2 changes;
   - an update (kind 2) has at least one change or attachment change (section 15.2), each change of op 1 to 4;
   - a resolve (kind 4) has exactly one change, of op 1, or exactly one attachment change and no change;
   - a delete or keep (kinds 3 and 5) has no changes;
   - its clock reading is in range: *wall* from 0 to 2⁶³ − 1 and *count* from 0 to 2³² − 1. (A part that is not a whole number from −2⁶³ to 2⁶³ − 1 at all fails check 1, `invalidEncoding`.) ([merge-rules.md section 3.2](merge-rules.md#32-hybrid-logical-clock));
   - its *wall* is at most the ceiling, 2⁶², or at most *f* + 1, where *f* is the largest *wall* of the writes it follows: every write of each device in `saw` up to the number `saw` gives it (section 5.4; all of them, not only the last, and none after it); the sending device's earlier writes; and the earlier writes of the same transaction. The receiving device's own clock plays no part, so every device decides the same ([merge-rules.md section 3.2](merge-rules.md#32-hybrid-logical-clock)).

Attachment changes (phase 2) get the checks of section 15.2 as parts of checks 1 and 3.

**The version a transaction states.** Check 3 uses the definitions of the transaction's own version, not of the one the device runs. So devices at different versions refuse the same transactions:

- a transaction that writes to a field or a collection its version does not have is refused, whether a later version adds it or an earlier one had it. No honest device makes one: a device writes only what its own version has, and states that version. If it were taken in, two devices could show different data for the same writes: a move computes again only the records that can change by the versions their writes state (section 10, step 8);
- a wrong change to a field that a later version removed is refused by a device at that later version too. If it took it in, the migration step that reads the field would be given a value no app wrote;
- a device's list of schema versions starts at 1 and has no gap, so one that never ran an older version, or that joined from a snapshot, checks with that version's definitions all the same.

**A version the device does not hold yet.** A device takes in a transaction made under a newer version than its own, and checks what it can. Check 1 runs whole. Check 2 waits until the device moves to that version (section 4.4). Of check 3, the parts that need no schema run on receipt: the write's kind, `onDelete`, key and clock reading, and the changes its kind allows. For the rest:

- a write or change to a collection or field that the device's running version has is checked with that version's definition: a field id never names another field (section 4.3), and what the check reads of a field cannot change under its id, which is its type, item type and scale, and whether it is a counter or a set ([data-model.md section 9.1](data-model.md#91-allowed-changes)). A field's path, its `required`, its default and its other merge rules can change, and the check does not read them;
- one to a collection or field that an older version had and the running one lacks is refused (`invalidValue`): an id is never given out again, so no newer version has it;
- one to a collection or field that no version the device holds has is taken in. The device checks it when it moves to the version that adds it, and at each version up to the transaction's own checks that the field or collection is still there. A transaction that fails is quarantined then (section 5.7). A device moves one version at a time and checks at each, even if it goes on at once.

**What is not checked.** Two things hold for every transaction an honest device makes:

- each write's clock reading is above those of all the writes it saw;
- a transaction's `saw` covers everything the writes it names had seen ("saw passes on", section 5.4).

A faulty or hostile device can send a transaction that breaks either. A device MUST NOT refuse it for that, since devices that hold it already would then differ from those that refuse it, for good.

What a write saw is always exactly what section 5.4 reads from its own transaction, never more, so every device that holds the same writes still computes the same records (vectors `received-003` and `received-004`). An implementation MUST NOT take either for granted: write order need not put a write after those it saw, and a write that saw another need not have seen what that one had. The order in which a device takes transactions in always puts each write after those it saw. How many writes a record has and what each of them saw are also up to other devices, so the depth of the computation (its use of the stack) MUST NOT grow with either.

### 5.6 Canonical encoding and digest

Every transaction has one **canonical encoding**: the deterministic CBOR (section 6.1) of the array

`[device, first, saw, schema, hash, writes]`

- `device` is the 16-byte id of the device that made it; `first`, `saw`, `schema` and `hash` are as stored (`saw` placed in the array as the CBOR map it is).
- `writes` has one entry per write, in order of write number: `[wall, count, kind, collection, key, onDelete, changes]`, with an eighth part, `attachments`, when the write puts or removes attachments (phase 2, section 15.2).
- `changes` has one entry per change, in order of field id: `[field, op, rule, value]`. `rule` is the rule's name (`"keepBoth"`, `"lastWins"` or `"custom:<name>"`) or `null`; `value` is the stored value, placed in the array as the CBOR data item it already is.

The encoding uses device ids and rule names, not local numbers, so every device that holds the transaction builds the same bytes from its log. Its SHA-256 is the transaction's **digest**, stored in `cairn_transactions`. The digest tells a transaction sent again apart from another transaction under the same write ids (section 5.5).

### 5.7 Quarantine

```sql
CREATE TABLE cairn_quarantine (
  dev     INTEGER NOT NULL,  -- the device that made the transaction
  first   INTEGER NOT NULL,
  reason  TEXT NOT NULL,     -- "schemaMismatch", "invalidValue" or "dependent"; with sync, also "removed", "late" and "waiting"
  version INTEGER NOT NULL,  -- the schema version whose move found it; for sync's reasons, the version the device ran
  body    BLOB NOT NULL,     -- its canonical encoding (section 5.6)
  PRIMARY KEY (dev, first)
) STRICT, WITHOUT ROWID;
```

Some bad transactions are found only after they were taken in: one made under a version the device did not hold yet, whose hash differs from the app's when the device moves to that version (section 4.4), or one with writes the device could not check yet, which fail check 3 of section 5.5. Refusing to open would leave the app with no database. Instead, when the device moves to a version (section 10), in the same SQLite transaction, the core:

1. finds the bad transactions: those made under the new version with another hash (`schemaMismatch`), those with a change to a field or collection the new version makes known that fails check 3, those with a write to a collection the new version makes known and marks local-only (section 4.7), which no device sends, and those with a write or change to a collection or field that the version they state does not have (`invalidValue`). Of the last, the move can tell: under the new version, any collection or field it lacks; under a later version, any that an older one had and the new one lacks; and under an older version, any the new one adds, which only a log from before this was checked on receipt can hold;
2. adds every transaction that depends on one of them, until there are no more (`dependent`). A transaction depends on another if it saw one of the other's writes (section 5.4): it is a later transaction of the same device, or its `saw` holds the other's device with a number of at least the other's `first`;
3. moves each of them to `cairn_quarantine` with its canonical encoding, and removes its rows from `cairn_transactions`, `cairn_writes` and `cairn_changes`. For each device, `held` becomes one less than the lowest `first` moved, so that the device still holds a contiguous run of that device's writes. If any moved transaction is this device's own, other devices may already hold those write numbers, so lowering `held` would make the device use them again: the core MUST then take a new device id, as in section 4.5, in the same SQLite transaction, before any later write;
4. removes the rows of the moved writes from `cairn_migrated`, `cairn_migrated_changes` and `cairn_migration_failures` (section 13), and computes again every record they touched (section 9.3), with all its translations.

The database then opens, and the app gets an event that names the schema version and the number of transactions quarantined, and says whether any of them were this device's own. The app's own writes in those transactions no longer show in reads. Quarantined transactions are not applied, not shown in reads or history, and not sent to other devices. One that arrives again is checked like any received transaction and refused (section 5.5); those that depend on it wait. With sync, one that depends on a transaction quarantined as `removed`, or on writes above a cut-off, is quarantined as well when it arrives. With sync (phase 2), two more reasons set transactions aside, and both are taken back in when the device list or the snapshots change so that they no longer apply: `removed`, for a removed device's transactions beyond its cut-off ([sync.md section 6.6](sync.md#66-cut-offs-and-batches-of-removed-devices)), and `late`, for a transaction that did not see a snapshot's frontier ([sync.md section 8.4](sync.md#84-snapshots)). Their dependents are quarantined and taken back with them. Transaction numbers (`txn`) are used again once the rows above them are gone, and a transaction taken back gets a new one, so quarantine and take-back MUST end any part-way reading of the log that goes by transaction number (the core's paged `entriesPage` keeps one): each raises `logMoves` (section 4.1), and a cursor given before reads the log again from the start, past the entries it gave.

The core carries out sync's two changes the same way. It keeps the cut-offs and late frontiers sync gave last (`cutoffs` and `lateFrontiers`, section 4.1), and after each change, in one SQLite transaction, works out again from the log and the quarantine together which transactions they exclude:

1. a transaction quarantined for `schemaMismatch` or `invalidValue` stays;
2. a transaction of a device id with a cut-off that has a write above it is excluded (`removed`), and so is one that is late under one of the frontiers (`late`, [sync.md section 8.4](sync.md#84-snapshots));
3. every transaction that depends on one of these, as in step 2 above, or on a write above a cut-off, held or not, is excluded too (`dependent`).

Excluded transactions still in the log are moved out as in steps 3 and 4 above, taking a new device id if one is this device's own. Quarantined transactions no longer excluded are taken back in as received transactions (section 9.2), with every check of section 5.5, their bodies read a bounded part at a time; one that fails a check stays quarantined, under the check's reason if it is `schemaMismatch` or `invalidValue`, and one that saw a transaction this device does not hold yet stays under the reason `waiting`: the core tries it again whenever it takes in received transactions. Each change works the result out again in full, so it also moves out this device's own writes that a kept rule excludes. A cut-off on this device's own current id (it was removed) makes it take a new device id at once, in the same SQLite transaction, so its later writes are not above that cut-off. A stored `lateFrontiers` value that does not read is replaced by the next change of the frontiers, which gives them in full; any other change fails with `storage` while it does not read, and so does a `cutoffs` value that does not read, since treating it as empty could take a removed device's writes back in. So do a `compacted` or `pinned` value that does not read (section 5.8), and every `apply` with them, since treating them as empty could take in a write that needs a removed one; the way out is a reset ([sync.md section 7.8](sync.md#78-a-reset-with-the-recovery-words)). The result depends only on the rules kept and the transactions held, not on the order the changes came in, and giving the same change again changes nothing. Bringing the devices back to one schema, and deciding what then happens to transactions quarantined for `schemaMismatch` or `invalidValue`, is left to a later decision ([sync.md section 18](sync.md#18-left-to-other-specs-and-later-phases)).

### 5.8 Compaction

With sync, a device MAY remove from its log the writes that later writes replaced, once no write still to come can need them ([sync.md section 8.3](sync.md#83-compaction)). The core does it when sync gives it a **frontier**: for each device id, a write number such that every device holds that device's writes up to it and every transaction still to arrive saw them (a snapshot frontier that counts, [sync.md section 8.4](sync.md#84-snapshots)). Compaction is one SQLite transaction: a crash part way leaves the log as it was.

1. **The limit.** The frontier is lowered to what the device holds of each device id, and so that every transaction in `cairn_quarantine` saw it: for each quarantined transaction, the limit of its own device is at most its `first` − 1, and that of every other device at most what its `saw` gives (0 if it names none). A transaction taken back later then never needs a removed write. The local id (section 4.7) has no limit, so local-only collections are never compacted. While a schema move is under way (`migrating` is set, section 10), nothing is removed.
2. **Candidate transactions.** A transaction can go only as a whole, and only if its `last` is at most its device's limit; it was made under a schema version the device holds, so that check 3 was made whole (section 5.5); and it does not depend, directly or through others (section 5.7, step 2), on a transaction made under a newer version (a later move could quarantine that one, and this one with it as `dependent`); and each of its writes is an update (kind 2) with a clock reading below the ceiling of [merge-rules.md section 3.2](merge-rules.md#32-hybrid-logical-clock), only op 1 changes and no attachment changes (section 15.2). Inserts, deletes, keeps, resolves, counter additions and set changes always stay: they decide a record's lives, its delete conflicts, its counters and its sets.
3. **Replaced writes.** A write *e* of a candidate transaction is **replaced** when all of these hold in the record's writes still in the log:
   - its record has no translated shape and no failed translation (section 13): a translation reads the writes the translated write saw;
   - the collection's history setting of the running version no longer shows it (section 12.1), and no conflict row points to it (section 8);
   - the **replacing write** *w* is the first write in write order that saw *e* and changes one of *e*'s fields, and it is an update of a transaction that meets the conditions of step 2 on the limit and the schema (so a later schema move never quarantines it), that sets every field *e* sets with op 1, records the same `onDelete`, and was made under a schema version at least as new;
   - every other write of the record that changes one of *e*'s fields, and every insert, delete and keep, saw *w* or was seen by it, and saw *w* if it saw *e*;
   - every delete and keep of the record saw *e*, and every insert saw *e* or was seen by it;

   - *e* saw some write of the record still in the log; and if some write of the record saw *e* but not *w*, every write of the record that saw *e* saw every write of the record that *e* saw.

   Then wherever *e* is in the past of a write to its fields, *w* is too and sets the same fields over it, so *e* is never a current version or a base of a field, never an edit a delete did not see, and never the write that decides a record's life or its delete rule. Writes that change other fields do not read *e*'s. But the base of a conflict between them also depends on whether the record existed before its versions, which *e* may be the only sign of. The last condition rules that out: whatever such writes saw in common with *e*, they saw what *e* saw too. It always holds for the writes of honest devices, whose `saw` leaves nothing out, so a run of updates to two fields in turn still goes. Writes are looked at from the latest down, each against the writes still left, so a run of updates to the same fields goes at once, all but the last.

   When each of a record's writes saw every one before it in write order (seeing the one just before is not enough, section 5.5), the conditions reduce to: *w* is the nearest later write still left that changes one of *e*'s fields or is an insert, delete or keep, no delete or keep comes before *e*, and *e* is not the record's first write. The last condition above then holds, since each write saw all that *e* saw. One pass from the latest write down, keeping the nearest later writer of each field, decides every write in time linear in the record's writes. A record whose writes are not in one such chain is checked as above only if it has at most 2,000 writes; a larger one keeps them all.
4. **A bound.** One compaction looks at no more than 10,000 transactions that still have writes, in local transaction order from after `compactCursor` (section 4.1). If it stopped at the bound, it sets `compactCursor` to the last one it looked at and reports that there is more, so the caller calls again; once a compaction reaches the last transaction, `compactCursor` is removed and the next one starts from the first. Every transaction at or below the limit can still hold a replacing write, whether it was looked at or not.
5. **Whole transactions.** A transaction whose writes are not all replaced keeps all of them, and the records of its writes are looked at again without it, until nothing changes.
6. **Removal.** For each transaction that goes, its `cairn_writes` and `cairn_changes` rows are removed. Its `cairn_transactions` row stays, with its range, `saw`, schema, hash and digest, so a transaction sent again is still known (section 5.5) and the transaction can be described. If anything went, `compacted` (section 4.1) is raised to the limit, for each device id. The derived tables do not change: the steps above remove only writes that change nothing in them. With incremental vacuum (section 3), the freed pages are given back.

After compaction, records, conflicts, history reads and merges of writes still to come are the same as with the whole log. The entries another device lacks (section 5.5, [sync.md section 7.4](sync.md#74-learning-what-is-new)) can no longer be given to a device whose version vector is below `compacted` for some device id: the core refuses, and sync answers `snapshotRequired` ([sync.md section 8.4](sync.md#84-snapshots)). A vector at or above it gets the same entries as before.

`compacted` also stands as a late frontier (section 5.7) for every transaction not yet in the log: one that arrives, or is quarantined and would be taken back, whose `first` is above `compacted` for its own device and that did not see `compacted` for every other device id, is excluded as `late`. Its merge could need a removed write, for example as the base of a conflict. Transactions already in the log when compaction ran are not affected: compaction kept every write they need. If such a transaction is quarantined later, it is judged as one not in the log, and is not taken back while it did not see `compacted`.

Compaction is not erasure. A removed value can stay in free pages and in the WAL of an unencrypted file until SQLite writes over them; to keep removed values off the disk, use encryption at rest ([encryption.md](encryption.md)).

Limits, left to later decisions:

- A later schema version with migration steps translates the writes made before it from the log a device holds. A device that compacted and one that did not can then translate a write differently if *e* was in the translated write's past. Until this is settled, the `compaction` option of [sync.md section 16](sync.md#16-options) is off by default.
- A cut-off or late frontier never moves out a transaction whose `first` is at or below `compacted`: one whose writes were removed cannot be encoded for `cairn_quarantine`, and a replacing write must stay where its replaced write is gone. The change is still stored, and every other transaction it excludes moves out as usual; those at or below `compacted`, and the excluded ones they saw, stay in the log, **pinned**, and the report counts them (`pinned`). The rule is wider than needed, on the safe side. `pinned` (section 4.1) keeps, for each device id, the lowest `first` pinned; a transaction not yet in the log that is a later one of that device, or saw that write, is excluded as `dependent`, as it is on a device that moved the pinned ones out, so the outcome does not depend on whether a device compacted. Quarantine also refuses any transaction whose writes are not all in the log. A schema move can still quarantine a transaction at or below `compacted` that was made under a version the device did not hold or changes a field it did not know, or that saw such a one: compaction neither removed its writes nor took a replacing write from it. Honest devices never cut below what was stable ([sync.md section 6.6](sync.md#66-cut-offs-and-batches-of-removed-devices)), but a cut-off of `[0, null]` (a device removed only by untrusted removals), a reset from an old backup, or a thief acting as a current device can; a device that compacted then pins those transactions and differs from those that did not until a reset. What sync does then is in [sync.md section 8.3](sync.md#83-compaction).
- A record whose writes do not form one chain (section 5.8, step 3) and that has more than 2,000 writes is never compacted.
- A transaction made under a schema version no device has (a faulty device can name any number) is never checked whole, so it and everything that depends on it is never compacted until its device is removed.
- A transaction held in `cairn_quarantine` for good (a removed device's writes beyond its cut-off, or a late one) keeps the limit at what it saw, so compaction removes nothing newer while it is there.
- History reads stay the same only while the history setting does not show more: a later schema version that keeps more history (for example `"forever"` after `"off"`) shows fewer writes on a device that compacted than on one that did not.
- A restore ([data-model.md section 8.3](data-model.md#83-restoring-a-value)) of a removed write fails with `notFound`, as for any write the device does not hold.
- A history setting `{ days: n }` is judged by the device's clock at compaction; a clock set back afterwards cannot show the removed writes again.

### 5.9 Snapshot content

With sync, a device that joins can start from a **snapshot** instead of every batch ([sync.md section 8.4](sync.md#84-snapshots)). Its content is the device's log at a **frontier**: for each device id, a write number; an id not named counts as 0.

**Form.** The content is a sequence of items, each a 4-byte big-endian length followed by that many bytes of deterministic CBOR (section 6.1), one data item. Nothing follows the last item.

1. The **header**: the array `[form, frontier, compacted, schemas, transactions]`.
   - `form` is `1`.
   - `frontier` maps each device id (16-byte byte string) to its write number, from 1.
   - `compacted` is the device's `compacted` (section 4.1), each value at most the frontier's.
   - `schemas` lists `[version, hash]` for every schema version and chained hash (section 4.3) the transactions were made under, sorted by version and then hash, no pair twice. A version newer than the device's can come twice, under two hashes, from two devices on different later schemas.
   - `transactions` is how many items follow.
2. One item per transaction of the log whose writes are all at or below the frontier for its own device id, in an order in which they can be taken in (each after its device's earlier ones and the writes its `saw` names). The order of local numbers (`txn`) mostly is one, but not always after a device started again (below): its originals can come back from another device and then have higher numbers than transactions that saw them, and transactions that an earlier version made again have lower numbers than those they then saw. A device MUST give the items in a right order in those cases too:
   - a transaction with its writes: its canonical encoding (section 5.6), an array of six;
   - a transaction whose writes compaction removed (section 5.8): the array of seven `[device bytes16, first uint, last uint, saw map, schema uint, hash bytes32, digest bytes32]`, as stored in `cairn_transactions`: `first` from 1, `last` at least `first`, `saw` placed as the CBOR map it is (device ids to write numbers from 1, never the transaction's own id), `schema` from 1. Such a transaction lies at or below the header's `compacted` for its device, and holds at most 2^19 writes (`last - first` below 2^19), the most a transaction of 4 MiB can hold.

Transactions of the local id (section 4.7) are never in it. A header is at most 1 MiB and every other item at most the largest transaction, 4 MiB.

**Making one.** A device gives a snapshot only at a frontier it can give whole: one that does not name the local id, at most what it holds of each id (`held`, so none of it is quarantined), ending each id at the last write of a transaction, closed (every transaction within it saw only writes within it), at or above `compacted` for every id, so every replacing write (section 5.8) is in it, and below every pinned transaction (`pinned`, section 5.8), which the device must not send on. It refuses any other with `invalidValue` and writes nothing. It reads the log in one read transaction and writes the content as it reads, one transaction at a time.

**Loading one.** Only an empty database takes in a content: no transaction in its log or its quarantine other than its local id's, whose writes to local-only collections stay (section 4.7), so a device can write those before it joins; and, as for any received transaction, one opened with `durability` `full`. A device that already holds a log starts again from a content instead (below). It reads one item at a time, never setting memory aside for a length before the bytes come, and takes the content in one SQLite transaction. The caller says whether it takes a content made by a device that compacted, and may give the device ids the frontier must name (those of a signed header, [sync.md section 8.4](sync.md#84-snapshots)). It refuses the whole content, and keeps nothing, if any check fails:

- the options: a content with a non-empty `compacted` or any compacted transaction when the caller does not take one, or a frontier naming other ids than the caller gave (`invalidValue`);

- the form: a length beyond the bounds above, a content cut short or with bytes after its last item, an item not in the form, a compacted transaction beyond the header's `compacted` for its device or with more writes than a transaction holds (`invalidEncoding`); a `form` above 1 (`formatTooNew`);
- the schema: a version in `schemas` that this device holds under another hash (`schemaMismatch`); a transaction under a version and hash `schemas` does not name (`invalidEncoding`); a compacted transaction under a version this device does not hold (`schemaMismatch`), since it cannot check what it would have held: a device on an older app version cannot join from a snapshot whose compacted transactions are under a newer one until the app is updated; and a compacted transaction that depends (section 5.7, step 2) on one this device cannot check yet, made under a version it does not hold (`schemaMismatch`): a later schema move could have to quarantine both, and the compacted one has no writes to keep;
- the frontier: a transaction beyond the frontier, or that saw a write beyond it, or one that does not come at `held + 1` of its device with every write its `saw` names held (`invalidValue`); and at the end, a version vector other than the frontier (`invalidValue`);
- every transaction with its writes passes the checks of section 5.5 as a received one, and is taken in as section 9.2 says; a compacted one is stored as its row, and changes no record, since every write that replaced its writes is in the content too. A transaction under this device's own id or its local id is refused (`writeIdReused`). The kept cut-offs and late frontiers (section 5.7) are not applied while the content goes in: a cut-off is kept as the last write the device could accept so far, 0 before it holds a batch of that id, so it says nothing yet of writes the content brings. The caller gives every cut-off and frontier again right afterwards, and at the next opening if the app ends before that; what they exclude is then moved out, or pinned if compacted (section 5.8).

Afterwards the version vector is the frontier, and `compacted` is the header's: the limit the content's device compacted to, which covers the writes that replaced the removed ones too, so the device answers, judges later transactions and pins under a later cut-off (section 5.8) as that device does. What the content lacks cannot stand in for it, since the loading device cannot tell which writes replaced the removed ones. So a signer that publishes a raised `compacted` gives the device a standing late frontier that outlives the signer's removal; this is why a caller takes a compacted content only while sync's `compaction` option is on, which it is not by default (sync.md section 16), and with it off such a content is refused. The records equal those of that device's log at the frontier, and after it takes in the transactions above the frontier, those of a device that took the whole log.

**With sync's state.** A device that syncs stores that it started from the snapshot (`state`, section 15.1) in the same SQLite transaction as the content, so an app that ends in between keeps both or neither.

**Starting again.** A device that holds a log and lacks transactions the content holds, because the batches that carried them were deleted ([sync.md section 8.4](sync.md#84-snapshots)), starts again from the content when sync asks, also while it still joins: it takes the content in on top of what it holds, in one SQLite transaction, all or nothing, with the checks above and these changes:

- its log and quarantine need not be empty. A transaction of the content at the write ids of one the quarantine holds must be that same one (the same digest): it is taken in, and its row goes. Another refuses the whole start (`writeIdReused`), and the row stays as the evidence; so does a quarantined transaction of another device that the frontier covers and the content does not give at its write ids. What waited in the quarantine for a transaction the content brings is taken in after it;
- a transaction of the content that it holds already must be the same one, the same first and last write and digest, and is skipped (else `writeIdReused`); one under its own id that it does not hold is refused (`writeIdReused`), as in section 5.5;
- at the end, every id holds at least the frontier's number (`invalidValue` otherwise). A device that held more of another device than the frontier, from batches it took in after it, keeps those writes: it was behind on some other id;
- `compacted` becomes, for each id, the higher of its own and the header's.

Its own transactions above the frontier that did not see all of it (for some other device's id, a `saw` below the frontier's number), and every later one of the same id, are then **made again on top** of it, except those of an id it left for another copy (section 4.5), which that copy seals and sends, and which stay as they are: each keeps its writes, each write gets a new clock reading, taken in order after every reading the device holds, the content's included, so that a write that follows another has the larger reading ([merge-rules.md section 3.2](merge-rules.md#32-hybrid-logical-clock)); its `saw` becomes the version vector a transaction made now would have (section 5.4); it gets a new local number (`txn`), after every other in the log and in the order they had, so that it comes after those it now saw; and its digest and the records it touched are computed again. Local-only collections keep their records: the content holds none of their writes. Where they go:

- **In place**, when the database does not sync, they are all under the current own id and none is in a batch it sealed (`cairn_batches`, section 15.1), so none has left the device: they keep their write numbers, so the device keeps its id, and the platform's write-number record (section 4.5) stays right. The record MUST still hold the file's write number and batches claimed for that id, checked before the SQLite transaction: if it does not, another copy of the file wrote or sealed under the id since they parted, the id is that copy's, and the device leaves it as at a write (section 4.5), capped, making nothing of it again.
- **Under a new device id** otherwise, as in section 4.5: other devices may hold the sealed ones as they were. A database that syncs always starts again under a new id, sealed or not: a copy of the file that shares the record could later seal the originals under the current id while this file had rewritten them under the same write ids. Before the SQLite transaction, the record of each own id they leave moves as a take moves it (section 15.1, "Taking a device id": the mark, a compare-and-set past what the file holds by 2^40 and a random offset the caller draws, and putting it back if the start fails), so that another copy that holds the same transactions under the id never makes them again or seals them. An id whose record another copy moved first is left, capped, and nothing of it is made again. Each own id that moves then ends at the last write before its first transaction made again, and its transactions from there on move, in log order, under the new id, numbered from 1. The device takes the new id once the SQLite transaction commits; with sync, that asks for new keys (sync.md section 7.9).

Starting again counts as a move of the log (`logMoves`, section 4.1). A failure leaves the database as it was, and puts back the records it moved; one it cannot put back goes back at the next opening. An id whose record another copy moved first stays left and capped after a failure too, which is safe: it is that copy's. Transactions that already saw the frontier, such as those an earlier start made again, are left as they are, sealed or not, so starting again from the same content a second time changes nothing more.

Vector: [`snapshot-001`](vectors/storage/snapshot-001.json).

## 6. Values

### 6.1 In the log: deterministic CBOR

Values in the log are encoded in CBOR ([RFC 8949](https://www.rfc-editor.org/rfc/rfc8949)) with the core deterministic encoding of [RFC 8949 section 4.2.1](https://www.rfc-editor.org/rfc/rfc8949#section-4.2.1): definite lengths, the shortest form of every integer and length, map keys in order of their encoded bytes, and no tags. Each value has exactly one encoding, so **two values are equal ([merge-rules.md section 10](merge-rules.md#10-equal-values)) if and only if their encodings are equal bytes**.

| Type | CBOR |
|---|---|
| `string` | text string: valid UTF-8, without U+0000 ([data-model.md section 6.2](data-model.md#62-types)) |
| `number` | floating point, in the shortest of 16, 32 or 64 bits that holds the value exactly. Always a float, also for whole numbers: `1` is `0xf93c00`. `-0` is written as `0`. |
| `integer`, `date` | integer |
| `boolean` | `true` or `false` |
| `bytes` | byte string |
| `array` | array of the items' encodings; items are always of one of the types above, from `string` to `bytes` ([data-model.md section 6.4](data-model.md#64-arrays)) |
| `counter` | integer: an addition, in units of the scale |
| unset | `null` |

A set's values (op 3 and 4) use the item type's encoding. The values of fields a device's schema does not know are kept as the bytes that arrived, never decoded and encoded again (section 11).

A device MUST check every value it receives against this encoding. A value that is not well-formed CBOR, or not in its deterministic form, makes the device refuse the whole transaction with `invalidEncoding` (section 5.5). Examples: an integer or length not in its shortest form, a float that a shorter float holds exactly, `-0`, NaN or an infinity (no value is one, [data-model.md section 6.2](data-model.md#62-types), so neither has an encoding here), an indefinite length, map keys out of order or repeated, a text string that is not valid UTF-8, a tag, a simple value other than `false`, `true` and `null`, or items nested more than 64 levels deep in the transaction (section 5.5). Values of fields the device does not know are checked for their encoding on receipt, and against their type when the device moves to the version that knows them (section 5.7).

### 6.2 In record columns

Record tables use one column per field ([ADR 0006](../decisions/0006-records-and-queries-foundation.md)). SQLite `NULL` means "no value".

| Type | Column type | Content |
|---|---|---|
| `string` | `TEXT` | the string |
| `number` | `REAL` | the number; `-0` as `0` |
| `integer` | `INTEGER` | the number |
| `boolean` | `INTEGER` | `0` or `1` |
| `date` | `INTEGER` | milliseconds since 1970-01-01T00:00:00Z |
| `bytes` | `BLOB` | the bytes |
| `counter` | `BLOB` | the merged total, 16 bytes (section 6.4); never `NULL` while the record exists |
| `array` | `TEXT` | canonical JSON array (section 6.3); for a set, values in the order of [data-model.md section 6.4](data-model.md#64-arrays), `[]` when empty, never `NULL` |
| `text` | `TEXT` | the current text (with the text algorithm) |
| `object` | none | its fields have their own columns |

With these types, SQLite's own ordering is the order of [query.md section 4](query.md#4-comparing-values), and `NULL` sorts first, which is where a missing value goes ([query.md section 5](query.md#5-sorting)).

### 6.3 Canonical JSON

Arrays and stored schemas use one JSON form, so that equal values are equal text:

- no white space;
- object keys in order of code point;
- strings as [RFC 8785 section 3.2.2.2](https://www.rfc-editor.org/rfc/rfc8785#section-3.2.2.2) writes them: only `"`, `\` and control characters escaped, the short escapes `\b`, `\t`, `\n`, `\f`, `\r` where they exist, otherwise `\u` and four lower-case hexadecimal digits;
- `integer` and `date` values, and counter amounts, as whole numbers in decimal, exactly, even beyond 2⁵³;
- `number` values as [RFC 8785 section 3.2.2.3](https://www.rfc-editor.org/rfc/rfc8785#section-3.2.2.3) writes them (the shortest form that reads back as the same number);
- `bytes` values as standard base64 with padding, as in queries ([query.md section 2.2](query.md#22-field-paths-and-values)).

### 6.4 Counter totals

A counter's merged total needs up to 128 bits ([data-model.md section 6.5](data-model.md#65-counters)); SQLite integers have 64. The record column holds the total as 16 bytes: the 128-bit two's complement form, most significant byte first, with the first bit flipped. Comparing these blobs byte by byte orders totals by value, so counters can be compared, sorted and indexed in SQL. The total is in units of the scale; `12.50` with scale 2 is stored as 1250.

## 7. Record tables

Each collection has one record table, named `cairn_c` followed by the collection id:

```sql
CREATE TABLE cairn_c1 (
  key      TEXT PRIMARY KEY,           -- the record's primary key
  conflict INTEGER NOT NULL DEFAULT 0, -- 1 if the record is in conflict
  f2       TEXT,                       -- one column per field: f + field id
  f3       REAL,
  f4       BLOB NOT NULL
) STRICT, WITHOUT ROWID;
```

- There is one row per record that exists: not deleted, or kept by an open delete conflict. A deleted record has no row; its delete write in the log is the tombstone ([data-model.md section 7](data-model.md#7-deletion)).
- Each field except the primary key and `object` fields has a column `f` + field id, with the type of section 6.2. The column holds the value the field shows now: the merged value, the provisional value of a field in conflict, or a custom rule's result ([query.md section 9](query.md#9-conflicts-in-queries)).
- A field with no write in the record's current life shows its `default`, if it has one, or no value ([data-model.md section 9.1](data-model.md#91-allowed-changes)). A counter or a set shows its additions in the current life instead: with none, 0 or `[]`, whatever its `default`. Its default is written as additions by the insert that uses it (section 5.3), so a record inserted before the field was added has none ([data-model.md section 4](data-model.md#4-record)).
- `conflict` is 1 while any field or attachment (section 15.2) of the record has an open conflict or the record has a delete conflict. The query flag `hasConflicts` reads it.

**Indexes.** Each declared index ([query.md section 10.1](query.md#101-declaring-indexes)) is a SQLite index on its fields' columns, in order, followed by `key`, so records with equal values come in primary-key order. It is named `cairn_c<collection id>_i` followed by its field ids, each after `_`: the index `["category", "price"]` with field ids 3 and 5 is `cairn_c1_i_3_5`. The primary key column is the table's own key.

**Text conditions.** When a query is compiled to SQL, `$startsWith` and `$contains` MUST NOT use SQLite's `LIKE`, which ignores case for ASCII letters and treats `%` and `_` as wildcards. They compare code points exactly ([query.md section 4.1](query.md#41-strings)), for example with `instr(column, ?) = 1` and `instr(column, ?) > 0`. A code-point range is just as exact for `$startsWith`, and an index can serve it: `column >= p AND column < q`, where *q* is the smallest string after every string that starts with *p* (*p* with its trailing U+10FFFF code points dropped and its last code point then raised by one, from U+D7FF straight to U+E000). If there is no such *q* (*p* is empty, or only U+10FFFF), the condition is `column >= p`.

## 8. Conflicts and counter totals

```sql
CREATE TABLE cairn_conflicts (
  collection INTEGER NOT NULL,
  key        TEXT NOT NULL,
  field      INTEGER NOT NULL,
  role       INTEGER NOT NULL,  -- 1 base from a write, 2 version, 3 base by value, 4 computed version
  dev        INTEGER,           -- roles 1 and 2: the write that holds the value
  number     INTEGER,
  value      BLOB,              -- role 3: the base, deterministic CBOR (section 6.1), or 0xff: unknown (section 13)
  CHECK ((role IN (1, 2) AND dev IS NOT NULL AND number IS NOT NULL AND value IS NULL)
      OR (role = 3 AND dev IS NULL AND number IS NULL AND value IS NOT NULL)
      OR (role = 4 AND dev IS NOT NULL AND number IS NOT NULL AND value IS NOT NULL))
) STRICT;

CREATE INDEX cairn_conflicts_record ON cairn_conflicts (collection, key, field);

CREATE TABLE cairn_delete_conflicts (
  collection INTEGER NOT NULL,
  key        TEXT NOT NULL,
  dev        INTEGER NOT NULL,  -- a delete write that is part of the conflict
  number     INTEGER NOT NULL,
  PRIMARY KEY (collection, key, dev, number)
) STRICT, WITHOUT ROWID;

CREATE TABLE cairn_counters (
  collection INTEGER NOT NULL,
  key        TEXT NOT NULL,
  field      INTEGER NOT NULL,
  dev        INTEGER NOT NULL,  -- the device that made the additions
  total      BLOB NOT NULL,     -- its additions in the record's current life, 16 bytes (section 6.4)
  PRIMARY KEY (collection, key, field, dev)
) STRICT, WITHOUT ROWID;
```

- **Field conflicts.** For each field with an open conflict ([merge-rules.md section 6](merge-rules.md#6-conflicts)), one row per current version (role 2) and at most one row for the base. Only fields of the device's current schema have conflicts: a removed field cannot be resolved, so computing a record again drops its rows, and it does not put the record in conflict. Version rows point to writes in the log, which hold the values, the devices and the times. For a write with a shape in `cairn_migrated` at the device's version, the value is the one in that shape (section 13). The versions are shown in write order ([merge-rules.md section 3.3](merge-rules.md#33-write-order)). The role, not the other columns, says what a row is. The base ([merge-rules.md section 6.2](merge-rules.md#62-the-base)) is the field's provisional value counted with only the writes every version saw. It is stored as follows:
  - **Base from a write** (role 1): when that value is one write's value, the row points to that write.
  - **Base by value** (role 3): when the base is not one write's value, the row holds the value itself in `value`. There are two cases:
    - The base is the field's **default**: no write that every version saw sets the field, but the record existed before the versions (some write of its current life was seen by every version), and the field has a `default`. This happens when the field was added to the schema after the record was inserted. The default is the one in the oldest schema version under which one of the versions counts as made: for a change a migration step made, the step's version (`made` in section 13), otherwise its transaction's `schema`. If this device does not hold that version, it uses its own current version until it moves to that version, which computes the record again (section 10). So a later change of the default ([data-model.md section 9.1](data-model.md#91-allowed-changes)) does not change the base of a conflict whose versions were made before it.
    - The base is a **custom rule's result**: the writes that every version saw have several current versions, merged by a custom rule the app has registered ([merge-rules.md section 5.6](merge-rules.md#56-custom)).
    - The base is **a computed version**: the provisional value counted with the writes every version saw is a computed version of one migration step ([migrations.md section 4.5](migrations.md#45-one-step-on-concurrent-old-writes)).

  A **computed version** (role 4) is a version that collapses several writes of one migration step ([migrations.md section 4.5](migrations.md#45-one-step-on-concurrent-old-writes)). The row points to the latest of those writes, which gives its device and time, and holds the computed value in `value`.
  - Otherwise the base is absent, and there is no base row. This is the case for concurrent inserts, or a field with no default.

  The same base, from a write or by value, is the base a custom rule's function gets as input.
- **Delete conflicts.** For a record with an open delete conflict ([merge-rules.md section 8](merge-rules.md#8-deleted-on-one-device-edited-on-another)), one row per open delete. The app can read them all; a single device and time shown for the conflict is the latest delete's.
- **Counter totals.** One row per counter, record and device whose `total` is not 0. `total` counts the device's additions in the record's current life, also while the record is deleted, so that an edit the delete did not see can bring the record back with its counters. A local addition that would take this device's own `total` outside 64 bits MUST fail with `counterOverflow` ([data-model.md section 6.5](data-model.md#65-counters)). Another device's `total` is computed exactly and can leave 64 bits: an insert this device holds can hide the start of that device's additions (section 2), and the rest need not fit. So `total` is stored as 16 bytes, like the record column (section 6.4). The record column holds the sum of all rows, computed exactly.

## 9. Writing

### 9.1 A write by the app

Each app transaction is one SQLite transaction (`BEGIN IMMEDIATE`). In it, the core:

1. **Checks** each write, in order, against the device's state including the transaction's earlier writes: values against the schema (`invalidValue`, section 5.3), `exists`, `notFound`, `required`, `noConflict`, `counterOverflow`. If any check fails, the whole transaction is rolled back and nothing is written. A bulk write ([data-model.md section 11](data-model.md#11-upsert-and-bulk-writes)) instead leaves out an item that fails a check, before anything of the item is written, and goes on.
2. **Numbers** the writes: write numbers from `held` + 1, and a clock reading for each.
3. **Adds to the log:** one `cairn_transactions` row, with the device's version vector at the start as `saw` and the transaction's digest (section 5.6); then a `cairn_writes` row and its `cairn_changes` rows for each write. Writes to local-only collections go in a second `cairn_transactions` row, under the local id (section 4.7).
4. **Updates** `held` for this device and the clock in `cairn_meta`, and records the transaction's `last` in local storage with the compare-and-set of section 4.5, which may first move the transaction to a new device id.
5. **Updates the derived tables** for each record the transaction touched: counter totals, conflicts, delete conflicts, then the record row.
6. **Commits.** Live queries are told after the commit ([query.md section 11](query.md#11-live-queries)).

A local write saw every write its device holds, so step 5 is short: a value it sets becomes the field's only current version, which closes any conflict on that field. Implementations MAY use such shortcuts, provided the result equals what section 9.3 gives.

### 9.2 A transaction from another device

When a transaction is taken in (section 5.5), in one SQLite transaction the core:

1. makes the checks of section 5.5, and stops if the transaction is refused;
2. adds its devices to `cairn_devices` if they are new;
3. adds the transaction, with its digest, its writes and its changes to the log, keeping each value's bytes as they arrived;
4. sets `held` for the sending device to the transaction's `last`, and updates the clock for each write ([merge-rules.md section 3.2](merge-rules.md#32-hybrid-logical-clock));
5. updates the derived tables for each record the transaction touched, by section 9.3;
6. commits, then tells live queries.

A received write that saw every write of its record this device holds (section 5.4) is, for that record, like a local write of its sender, so step 5 MAY take the shortcuts of section 9.1, provided the result equals what section 9.3 gives. Computing the record again from its whole log for each received write makes taking in a long run of updates to one record grow with the square of its length.

A core MAY take in several received transactions in one SQLite transaction, each inside its own savepoint, so that each is still taken in whole or not at all. If one of them fails (for example with `storageFull`, section 4.8), only its savepoint is rolled back: those before it are kept and committed, unless SQLite rolled back the whole SQLite transaction itself, in which case none of them is stored and the device's `held` and clock stay as they were before. Live queries are told after the SQLite transaction commits.

Such a core MAY put off step 5 for the records the shortcut does not cover, and compute each of them by section 9.3 once, after the last transaction is in and before the commit. Each put-off record's log is then read once per computation, however many of the transactions touched it, so a long run of received writes that did not see a write this device holds (a run concurrent with one of its own writes, say) still costs work in proportion to its length. Two costs can still grow faster: some writes that migrations translate merge all the writes they saw ([migrations.md section 5.4](migrations.md#54-cost)), and a record that is computed early, as below, and then written again has its log read again. Until such a record is computed, its derived rows do not show the writes taken in, so a later write of it in the same SQLite transaction MUST NOT take a shortcut. A core MAY compute the put-off records earlier, at the end of any received transaction, for example to bound the memory the list of them takes; the shortcut is then open again for them. It SHOULD do so only after many records, so that writes that go round a few records in turn do not have each log read again and again. A snapshot loaded into an empty database (section 5.9) needs no list: every record of its log is computed once at the end. If computing the put-off records fails, the whole SQLite transaction is rolled back and none of its transactions is stored.

### 9.3 Computing a record from the log

The derived rows of one record are computed from the record's writes in the log (the index `cairn_writes_record` finds them), by [merge-rules.md](merge-rules.md). Each write is used in its shape at the device's version: as stored, or as translated by migrations (section 13). A **migration delete** (kinds 6 and 7 in section 13) counts as a delete, not an edit; kind 6 also counts as an insert where a step below looks for inserts. A **migration keep** (kind 8) counts as a keep. Which writes close a delete they saw ([migrations.md section 4.2](migrations.md#42-deleting-records)):

- a migration delete (kind 6 or 7) is closed by any insert, delete or keep, kinds 1, 3, 5, 6, 7 and 8;
- a user's delete (kind 3) is closed by a write whose kind **in `cairn_writes`** is 1, 3 or 5, whatever its translated kind, and by a write of kind 6, which starts a new life. A write stored as an update or a resolve never closes it, even if a migration made it a keep.

The changes of migration deletes and keeps count as versions of their fields, like those of any other write. Before a field's merge rule is applied, current versions that come from one migration step are collapsed into one computed version, as [migrations.md section 4.5](migrations.md#45-one-step-on-concurrent-old-writes) says.

1. Find the record's current life (section 2), and compute its counter totals: for each device, its additions in the current life.
2. Find its **open deletes** and its **unseen edits** ([merge-rules.md section 8.1](merge-rules.md#81-several-deletes-and-what-counts-as-an-edit)). An open delete is a delete that no other insert, keep or delete saw. An edit is any write of the record other than a delete: inserts, keeps and writes to fields this device does not know included. An edit is unseen if at least one open delete did not see it. A current life with no insert, as a faulty device's writes can give (section 5.5), shows no record, whatever its other writes. Otherwise, with no open delete, the record exists. With open deletes and no unseen edit, the record is deleted: it has no row and no conflict rows; its counter rows stay. With open deletes and unseen edits, the delete rule decides ([merge-rules.md section 8](merge-rules.md#8-deleted-on-one-device-edited-on-another)); with `keepBoth`, `cairn_delete_conflicts` gets a row for every open delete.
3. Choose the delete rule the way [data-model.md section 9.2](data-model.md#92-changing-a-merge-rule) chooses a merge rule, from the `onDelete` that each competing write records (section 5.2). The competing writes are the open deletes and the unseen edits. If any of them records `keepBoth`, `keepBoth` applies. Otherwise the `onDelete` recorded by the latest in write order ([merge-rules.md section 3.3](merge-rules.md#33-write-order)) of the writes made under the newest schema version among them applies. The recorded value wins over the device's own schema, so a device that does not hold a write's version chooses as one that does.
4. If the record exists, for each other field the device's schema knows, find its current versions among the current life's changes to it and apply its rule, choosing the rule by [data-model.md section 9.2](data-model.md#92-changing-a-merge-rule) from each version's stored `rule` and its transaction's `schema` (section 5.3). A `custom:<name>` rule that the app has not registered on this device acts as `keepBoth` until the app registers it; registering it computes the affected records again, with all their translations (section 13).
5. Write the counter rows, then the record row and the conflict rows.

Only the records a transaction touched need computing. A received insert that starts a new life touches every field of its record, so the whole record is computed again.

## 10. Schema changes

Moving to the next schema version is one SQLite transaction. In it, the core:

1. checks the change is allowed ([data-model.md section 9.1](data-model.md#91-allowed-changes)), or fails with `schemaChangeNotAllowed`;
2. stores the version and its chained hash in `cairn_schemas`, gives out ids (section 4.3), and updates `cairn_collections` and `cairn_fields`;
3. quarantines the transactions made under the new version with another hash, and those whose writes fail the checks that the new version makes possible, with every transaction that depends on them (section 5.7);
4. creates the record table of each new collection, and adds a column for each new field (`ALTER TABLE … ADD COLUMN`). SQLite needs a default to add a `NOT NULL` column: a counter column is added with `DEFAULT x'80000000000000000000000000000000'` (0, section 6.4), and a set column with `DEFAULT '[]'`;
5. drops the removed indexes and creates the new ones;
6. for each collection that has steps in the new version, translates every write made under an older version, unless it has a pending translation for the new version already (section 13, [migrations.md section 5.2](migrations.md#52-moving-up)), and removes its older shape. Shapes at versions between a write's and the new one are worked out as the translation needs them ([migrations.md section 4.3](migrations.md#43-several-versions)), and are not kept. Collections with no steps in the new version keep their shapes as they are;
7. fills the new tables and columns from the log: the device may already hold values for them, received from devices on newer versions (section 11). Fields with no write in a record's current life show their default;
8. computes again (section 9.3) every record whose result can change: records with writes made under a version newer than the one the device ran before (a base that is a default can now come from that version, section 8), records of a collection where a field's `default` changed, records with an open conflict on a field the new version removes (whose conflict rows end with it, section 8), and records with writes translated in step 6;
9. sets `schemaVersion` in `cairn_meta`, and removes `migrating`, `migratingHash` and `migratingBuild`.

When the new version has migration steps, the core MAY translate in batches before this transaction, each batch in its own SQLite transaction, as pending translations for the new version (section 13). It MUST leave out of the batches the records of the transactions it will quarantine (section 5.7, step 1), whose values may not fit the new version's fields: they are computed in the transaction above, once those are out of the log. It first sets `migrating`, `migratingHash` and `migratingBuild` to the new version, its chained hash and the functions build. If a crash stops the move, the next opening finds `migrating`: it keeps the pending translations and pending failures if all three equal what it moves to now, and removes them otherwise. While moving, the core reports progress to the app ([migrations.md section 5.2](migrations.md#52-moving-up)). A migration function that fails in development mode stops the move: the transaction above is rolled back, and the pending translations are removed ([migrations.md section 4.4](migrations.md#44-when-a-function-fails)).

A removed field keeps its column, and a removed collection keeps its table; the core stops updating them, and their values stay in the log. From then on they are not derived tables: the core never reads them, and their content is not defined. A record that is updated in place keeps the last value of a removed field's column, while a record deleted and inserted again gets `NULL` or the column's default there; neither is a function of the log, and neither matters. The same holds for the `cairn_counters` rows of a removed counter field. A rebuild (section 1) leaves all of them out, and an implementation MAY leave them as they are, clear them, or drop them. A field id is never given out again (section 4.3), so no later field reads them. A renamed field keeps its column; only `path` in `cairn_fields` changes. A new merge rule or delete rule needs no change to stored data: each change records the merge rule it was written under (section 5.3), each write records its delete rule (section 5.2), and open conflicts stay open.

## 11. Values from newer schemas

A device can receive writes made under a schema version newer than its own ([data-model.md section 9.4](data-model.md#94-devices-on-different-versions)). Their collection and field ids are consistent with the ids the device will give out when it gets that version (section 4.3).

- Changes to field ids the device's schema does not know are stored in `cairn_changes` like any other, with their value bytes unchanged. They have no column, so queries and reads never show them, and the app cannot write them. They still count as edits against a delete (section 9.3).
- Their values are checked for their encoding on receipt, and against their field's type when the device moves to the version that knows them. When it moves to the version the transaction states, it checks that this version has every field and collection the transaction writes to. A transaction that fails then is quarantined (section 5.7).
- Writes to a collection id the device does not know are stored in the log; there is no record table for them yet.
- They are sent on to other devices as they arrived. They are never removed: compaction takes only transactions made under a version the device holds (section 5.8).
- A change whose `rule` is a `custom:<name>` the app has not registered is merged as `keepBoth` until the app registers it (section 9.3).
- When the device moves to the version that knows them, section 10 step 7 builds their columns and tables from the log.

## 12. History

History is read from the log: a record's writes and their changes, in write order, each with its kind (section 5.2), device and time, and each in its shape at the device's version (section 13). There is no separate history table. The author is not stored in formats 1 and 2; it is always unknown (`null`) until the shared spaces add-on.

### 12.1 The history setting

The collection's `history` setting ([data-model.md section 8.2](data-model.md#82-how-long-it-is-kept)) limits what history reads return. It removes nothing by itself: only compaction, with sync, removes writes from the log, and only expired ones (section 5.8). A write the setting does not keep is **expired**. History reads leave it out, but it stays in the log, is sent to other devices, and merging uses it like any other write.

- An **entry**, for the setting, is one write with all its changes. `{ changes: n }` keeps the record's *n* latest writes in write order ([merge-rules.md section 3.3](merge-rules.md#33-write-order)), whatever their kind.
- `{ days: n }` keeps the writes whose `wall` is at most *n* × 86 400 000 milliseconds before the device's current time.
- `"forever"` keeps every write. `"off"` keeps none, so history reads return nothing.

The setting of the device's current schema version applies to all the record's writes, whatever version they were made under. Values an open conflict refers to are read through the conflict (section 8), whatever the setting.

### 12.2 Why nothing is removed

Removing an expired entry is not safe while another device may still send a write made at the same time. Such a write can arrive much later and still need the entry: as the base of a conflict, as a current version it competes with, as an addition that a concurrent insert did not see, or as part of a transaction that a third device needs passed on to it. Only the sync protocol can tell when no such write can arrive any more, so removal waits for it: compaction (section 5.8, [ADR 0009](../decisions/0009-format-1-keeps-the-whole-log.md)).

## 13. Migrated writes

```sql
CREATE TABLE cairn_migrated (
  dev    INTEGER NOT NULL,
  number INTEGER NOT NULL,     -- the write
  shape  INTEGER NOT NULL,     -- the version whose steps last translated it
  kind   INTEGER NOT NULL,     -- the write's kind in this shape: 1 to 5 (section 5.2), or 6 to 8
  PRIMARY KEY (dev, number, shape)
) STRICT, WITHOUT ROWID;

CREATE TABLE cairn_migrated_changes (
  dev    INTEGER NOT NULL,
  number INTEGER NOT NULL,
  shape  INTEGER NOT NULL,
  field  INTEGER NOT NULL,     -- field id of a step's output
  rule   INTEGER NOT NULL,     -- the output's merge rule in the step's version, from cairn_rules
  value  BLOB NOT NULL,        -- deterministic CBOR (section 6.1), or a stand-in for a value worked out again when it is needed (below)
  made   INTEGER NOT NULL,     -- the step's version: the version the change counts as made under
  step   INTEGER NOT NULL,     -- the step's place in that version's migrate list in resolved order (migrations.md section 4.5), from 0
  PRIMARY KEY (dev, number, shape, field)
) STRICT, WITHOUT ROWID;

CREATE TABLE cairn_migration_failures (
  dev     INTEGER NOT NULL,
  number  INTEGER NOT NULL,    -- the write whose translation failed
  shape   INTEGER NOT NULL,    -- as in cairn_migrated: in use, or pending
  version INTEGER NOT NULL,    -- the schema version of the step
  step    INTEGER NOT NULL,    -- the step's place in that version's migrate list in resolved order (migrations.md section 4.5), from 0
  PRIMARY KEY (dev, number, shape, version, step)
) STRICT, WITHOUT ROWID;
```

A migration never writes to the log ([migrations.md section 2](migrations.md#2-how-a-migration-works)). These tables hold the **shapes** of writes made under older schema versions, translated by migration steps, as [migrations.md section 4](migrations.md#4-translating-a-write) defines them. They are derived tables: computed from the log, the schema chain and the registered functions, rebuilt with the others (section 1), and never sent.

- **Which writes have a row.** A write made under an older version than the device's has one `cairn_migrated` row if its collection has migration steps in a version after the write's, up to the device's. `shape` is the last such version. A later version without steps for the collection changes no shape, so it adds and rewrites nothing; the device reads the shape as it is, ignoring changes to fields its version does not have.
- **What a row holds.** `kind` is the write's kind in that shape. `cairn_migrated_changes` holds only the changes the steps made: one row per output the write set. The write's other changes are its stored changes in `cairn_changes`, read for the fields the device's version has. Where both hold a change to the same field, the row here wins. A step that failed has no row, so a write's own stored change to an output stays in use. A write without a `cairn_migrated` row is used as stored.
- **Values worked out again.** A step can give each of many small writes a value as long as the record: joining a long text and a short one gives a long value for each change of the short one. So a row's `value` holds a **stand-in**, not the value, when all of these hold: the value, as deterministic CBOR, is longer than 256 bytes; another write of the record that sets the field, in its own shape, saw the write; and no conflict row names the write for that field (section 8). A stand-in is the byte `0xff`, which starts no CBOR item, and the SHA-256 of the value: 33 bytes. When the value is needed, for history, a restore, the base of a conflict or the old state of another write, the core runs the step again on the old state after the write, and takes the result only if it has that hash.
  - The rule and its limit of 256 bytes are fixed, not settings. They depend only on the log and on the values, so devices with the same writes store the same rows, and the check that compares these tables with ones computed afresh compares the rows byte for byte.
  - A value is **unknown** when the result has another hash or there is none. That takes a function or merge rule that gave a result and now fails, is not registered or gives another ([migrations.md section 3.1](migrations.md#31-the-functions) forbids it), of this step or of one whose output feeds it. Then history leaves out the step's change, a restore fails with `migrationFailed` and writes nothing, and the base of an open conflict shows no value: its row keeps the stand-in, a custom merge rule that needs it counts as failing, and the record's other values stay. Where the base is a custom rule's result for an earlier round of the conflict, and that rule needs an unknown value, the base is unknown too: its row is a base by value (section 8) that holds only the byte `0xff`. Working a value out again changes no other translation: a step that fails then for a write whose shape the device holds is not listed as failed, and that shape stays. The value is back when the functions give it again; a retry ([migrations.md section 4.4](migrations.md#44-when-a-function-fails)) also computes again each record with such a base. If a current version of a field is unknown (a transaction that had replaced it was quarantined), the core translates all of the record's writes again, and the failure is listed.
- **Cost.** At most one `cairn_migrated` row per write made under an older version, plus one `cairn_migrated_changes` row per output it sets. A version with steps for a collection rewrites the rows of that collection's old writes once, when the device moves to it.
- `kind` 6 to 8 are used only here, never in `cairn_writes` ([migrations.md section 4.2](migrations.md#42-deleting-records)): 6 is an insert that a migration made a migration delete, 7 any other write that a migration made a migration delete, and 8 a migration keep. Section 9.3 says how they merge. History shows 6 and 7 as `delete` and 8 as `keep`, with the changes they carry.
- `made` is the version a step's output counts as made under, wherever a version matters: choosing a merge rule ([data-model.md section 9.2](data-model.md#92-changing-a-merge-rule)) and the default of a base (section 8). Stored changes count as made under their transaction's `schema`. `made` and `step` together name the step, for [migrations.md section 4.5](migrations.md#45-one-step-on-concurrent-old-writes).
- Rows whose `shape` is at most the device's `schemaVersion` are in use. Rows whose `shape` is the version in `migrating` are **pending** (section 10). There are no others.
- A translation depends only on the write, the writes it saw and the registered functions. The device holds those writes before it takes the write in (section 5.5). So a translation changes only when a function's result for it changes: when a failed translation succeeds, or when a custom merge rule that a step's input uses is registered (section 9.3). A translation feeds the translations of later writes of the same record, so the core then computes the whole record again, with all its translations.
- `cairn_migration_failures` lists the translations whose step failed ([migrations.md section 4.4](migrations.md#44-when-a-function-fails)), retried when the functions build changes or the app asks (section 4.4).
- Quarantine removes the rows of the writes it moves (section 5.7).

## 14. Errors

| Error | When |
|---|---|
| `formatTooNew` | The database was written in a storage format newer than the core knows (sections 3 and 4.6), its key file in a newer version ([encryption.md section 5.2](encryption.md#52-opening-the-key-file)), or a snapshot's content in a newer form (section 5.9). |
| `schemaTooOld` | The database holds a schema version newer than the newest the app gives (section 4.4). |
| `invalidSchema` | The app's list of schema versions does not start at 1 or has a gap, or a `renamedFrom` names no field or the same field twice (section 4.3). Other cases are in [data-model.md section 3](data-model.md#3-collection) and [migrations.md section 3.2](migrations.md#32-what-is-allowed). |
| `schemaChangeNotAllowed` | A schema version the database holds has another chained hash than the app's version with that number (section 4.4), or a change is not allowed ([data-model.md section 9.1](data-model.md#91-allowed-changes)). |
| `schemaMismatch` | A received transaction's schema hash differs from this device's chained hash for that version (section 5.5). The transaction is not taken in. A transaction found to differ only when the device moves to its version is quarantined instead, and the database opens (section 5.7). |
| `invalidEncoding` | A received transaction fails check 1 of section 5.5: it is not deterministic CBOR (section 6.1) or not valid UTF-8, is nested more than 64 levels, does not have the shape of section 5.6 (including a malformed `saw`, no writes, an id below 1 or a number outside 64 bits), or its encoding is over 4 MiB, refused before it is decoded. The transaction is not taken in. |
| `invalidValue` | A value does not fit its field, a string holds U+0000, or an update gives a counter or set field (section 5.3). An app transaction whose encoding would be over 4 MiB less 64 bytes (section 5.5, check 1). A received transaction with such a value, with a change that does not fit its field, with a write whose changes do not fit its kind, or with a clock reading out of range, or above both the ceiling and one past what it follows, is not taken in (section 5.5), or is quarantined when the device moves up (section 5.7). Other cases are in [data-model.md section 10](data-model.md#10-errors). |
| `writeIdReused` | A received transaction uses write ids this device already holds for a different transaction, or comes from a device whose earlier transaction was refused so, or was made under this device's own id and is not held by it (section 5.5). It is not taken in, and the app is told. |
| `counterOverflow` | A device's own counter total would leave 64 bits (section 8). |
| `storageFull` | The device's storage is full. The transaction is rolled back, and the database stays usable (section 4.8). |
| `migrationFailed` | In development mode, a migration function failed while the database moved to a new version; opening fails and the database stays on the version it had (section 10, [migrations.md section 4.4](migrations.md#44-when-a-function-fails)). Outside development mode, the same name is an event, and opening goes on. Also a restore of a value that a migration step gave and that cannot be worked out again (section 13); nothing is written. |

## 15. Left to later phases

- The wire format ([sync.md](sync.md)): how transactions are framed and sent. It carries the canonical encoding of section 5.6, or the same content in another form from which that encoding is rebuilt exactly. Transactions travel in sealed, signed **batches** ([encryption.md section 9](encryption.md#9-sealed-batches), [ADR 0011](../decisions/0011-encryption.md)): one signature covers all the transactions of a batch, in the form they travel in, compressed or not, so a device passes a batch on as the bytes it received, not built again from its log.
- **What compaction leaves for later** (section 5.8 says which writes go): removing a deleted record's whole life with its tombstone, and folding counter additions into totals with the write number each total is folded through; keeping the sealed bytes of each batch, for a device that passes batches on after compacting them.
- Encryption at rest: the file layout, the key file and the rules for creating and copying an encrypted database are in [encryption.md section 5](encryption.md#5-encryption-at-rest). They change no table of this document.
- Attachments ([ADR 0008](../decisions/0008-attachments.md)): their changes in the log, the attachments each record shows and their content on the device are in section 15.2.
- Operations and columns for `text` fields.

### 15.1 Tables for sync and encryption (phase 2)

These tables hold what [encryption.md](encryption.md), [sync.md](sync.md) and ADRs [0011](../decisions/0011-encryption.md) and [0012](../decisions/0012-sync-protocol.md) need on the device: the batches held of each device id, this device's own sealed batches until the relay has them, its grants, the device list, the reports and snapshots it has read, and its sync state. They are part of format 2: a database gets them, empty, when it is created or first opened by a version that syncs (`CREATE TABLE IF NOT EXISTS`), and only a database that syncs fills them. What the device list makes of its entries (the devices, their keys and ids, cut-offs, the batch vector) is not stored: the sync machine works it out again from the entries and the batches held when it resumes.

```sql
CREATE TABLE IF NOT EXISTS cairn_batches (
  dev       INTEGER NOT NULL,  -- the device id (cairn_devices.dev) that made the batch
  number    INTEGER NOT NULL,  -- batch number: 1, 2, 3, ... per device id
  first     INTEGER NOT NULL,  -- write number of the batch's first write
  last      INTEGER NOT NULL,  -- write number of its last write
  previous  BLOB NOT NULL,     -- hash of batch number - 1 of the same id; 32 zero bytes for batch 1
  hash      BLOB NOT NULL,     -- this batch's hash (encryption.md section 9.1)
  quarantined INTEGER NOT NULL DEFAULT 0,  -- 1 if its transactions were quarantined for a cut-off (encryption.md section 9.4 step 7)
  PRIMARY KEY (dev, number)
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS cairn_batch_proofs (
  dev    INTEGER NOT NULL,     -- the device id whose keys signed two different batches
  number INTEGER NOT NULL,     -- under this batch number
  batch  BLOB NOT NULL,        -- the other signed batch, as received (encryption.md section 9.4)
  PRIMARY KEY (dev, number)
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS cairn_sent (
  dev      INTEGER NOT NULL,     -- this device's own device id
  number   INTEGER NOT NULL,     -- batch number
  sealed   BLOB NOT NULL,        -- the sealed batch, the bytes sent every time (sync.md section 7.5)
  transactions INTEGER NOT NULL, -- how many transactions it holds
  stored   INTEGER NOT NULL,     -- 1 once the relay or store has stored it; the row may then go
  PRIMARY KEY (dev, number)
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS cairn_grants (
  hash  BLOB PRIMARY KEY,      -- SHA-256 of the grant: a grant stored twice is kept once
  grant BLOB NOT NULL          -- this device's grant for a database key (encryption.md section 8.2)
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS cairn_device_list (
  hash   BLOB PRIMARY KEY,     -- the entry's hash (sync.md section 6.1)
  number INTEGER NOT NULL,     -- the entry's number: one more than its highest parent's
  kind   INTEGER NOT NULL,     -- 1 create, 2 addDevice, 4 removeDevice, 5 rotate, 6 reset (sync.md section 6.1)
  signer BLOB NOT NULL,        -- fingerprint of the device or identity that signed it (encryption.md section 4.3)
  entry  BLOB NOT NULL         -- the signed entry, as received
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS cairn_reports (
  fingerprint BLOB PRIMARY KEY,  -- the reporting device
  latest      BLOB NOT NULL,     -- its latest report, as received (sync.md section 8.1)
  settled     BLOB               -- its latest settled report (sync.md section 8.2), or NULL
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS cairn_snapshots (
  id      BLOB PRIMARY KEY,    -- the snapshot id
  header  BLOB NOT NULL,       -- the signed header, as received (sync.md section 8.4)
  counted INTEGER NOT NULL     -- 1 once it has counted on this device
) STRICT, WITHOUT ROWID;
```

`cairn_meta` gains `syncId` (the 16-byte sync id), `identity` (the identity's fingerprint), `syncTarget` (the relay's origin, as UTF-8 bytes), `syncKeys` (the fingerprint of this device's keys for the database), `syncPreviousKeys` (the fingerprint of its old keys while new ones wait, sync.md section 7.9), `syncPendingKeys` (the fingerprints of keys being made, one after another, below), `syncTaking` (the ids a take of a device id is moving the records of, below), `syncPaddingMinimum` (the `paddingMinimum` the sync host was last made with, 8 bytes big-endian; content prepared later is padded at least that much, encryption.md section 10), `syncAttachmentStore` (`none`, as UTF-8 bytes, while the sync host was last made with `attachmentStore` `none`, sync.md section 7.10; no row otherwise: content then has no remote store, also before a host is made in a later opening), `reportSequence` (this device's last report sequence, 8 bytes big-endian; also kept in the record outside the file, below and [sync.md section 8.1](sync.md#81-reports)) and `syncState` (below). A database syncs when it has `syncId`. `cairn_devices` gains `own INTEGER NOT NULL DEFAULT 0`: 1 for each device id this device writes or wrote under (the one it was created with, one it moved to after a copy, a cut-off or new keys); a database made before the column came gets it when it is opened, with its current device id marked. It also gains `claimed`, `pending` and `capped` (`INTEGER NOT NULL DEFAULT 0`): the batch numbers claimed under an own id, whether the last claim is kept in the file but not yet in the record outside it, and whether what new writes saw of the id is capped (below, and section 4.5). The keys themselves are not stored in the file: their seeds are in the platform's key store, under `cairndb-sync-device/` followed by the fingerprint in lowercase hex and `/ed25519`, `/mldsa65` or `/xwing`, so a copy of the file holds no key; a device opens its grants with them (encryption.md section 8.3). In the WebAssembly build, which has no platform key store, the key store is a table of the write-number record (`sync_keys`, the identifier and its value): each value is one format byte and the seed, 0 for the 32-byte seed as it is, 1 for the seed sealed under a 32-byte wrapping key with encryption.md section 4.2's committed seal and the identifier as associated data. In a browser the wrapping key is HMAC-SHA-256, under a non-extractable WebCrypto key kept in the origin's IndexedDB, of `cairndb/sync-device-keys`, a zero byte and the database's OPFS directory; in Node it is the one the app gives, if any, and a plain seed is sealed when one is first given. An app may give one in a browser too: a seed that it does not open is then tried once with the browser's key, if the browser keeps one (none is made), and sealed again under the app's. Each start of sync reads the seeds of the earlier keys the sync state names too, only so that they are sealed again the same way; one that cannot be read or written does not stop the start. A seed that neither opens fails with `keyUnavailable` and stays as it is. The record is per database file path, so a file moved to another path finds no keys there. Old keys' seeds stay in the key store after a change of keys: a copy of the file on the same machine finds its keys there by their fingerprint and may still use them (sync.md section 7.9), and a removal of them does not end that, since a reset's `keep` may bring a removed device back (sync.md section 7.8). The device forgets them once it has left the database (7.7), except old keys the device list it holds still shows current: those are another copy's on the same machine, which shares the key store. An app that deletes a database that synced first forgets the keys it names (`forget_device_keys`): its keys and keys being made, and its old keys the list does not show current. Keys the deleted file uses now are forgotten even if a copy uses them too, as two copies do before either makes keys of its own: such a copy is not deleted that way.

**The record outside the file.** The batch numbers used under each own id MUST be counted in the record kept outside the file (section 4.5), with the write number, as one value under one compare-and-set: the record holds the id's write number plus the number of batches claimed under it (`cairn_devices.claimed`). A local write moves it from *n* to *n* + its writes, and a claim of the next batch number moves it from *n* to *n* + 1. Sealing alone does not move the write number, so the write number alone would miss two files that both seal what was written before they parted: two copies on one machine that share the record and both open before either writes, and a backup taken after writes but before they were sealed, restored once they were. With one value, the file that falls behind is found at its first step that differs from the other holder's, whether it is a write or a claim, and a restored file is found when it opens.

Before an own batch is sent, the device keeps it, its sealed bytes and its claim in the file in one SQLite transaction, marked pending (`cairn_devices.pending`); then it moves the record with the compare-and-set, and clears the mark. When the compare-and-set fails, the file is a copy or a restore that another holder of the id moved past: the batch and its bytes are forgotten and never sent, the core moves at once to a new random device id, as after a copy, and the device makes new keys (`idNotOwned`, sync.md section 7.9). A process that stops between the two leaves the claim pending: on opening, the core finishes it if the record is just below it, and otherwise forgets the batch and moves to a new id. One that stops after the record moved but before the mark is cleared finds the record at the claim, which another copy's claim of the same number could also have made, and takes the safe side: it forgets the batch, logs `claimUnconfirmed` (level `warn`, apart from `copied`), and moves. The mark is cleared in its own statement right after the compare-and-set, not with a later write, to keep that window short. A compare-and-set that fails with an error (the record could not be written or read) is settled in the same call: the core reads the record again. Still at the value the claim moves from, it tries the compare-and-set once more (once only, a fixed choice) and finishes the claim if it lands; if the record moved meanwhile, another holder moved it, and the core forgets the batch and its bytes and moves to a new id as above. At the claim's value, this compare-and-set may have landed before failing, or another holder's claim of the same number made it, which cannot be told apart: the core takes the safe side as on opening, forgets the batch, logs `claimUnconfirmed`, and moves. At any other value, another holder moved it: the core forgets the batch and moves (`copied`). When the record cannot be read again, or the second compare-and-set fails with an error too, the core undoes the claim, forgetting the batch and its bytes, keeps the id and returns the error; a record that moved anyway is found at the next write or claim, whose compare-and-set from the old value then fails, and the device moves to a new id there. So no batch is sent while the record has not moved for it. Should that undo fail too, the claim stays pending: reading sync's rows back (to resume) and claiming another batch then fail with `storage` until the database is opened again, which settles it as above.

The writes under the old id that the file held before it fell behind are shared with the id's other holder, which seals and sends them: the device never seals or moves them. Only the writes it makes from then on go under the new id, starting with the one being committed when the record refused it. After a restore no other holder may have them: a restored file's writes that were never sealed are then not sent by any device, and stay only in that file. This is the limit of a restore; what the device's later writes saw of them is capped (section 4.5), so nothing waits for them. A second limit is the window above: when the process stops after a claim moved the record and before the file cleared its mark, the batch is forgotten although no other copy holds it, and the writes in it, also never sent by any device, stay only on this device, capped the same way. A third: a restored file, or a copy, that holds writes under an id another holder later moved under a new id (as above) leaves that id when it opens, and keeps those writes; when the moved writes arrive under the new id, it holds them twice, as two transactions. Restore a database that syncs by pairing the device anew rather than from a backup.

The report sequence is kept in the record too, under an id derived from the sync id (the first 16 bytes of SHA-256 of a label and the id), so a platform keeps it as it keeps write numbers: it is raised there with a compare-and-set before a report is sent, and on resuming the device goes on from the larger of it and `reportSequence` (sync.md section 8.1). Copies of the file share this record, so a device that finds none starts it at 0 only if there is still none, as one atomic step like the compare-and-set (section 4.5); a platform whose record another process can write MUST offer that step, so that a copy that started and raised the record first is never set back.

**Keys being made.** Before the seeds of new device keys go in the key store, the device adds their fingerprint to `syncPendingKeys`; the step that takes the keys (creating, joining after a pairing, new keys) removes the row in the same SQLite transaction that names them in `syncKeys`. A new device that pairs with several codes at once keeps a fingerprint for each, and forgets the keys of the other pairings before it joins. When a step fails part way, or the process dies, the seeds may be in the key store with no state naming them: when the database is next opened for sync, the device forgets every key `syncPendingKeys` names, except one `syncKeys` or `syncPreviousKeys` names, and removes the row.

**Taking a device id.** A device that joins, or makes new keys, takes the id derived from them (sync.md sections 6.1 and 7.9). It takes it in one SQLite transaction with the rows that make the step: the keys' fingerprints, the entry and grants that add them, and the state. In the same transaction it moves under the new id the transactions it never sent: those of every own id its keys do not own (an id the core moved to after a copy, a cut-off or a late rule, under which nothing was sealed), and those of the id it wrote under, above the last write it sealed. The core refuses to move a write at or below the last write of a batch the file holds for that id: that batch was sealed and may be held by others. They move in the log's order, their writes numbered from 1 under the new id, each with its writes and the rows derived from them; each one's `saw` keeps, for each id they moved from, only the writes that stay under it (for one that was under that id, all of its writes there before its own), since the moved writes before it are now earlier writes of its own id; and its digest (section 5.6) is computed again. The ids they moved from keep their earlier writes, `held` lowered to the last that stays, and nothing is written under them again. Before that transaction, the record of each id they move from is moved, with the compare-and-set, to the take's **target**: what the file holds of it plus 2^40 plus the take's own random offset, from 1 to 2^39 − 1, drawn from the operating system's generator (a take without random bytes is not made). No copy's writes and claims reach that value from where the file holds the id, and another take of the same id, by another copy, draws the same only by a 1 in 2^39 chance, so it tells this take's move apart from the others (a target that could pass 2^63 − 1 refuses the take with `invalidValue`); another copy that still holds the id (a backup put back, or a copy that shares the record) is then found when it opens or at its next write or claim, and does not move the same transactions again under its own new id. The new id, and the ids with the values they move from and their targets, are kept first, in `cairn_meta` `syncTaking` (the new id's 16 bytes, then each id's 16 bytes with the value and the target as 8 bytes big-endian each, one id after another), in a SQLite transaction of their own; when a compare-and-set loses, the row is written again without that id, in a SQLite transaction of its own, before anything else; the take's transaction removes the row. When the take fails after the records moved, or a compare-and-set fails with an error part way, the device moves each record already moved back from exactly its target to the value, with the compare-and-set, and removes the row; if one does not go back, the row stays, and the running database writes and claims nothing (`storage`) until it does, at a later write or when it is opened again. A process that stops in between leaves the row: on opening, before the check of section 4.5, each record that holds exactly its target, while the file still holds its id at the value, is this take's and goes back, and the row goes; the take is made again later, and the file is not taken for a copy. The new id's record is kept before the take's transaction commits: when it exists on opening, the take reached another file, of which this one is a copy made while the take ran, so each id whose record holds the target is left (capped, its writes never moved by this file) and nothing goes back. A process that stops after keeping that record and before its commit is the one case that also reads so: it leaves the ids, and their unsent writes stay only on this device. A record at any other value means the take's compare-and-set never landed or lost to another copy: it stays as it is, and the check of section 4.5 then finds the file behind, so the device leaves the id and moves nothing of it. An id with nothing above the last write that stays under it is left out: nothing of it moves and its record stays. When the compare-and-set fails, another copy moved the record first: that id's transactions stay under it for that copy, what new writes saw of it is capped (section 4.5), and the device never moves it again. The moved transactions' write ids change: an app that kept the write id of one (sync.md section 15) finds it under the new id. No other device takes the moved transactions in under their old ids: none was in a batch the relay holds. A batch this device sealed but the relay never took (it holds another at that number, which only a peer that signs two histories, or a bug, makes) is dropped, and the id's chain goes back to the batch before it, its number, hash and last write together, so its transactions are above the last write sealed and move; the relay's other batch holds other transactions. Transactions the original wrote under its id before the file was copied stay as they are: the original sends them.

**What sync keeps across a restart.** A device keeps everything its sync needs to go on after the app starts again, from what sync asked it to store, and gives it back when it resumes. Nothing else is needed. The batch vector and the fetched vector are worked out again on resuming, from the batches held, the version vector and the snapshot started from; batches waiting in memory and the relay's heads are fetched again from the relay. A snapshot header not yet put is not kept (sync.md section 8.4).

| Part | Kept in | From |
|---|---|---|
| The sync id, the identity's fingerprint and the relay's origin | `cairn_meta` `syncId`, `identity`, `syncTarget` | creating or joining |
| This device's keys, and its old keys while new ones wait to be stored (sync.md section 7.9) | the platform's key store, named by the fingerprints in `cairn_meta` `syncKeys` and `syncPreviousKeys`; keys being made, by `syncPendingKeys` | creating, joining, new keys |
| This device's device ids | `cairn_devices` rows with `own` 1 that its keys own: bound to them in the device list, derived from them, or under which it sealed a batch; none when the core writes under an id no keys own and the device sealed under none (a copy, before it has keys of its own) | the core |
| Device list entries | `cairn_device_list`, read back in order of `number` (parents first) | each entry stored |
| Grants | `cairn_grants` | each grant stored |
| Batches held: device id, number, first and last write, previous hash, hash, and whether they were quarantined | `cairn_batches` | each batch stored; one may be stored again, after it was let go of to be fetched again, and a later store replaces the row (its `quarantined` may change) |
| The version vector | `cairn_devices.held` | the core |
| This device's own batch chains: number, hash and last write of each own batch | `cairn_batches` rows of its own ids; the number used last, also in the record outside the file | each own batch recorded before it is sent |
| Own batches not yet acknowledged, with their transaction counts | `cairn_sent` rows with `stored` 0 | each own batch recorded, until acknowledged |
| The report sequence and the latest report of each device | `cairn_meta` `reportSequence` and the record outside the file, `cairn_reports.latest` | each report |
| Snapshot headers, and whether each has counted on this device | `cairn_snapshots` | each change to the headers kept |
| Everything else: whether the database is created, the admission value, the join target, what joining waits for, the outbox, the paired `addDevice` entries, the change of devices asked for, why new keys are needed, earlier keys, a hold on sealing, the snapshot started from and whether a batch after its frontier broke it, the compacted frontier, how much of removed devices' work is set aside, and whether the device recovers with the words | `cairn_meta` `syncState` | the action that changes each part |

`syncState` is the deterministic CBOR of [sync.md section 2](sync.md#2-terms-and-conventions) of a map with unsigned integer keys. A part at its default (`false`, none, an empty list or map) is left out, so a state has one encoding, and a reader refuses a part written at its default, a key it does not know, a part of another kind, or a reason or error code it does not know (`malformed`):

| Key | Part | Value | Default |
|---|---|---|---|
| 1 | created | `true` once the relay has the database this device created; `true` for a database it joined | `false` |
| 2 | admission | bytes: the admission value, until created | none |
| 3 | target | map<bytes16, uint>: the partner's batch vector, while joining (sync.md section 7.3); an empty map is a value | none |
| 4 | addedBy | bytes32: the `addDevice` the partner named, while joining (sync.md section 9.1) | none |
| 5 | addedBefore | uint: milliseconds since the Unix epoch by which the list must add this device (sync.md section 9.3) | none |
| 6 | pairedAdds | list<bytes32>: paired `addDevice` entries in the outbox | empty |
| 7 | outboxEntries | list<bytes>: this device's own entries still to send, parents first; entries passed on because the relay lacked them are not kept | empty |
| 8 | outboxGrants | list<bytes>: grants still to send | empty |
| 9 | change | [kind uint, anyway bool, removes map<bytes32, bool>, keep list<bytes32>, known list<bytes32>, target map<bytes16, uint>, arrived uint, waited map<bytes16, uint>]: the change of devices the app asked for that the relay has not taken yet (sync.md section 7.7). `kind`: 1 a removal; 2 this device leaves; 3 a reset. `anyway`: the person chose that a leave or a reset does not wait; `false` for a removal. `removes`: the devices to remove, each with whether the person chose not to wait for its batches; for a reset, those of the removal it took the place of, which comes back if the reset is not made. `keep`: the devices a reset keeps besides this one, asked for when the list named the devices `known`. `target`: the relay's batch heads when it first answered after the request, of the device ids this device did not hold up to there; empty for a leave. `arrived`: how many batches of `target` the device has taken in, the most so far; for a leave, 2⁶⁴ − 1 less the fewest own transactions that waited to be sent. `waited`: for each device id whose batches the change waits for (its own for a leave), the milliseconds counted as in sync.md section 7.7 step 5, in steps of 10,000. Lists are in increasing order. Lists and maps are empty where the kind does not use them | none |
| 10 | newKeysNeeded | uint: why new keys are needed: 1 `refused`, 2 `batchConflict`, 3 `equivocation`, 4 `keysRefused`, 5 `late`, 6 `idNotOwned` (sync.md section 7.9) | none |
| 11 | earlierKeys | list<[fingerprint bytes32, reportSequence uint]>: this device's earlier keys | empty |
| 12 | sealingHeld | [entries list<bytes32>, devices list<bytes32>, rotation bool, error uint]: the hold on sealing after a refused own epoch entry, with the error code (sync.md section 13) | none |
| 13 | startedFrom | [snapshotId bytes16, versionVector map<bytes16, uint>]: the snapshot this device started from | none |
| 14 | compacted | map<bytes16, [number uint, lastWrite uint]>: the frontier the core may compact to, last given | empty |
| 15 | startedBroken | `true`: a batch after the frontier of the snapshot started from did not chain to it (`forkSuspected`, sync.md section 8.4); cleared when another snapshot is taken in | `false` |
| 16 | snapshotTried | `true`: while joining, the device began to download a snapshot it chose, so it fetches batches after a restart (sync.md section 8.4); cleared with `target` | `false` |
| 17 | removedWork | map<bytes16, [cutoff uint, bytes uint]>: for a removed device's id, the number of a cut-off and how much is set aside above it (sync.md section 6.6) | empty |
| 18 | recovering | `true`: the device recovers the database with the recovery words and does not know yet what it is to load (sync.md section 7.3); `target` is then an empty map. Cleared when `target` is set to what the relay holds | `false` |

Vector: [`syncstate-001`](vectors/sync/syncstate-001.json).

### 15.2 Attachments (phase 2)

**Phase 2; with the attachments add-on.** What attachments ([data-model.md section 4.1](data-model.md#41-attachments)) need on the device: their puts and removals in the log, the attachments each record shows, and their content. The core keeps all of it, so a device merges attachments whether or not the app uses them; the add-on encrypts, uploads and downloads content and offers the API. The format is format 2 (section 4.6).

```sql
CREATE TABLE cairn_attachment_changes (
  dev    INTEGER NOT NULL,
  number INTEGER NOT NULL,     -- the write
  id     TEXT NOT NULL,        -- the attachment id
  rule   INTEGER NOT NULL,     -- 1 keepBoth or 2 lastWins (cairn_rules)
  value  BLOB NOT NULL,        -- deterministic CBOR (section 6.1): the attachment, or null for a removal
  address BLOB,                -- the attachment's address; NULL for a removal
  PRIMARY KEY (dev, number, id)
) STRICT, WITHOUT ROWID;

CREATE INDEX cairn_attachment_changes_address
  ON cairn_attachment_changes (address) WHERE address IS NOT NULL;

CREATE TABLE cairn_attachments (
  collection INTEGER NOT NULL,
  key        TEXT NOT NULL,
  id         TEXT NOT NULL,     -- the attachment id
  role       INTEGER NOT NULL,  -- 1 base of a conflict, 2 version
  dev        INTEGER NOT NULL,  -- the write whose change holds it
  number     INTEGER NOT NULL,
  address    BLOB,              -- the address its change's attachment names; NULL for a removal
  PRIMARY KEY (collection, key, id, role, dev, number)
) STRICT, WITHOUT ROWID;

CREATE INDEX cairn_attachments_address
  ON cairn_attachments (address) WHERE address IS NOT NULL;

CREATE TABLE cairn_contents (
  content INTEGER PRIMARY KEY,  -- local number, never sent
  address BLOB UNIQUE,          -- SHA-256 of the encrypted stream (encryption.md section 10); NULL while a put prepares it
  length  INTEGER NOT NULL,     -- the stream's length in bytes
  stored  INTEGER NOT NULL,     -- how many of its bytes, from the start, the device holds
  own     INTEGER NOT NULL,     -- 1 if this device prepared it
  remote  INTEGER NOT NULL      -- 1 once the remote store is known to hold it whole
) STRICT;

CREATE TABLE cairn_content_parts (
  content INTEGER NOT NULL,
  offset  INTEGER NOT NULL,     -- where the part starts in the stream
  bytes   BLOB NOT NULL,        -- 1 to 1,048,576 bytes
  PRIMARY KEY (content, offset)
) STRICT, WITHOUT ROWID;

CREATE TABLE cairn_unused (
  address BLOB PRIMARY KEY,     -- content that left use on this device, until a deletion is answered done, not found or snapshot content, or it is in use again (sync.md section 7.10)
  asked   BLOB                  -- the fingerprint of the keys under which the remote store marked it for deletion later; NULL until then
) STRICT, WITHOUT ROWID;
```

**An attachment**, as the log holds it, is the deterministic CBOR array `[mediaType text, size uint, hash bytes32, key bytes32, address bytes32, length uint]`: the media type and size of data-model.md section 4.1, the SHA-256 of the content, the attachment key, the address of the encrypted stream and the stream's length in bytes ([encryption.md section 10](encryption.md#10-attachments)). A removal is CBOR `null`. The key travels only inside sealed batches; the relay never sees it.

**In the log.** A write's puts and removals are its **attachment changes**, at most one per attachment id, each with the rule its schema gave the collection's attachments (`cairn_rules` numbers 1 and 2; a device merges by the stored rule, as for fields, section 5.3). They fit the kinds of section 5.2:

- an insert (kind 1) may have attachment changes, puts only;
- an update (kind 2) may have them; its attachment changes count as changes, so an update with attachment changes only is allowed;
- a resolve (kind 4) has exactly one change in all, a field's or an attachment's;
- a delete or keep (kinds 3 and 5) has none.

**Canonical encoding** (section 5.6). A write with attachment changes has an eighth part, after `changes`: `attachments`, one entry per attachment change in order of the id's UTF-8 bytes, each `[id, rule, value]`, with `rule` the rule's name (`"keepBoth"` or `"lastWins"`) and `value` the attachment or `null`, placed as the CBOR data item it is. A write without attachment changes keeps its seven parts, so the encodings and digests of such writes do not change.

**Checks on receipt** (section 5.5):

- Check 1, encoding (`invalidEncoding`): a write has seven or eight parts; the eighth, if there is one, is a non-empty array of arrays of three parts, each with a text string id and a text string rule; ids in strictly increasing order of their bytes, so at most one per id.
- Check 3, values (`invalidValue`): the id is 1 to 255 bytes without U+0000; the rule is `keepBoth` or `lastWins`; the value is `null` or an array of six parts: a media type of the form of data-model.md section 4.1, a size of at most 4 GiB (2³² bytes), three byte strings of 32 bytes, and a length that is one the size allows (encryption.md section 10, "The stream's length"); the value is deterministic CBOR, as every value of the transaction is (check 1); the write's kind allows its attachment changes (above). The collection's `maxSize` is not checked on receipt: it limits only the device's own writes, and another device or version may allow more. None of these needs the schema, so every device makes all of them on receipt. Attachment changes to a collection whose attachments the device's schema does not turn on are kept, whatever version their transaction states, and merged once the device moves to a version that turns them on: that move computes the collection's records with attachment changes again, so every device shows the same.

**Records** (section 9.3, step 4). For each attachment id of a record that exists, the device finds the current versions among the current life's attachment changes to that id and applies the rule ([merge-rules.md section 5.7](merge-rules.md#57-attachments)), choosing it from each version's stored rule and its transaction's `schema` as for a field. `cairn_attachments` then holds:

- for an id with an open conflict (`keepBoth`, two or more current versions not all equal): one row per current version (role 2), removals included, and one base row (role 1) when the base is a put. The base is always one write's value or none: attachments have no defaults, custom rules or migrations;
- otherwise, when the value shown is a put: one row (role 2) for each current version, so for each of several equal puts (merge-rules.md section 10), whose addresses all stay in use; the latest is the one shown, and a read of it that finds its content `unavailable` or `tampered` reads an equal version's content instead, the latest first, so an equal put with bad content cannot hide good content;
- nothing for an id whose value shown is no attachment, and nothing for a deleted record.

A record has an open attachment conflict when one id has role 2 rows that are not all equal. Migrations (section 13) leave attachment changes as stored. Compaction (section 5.8) never takes a transaction with an attachment change as a candidate. A snapshot's content (section 5.9) holds attachment changes in the transactions' canonical encodings, never the content.

**Content.** `cairn_contents` and `cairn_content_parts` are the **device store**: each encrypted stream as [encryption.md section 10](encryption.md#10-attachments) makes it, the same bytes a remote store holds, so no plain copy of content is written. The attachment key is in the same file, so content is as readable as the file: protected at rest only when the file is encrypted. Removing an attachment does not erase it, as compaction is not erasure (section 5.8). The parts of a content start at offset 0 and follow on without gaps or overlaps; together they are its first `stored` bytes, and `stored` equals `length` when the device holds it whole. A download (sync.md section 7.10) adds parts as bytes arrive, so a broken one goes on from `stored`.

- **Preparing.** The app gives the size first, so the stream's length is known and the first chunk, which begins with the content's length, can be sealed at once. The add-on reads the content once, encrypting it and writing parts under a new `content` number, in SQLite transactions of its own outside any app transaction, and sets `address` when the last part is written. The put then names that address in the app's transaction. Prepared content that no committed write names is kept until a committed write names it, the app discards it, or the database closes; it is removed when the database opens. A put in a transaction that fails leaves it prepared, so the app can put it again. A prepared attachment is put by one write: a put fails with `invalidValue` when a write of the log names its address, or when a quarantined transaction (section 5.7) may, its body holding the address as the byte string an attachment's value writes it as; the transaction may be taken back.
- **Addresses.** Each row of `cairn_attachment_changes` and `cairn_attachments` keeps the address its attachment names, beside the value, so whether an address is in use, or named by a write of the log, is one lookup in an index, whatever the number of attachments: a device that takes in a transaction with thousands of attachment changes asks it once for each.
- **What the device keeps.** Content is **in use** when an attachment of a `cairn_attachments` row has its address: an attachment a record shows, a version of a conflict, or a base. The device keeps the content it holds that is in use. Content leaves use when the last such row goes; its address then goes into `cairn_unused`, and leaves it if a row names it again. So does, when a transaction commits, every address its writes name that is not in use after it (a put removed or deleted in the same transaction). Content that left use is removed from the device store at once if the remote store holds it (`remote` 1) or no other device can bring it back: in a database that does not sync, and when only writes to local-only collections name it. Other content that left use, the device's only copy for all it knows, stays until it is dropped (sync.md section 7.10), since a write still to come can bring its attachment back. An address stays in `cairn_unused` after its content is removed from the device store until the remote store answers its deletion done, not found or kept as snapshot content (in a database that does not sync, until it is in use again). An address that only writes to local-only collections name was never sent: in a database that syncs, it leaves `cairn_unused` when the device next looks there for dropped content, with no request, and its content with it if the device still holds it. One the remote store marked for later keeps the fingerprint of the keys it was asked under (`asked`).
- **Uploading.** Content with `own` 1 and `remote` 0 that a write in a collection that syncs names is uploaded when the database has a remote store (sync.md section 7.10), whenever that store is set: content prepared before sync was turned on is uploaded once it is. `remote` becomes 1 when an upload ends with the store holding the whole stream. A download's row has `own` 0 and `remote` 1 from its start, since only what the store holds is downloaded: content that leaves use while it downloads leaves the device store at once.
- **Releasing.** `releaseAttachment` removes the parts of content with `remote` 1 and sets `stored` to 0; it does nothing to other content. A store that lost content after it held it is not noticed ([data-model.md section 4.1](data-model.md#41-attachments)).
- **Damaged content.** Content the device holds whole whose bytes it finds are not what the address says (sync.md section 7.10) stays, and that it is damaged is kept in memory, not in the file. Good bytes are downloaded under a new `content` number with `address` NULL and `own` 1, as content being prepared, so what came of a download that never ended is removed when the database opens. Once they are whole and their SHA-256 is the address, one SQLite transaction removes the damaged row and its parts, and gives the new row the address and `remote` 1. If that transaction fails, both rows stay, and it is tried again without a new download (sync.md section 7.10).
- **Tampered content.** A downloaded stream counts as whole only once its SHA-256 is its address: the part that would end it is added only after the whole stream, read back a part at a time, is found to match, and otherwise every part is removed. So the device store never holds a whole stream of wrong bytes, and a read gives bytes only of a whole stream, never of a download in progress. An attachment whose key, size or hash does not fit the stream at its address, or whose stream the device store holds checked (put by this device, or downloaded whole and matching its address) at another length than the attachment's, fails every read with `tampered`; a download not yet whole is not held, whatever length it was begun at, and what is held of one begun at another length than an attachment asks for is replaced once the store gives the first part of a stream of the length asked ([sync.md section 7.10](sync.md#710-attachment-content), [encryption.md section 10](encryption.md#10-attachments)); the device keeps that it failed in memory, not in the file. A stream the device store says it holds whole but whose bytes it cannot give fails the read with `attachmentUnavailable` (`notFound`). A part of another size than 1 to 1,048,576 bytes is damage: the read fails with `storage` before the part's bytes are loaded. While a transaction is quarantined (section 5.7), whose writes may name content, content that left use stays in the device store unless the remote store holds it, and the open and a discard keep prepared content that ended; the first open with no quarantined transaction removes what these rules would have removed, in a database that does not sync.

Deleting the database file deletes its attachment content with it.

## 16. Checklist for implementations

- The derived tables are a function of the log: a rebuild gives the same tables (section 1).
- A database in an older storage format is upgraded on opening, in one transaction; a newer one is refused with `formatTooNew`, untouched (section 4.6).
- Writes to local-only collections are logged under the local id, which is never sent, never in a version vector or a `saw`, and never recorded outside the file (section 4.7).
- A full storage fails with `storageFull`, rolls the transaction back and leaves the database usable (section 4.8).
- Field and collection ids come from walking the full list of schema versions, from version 1 with no gap; `renamedFrom` comes before same-path matching (section 4.3).
- The schema hash is chained over the resolved forms of every version; every transaction carries it. A received transaction under a held version with another hash is refused; one found on moving up is quarantined with its dependents, and the database opens (sections 4.3, 4.4, 5.5 and 5.7).
- A copied or restored database takes a new device id, and so does a copy on the same machine whose write numbers another copy has used (a compare-and-set before each commit); a transaction that reuses write ids with another digest, or comes under the device's own id, is refused with `writeIdReused` (sections 4.5, 5.5 and 5.6).
- One version vector per transaction; a write also saw its own device's earlier writes (section 5.4).
- Transactions are taken in only without gaps, and only when what they saw is held; held-back transactions are not stored. Every check of section 5.5 runs on receipt (section 5.5).
- Log values in deterministic CBOR, checked on receipt; equal values are equal bytes (section 6.1).
- Counter totals as 16 ordered bytes, per device too (sections 6.4 and 8).
- Each write records its delete rule and each change its merge rule; the recorded rules win over the device's schema (sections 5.2 and 5.3).
- Every write but a delete is an edit; an edit keeps a record if any open delete did not see it; the delete rule is chosen from the competing writes, like a merge rule (section 9.3).
- A base that is not one write's value is stored by value (section 8).
- The history setting only hides expired writes from history reads; formats 1 and 2 remove nothing from the log (section 12).
- Attachment changes: an eighth part of a write only when there are any; rules recorded per change; content kept while in use or waiting to upload, removed otherwise (section 15.2).
- Migrations write nothing: writes made under older versions are read in their translated shapes, kept as derived tables; moving to a version with migration steps is one transaction at the end, with batches before it allowed (sections 10 and 13).
