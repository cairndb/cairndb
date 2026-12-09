# Data model

- **Status:** draft (phase 0)
- **Covers:** databases, collections, schemas, records, keys, field types, deletion, history, schema changes.
- **Related:** [merge-rules.md](merge-rules.md) (what happens when devices change the same data), [migrations.md](migrations.md) (transforming records when the schema changes), [ADR 0005](../decisions/0005-field-merge-rules.md).

The key words MUST, MUST NOT, SHOULD, SHOULD NOT and MAY are used as described in [RFC 2119](https://www.rfc-editor.org/rfc/rfc2119). Each rule that can be tested has a case in [`vectors/merge/`](vectors/merge/).

## 1. Terms

- **Device:** one copy of a database on one machine, with its own **device id**: 16 random bytes, chosen once when the copy is created. Device ids are compared byte by byte.
- **Author:** the person who made a change. Without the shared spaces add-on, the author is unknown (`null`).
- **Write:** one change made on one device: an insert, a change to fields, a delete, or a conflict resolution.
- **Sync:** two devices exchange the writes the other lacks. The order in which writes arrive MUST NOT change the result.

## 2. Database

A database holds collections. It has:

- a **name**: 1 to 64 characters from `a-z`, `0-9`, `-` and `_`, starting with a letter;
- a **schema version**: a whole number, starting at 1, raised by every schema change (section 9);
- an optional default **merge rule** (`conflicts`) for its collections.

## 3. Collection

A collection holds records of one shape. It has:

- a **name**: 1 to 64 characters from `a-z`, `A-Z`, `0-9` and `_`, starting with a letter, unique in the database;
- a **primary key** field (section 5);
- **fields** (section 6);
- an optional default merge rule (`conflicts`) for its fields;
- a **delete rule** (`onDelete`): `keepBoth` (the default), `editWins` or `deleteWins` ([merge-rules.md section 8](merge-rules.md#8-deleted-on-one-device-edited-on-another));
- a **history** setting (section 8);
- optional **indexes** (`indexes`), lists of field paths that queries use ([query.md section 10](query.md#10-indexes)).

A schema that breaks a rule of this document or of [query.md section 10.1](query.md#101-declaring-indexes), such as a name, type, primary key or index that is not allowed, MUST be rejected with `invalidSchema`, and nothing in it is applied. A change from one valid schema to another that section 9 does not allow fails with `schemaChangeNotAllowed` instead.

## 4. Record

A record is one entry in a collection: a primary key and a value for each field that is set.

- A field that is not set has no value. Reading it gives the language's "absent" value (`undefined` in JavaScript, `nil` in Swift, `null` in Kotlin).
- Writing `null` to an optional field unsets it. Absent and `null` are the same thing in CairnDB.
- Counters and sets always have a value: a counter starts at 0, and a set with nothing in it reads as an empty list.
- A record MAY hold values for fields the device's schema does not know (written by a device with a newer schema). The device MUST keep and pass on those values unchanged, and MUST NOT show them to the app (section 9.4).

## 5. Primary keys

Every collection names one field as its primary key. That field MUST have type `string`.

- A key is 1 to 512 bytes of UTF-8, without U+0000, like every string (section 6.2). Keys are compared byte by byte.
- A key never changes. To "rename" a record, insert a new one and delete the old one.
- **Chosen by the app:** an insert that gives the key uses it.
- **Generated:** an insert that leaves the key out gets a new [UUIDv7](https://www.rfc-editor.org/rfc/rfc9562#section-5.7), written in lower case with hyphens (`0193b0d2-8f4e-7c3a-9d21-5e6f7a8b9c0d`). UUIDv7 values start with the time, so records created close together sit close together in indexes. Implementations MUST use a cryptographically secure random source for the random part.
- An insert MUST fail with `exists` if the device already holds a live record with that key.
- Two devices that insert the same key without seeing each other's insert do not fail: their values merge field by field, as concurrent writes ([merge-rules.md section 9](merge-rules.md#9-inserts)). Apps that want separate records SHOULD let CairnDB generate keys.

## 6. Fields

### 6.1 Declaring a field

Each field has a **name**, a **type**, and these optional settings:

| Setting | Meaning | Default |
|---|---|---|
| `required` | The field MUST have a value. Inserts without it fail with `required`; writes that unset it fail with `required`. | `false` |
| `default` | Value used when an insert leaves the field out. | none |
| `conflicts` | Merge rule for this field ([merge-rules.md](merge-rules.md)). | the collection's, then the database's, then `keepBoth` |

Field names: 1 to 64 characters from `a-z`, `A-Z`, `0-9` and `_`, starting with a letter. A **field path** names a field inside nested objects with dots: `address.city`.

Every field also has a **field id**, fixed when the field is added and never changed, not even by a rename. Implementations MUST store values by field id, not by name (section 9.3). The field id is internal; apps use names.

### 6.2 Types

| Type | Values | Notes |
|---|---|---|
| `string` | Unicode text, UTF-8, at most 1 MiB, without U+0000 | Not normalised: CairnDB stores exactly what the app gives. A string with U+0000 (the null character) is rejected with `invalidValue`, because many platforms end a string there. |
| `number` | 64-bit floating point | MUST be finite. `-0` is stored as `0`. |
| `integer` | whole numbers from −2⁶³ to 2⁶³−1 | |
| `boolean` | `true` or `false` | |
| `date` | a moment in time, in milliseconds since 1970-01-01T00:00:00Z, as a 64-bit integer | No time zone is stored. |
| `bytes` | up to 1 MiB of binary data | |
| `object` | nested fields, declared with their own types | Each nested field has its own merge rule (section 6.3). |
| `array` | an ordered list of values of one declared item type | Replaced as a whole, or merged as a set (section 6.4). |
| `text` | collaborative text | Always merged with the `text` rule. |
| `counter` | a whole number changed only by adding and subtracting | Always merged with the `counter` rule (section 6.5). |

Values that do not fit the type MUST be rejected with `invalidValue`, and the write MUST NOT happen.

Files are not a field type. They are attachments, which belong to a record and come with the attachments add-on ([ADR 0008](../decisions/0008-attachments.md)).

### 6.3 Nested objects

An `object` field declares its own fields. Each nested field is merged on its own, with its own rule: two devices that change `address.city` and `address.street` do not conflict.

A nested field takes its rule from, in order: its own `conflicts`, the `conflicts` of the enclosing object fields (innermost first), the collection, the database, then `keepBoth`.

Objects MAY be nested up to 8 levels deep.

### 6.4 Arrays

An `array` field holds a list of values of its declared `items` type. The `items` type MUST be one of `string`, `number`, `integer`, `boolean`, `date` or `bytes`: arrays of objects, arrays, counters or `text` are not allowed. An array is merged in one of two ways:

- **As one value** (the rule `keepBoth`, `lastWins` or custom): a change replaces the whole list. Use this for lists whose order matters and which one person edits at a time.
- **As a set** (the rule `set`): the list is unordered and holds each value at most once. Devices add and remove single values. The `items` type MUST then be `string` or `integer`. A set is read in a fixed order: strings by their UTF-8 bytes, integers from smallest to largest.

### 6.5 Counters

A `counter` field holds a whole number that devices change by adding or subtracting an amount. It never conflicts: all additions count.

- A counter MAY declare a `scale` from 0 to 9 (default 0). With scale *s*, the stored whole number counts units of 10⁻ˢ: with scale 2, the stored value 1250 means 12.50. This gives exact decimal amounts, such as money, without floating point.
- Bindings MUST accept and return scaled counters exactly: as a decimal string or the language's exact decimal type, never as a floating-point number. An amount with more decimal places than the scale MUST be rejected with `invalidValue`.
- An insert's value for a counter counts as an addition from zero.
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

A write made under an older schema version is shown as a migration translates it, if one does ([migrations.md section 6](migrations.md#6-history)).

History is part of the record: it syncs with it, and every device that holds the same writes and runs the same schema version holds the same entries. History reads return those that the record's history setting keeps (section 8.2).

### 8.2 How long it is kept

| Setting | Keeps |
|---|---|
| `history: { days: n }` | entries whose time is at most *n* days before the device's current time |
| `history: { changes: n }` | the *n* most recent writes per record, with all their changes |
| `history: "forever"` | all entries |
| `history: "off"` | nothing |

The default is `{ days: 90 }`.

The setting decides what history reads return. Entries it does not keep are **expired**: history reads leave them out. Merging may still need an expired entry, because a write made at the same time on another device can arrive later, so the setting does not remove anything from storage. [storage.md section 12](storage.md#12-history) says when entries may be removed: in format 1, never. Removal comes with the sync protocol in phase 2, and only for entries that no write still to arrive can need ([ADR 0009](../decisions/0009-format-1-keeps-the-whole-log.md)). Whatever the setting, the values an open conflict refers to (its base and its versions, [merge-rules.md section 6](merge-rules.md#6-conflicts)) stay readable through the conflict until it is resolved.

### 8.3 Restoring a value

Restoring writes an old value again as a new, ordinary write. It does not undo later writes or rewrite history. Like any write, it can conflict with a concurrent write on another device.

## 9. Schema changes

The schema is versioned. Each change raises the database's schema version by one. Devices MAY run different schema versions at the same time; sync MUST still work between them.

The changes in section 9.1 need no change to data. A version MAY also transform records written under the version before it, with a migration (section 9.5).

### 9.1 Allowed changes

| Change | Rule |
|---|---|
| Add a field | The field MUST be optional or have a `default`. Records that existed before read the default, or have no value. |
| Remove a field | Values stay stored, so devices on older versions keep working, but are no longer shown. The field id MUST NOT be reused. |
| Rename a field | Changes the name only; the field id stays (section 9.3). |
| Change a merge rule | Allowed between `keepBoth`, `lastWins` and custom rules (section 9.2). |
| Change `onDelete` or `history` | Allowed. A changed `history` applies to all the record's writes once the device runs the new version. `onDelete` is chosen per record from the competing writes, as in section 9.2. |
| Change a field's `default` | Allowed. Inserts under the new version use the new default, and a field with no write in a record's current life shows the default of the device's version. The base of a conflict that is a default keeps the default of the oldest version among those the competing writes were made under, stored by value ([storage.md section 8](storage.md#8-conflicts-and-counter-totals)). |
| Add or remove a collection | Allowed. A removed collection's records stay stored, as for a removed field. |
| Add or remove an index | Allowed. Changes no data, and does not affect other devices ([query.md section 10.1](query.md#101-declaring-indexes)). |

These changes MUST be rejected with `schemaChangeNotAllowed`:

- changing a field's type;
- making an optional field required;
- changing a field's rule to or from `text`, `counter` or `set`, which are bound to how the data is stored. Add a new field and move the data instead;
- changing the primary key field.

To change a field's type, add a new field and fill it from the old one with a migration (section 9.5). A migration cannot fill a counter or a set ([migrations.md section 8](migrations.md#8-limits)); the app moves such data with ordinary writes.

### 9.2 Changing a merge rule

Every write records the schema version it was made under, and the rules that version gave it: the merge rule of each field it sets, and the collection's `onDelete`. A device uses these recorded rules, never its own schema's, so it can merge writes made under a version it does not have ([storage.md section 5](storage.md#5-the-change-log)). When competing writes were made under different rules:

1. if any of them was made under `keepBoth`, `keepBoth` applies;
2. otherwise, the rule of the newest schema version among them applies.

The delete rule `onDelete` is chosen the same way, from the open deletes and the edits they did not see ([merge-rules.md section 8.1](merge-rules.md#81-several-deletes-and-what-counts-as-an-edit), [storage.md section 9.3](storage.md#93-computing-a-record-from-the-log)): if any of them recorded `keepBoth`, `keepBoth` applies; otherwise the `onDelete` recorded under the newest version among them.

So a conflict that was open before the change stays open until someone resolves it, and a device still on an older version never makes a change win quietly where the newer schema says "keep both".

### 9.3 Renaming a field

Values are stored by field id, so a rename moves nothing. A device on an older version writes the field under its old name; a device on the newer version reads the same value under the new name.

### 9.4 Devices on different versions

- A device MUST keep values for field ids its schema does not know, and MUST pass them on unchanged when it syncs.
- A device MUST NOT show those values to the app, and MUST NOT let the app write them.
- A device MUST accept writes made under a newer schema version for fields it knows, and merge them by the rules in section 9.2, using the merge rule and delete rule each write records.
- Writes to fields a device does not know still count as edits when a record is deleted at the same time ([merge-rules.md section 8.1](merge-rules.md#81-several-deletes-and-what-counts-as-an-edit)).
- A device MAY ask the app to upgrade when it sees writes from a newer schema version.

### 9.5 Transforming data

A collection in a schema version MAY have a `migrate` list: steps that set fields from the record as it was in the version before, or delete records the new version does not keep. A migration never writes. Each device reads the writes made under older versions as the migration translates them, including writes that arrive after it moved up, so devices agree and nothing that was written at the same time is lost. [migrations.md](migrations.md) has the rules.
