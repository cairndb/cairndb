# Test vectors

Test vectors are test cases written as data, so that every implementation and every language binding runs the same cases. Each file is one case (an encryption vector may hold a table of cases of one kind).

| Folder | Tests | Format |
|---|---|---|
| [`merge/`](merge/) | [merge-rules.md](../merge-rules.md), the merging parts of [data-model.md](../data-model.md), and [migrations.md](../migrations.md) (files `migrate-…`) | [`merge.schema.json`](merge.schema.json) |
| [`query/`](query/) | [query.md](../query.md) | [`query.schema.json`](query.schema.json) |
| [`storage/`](storage/) | the byte-exact rules of [storage.md](../storage.md) (ids, resolved forms and hashes, canonical encodings, value CBOR, canonical JSON, counter totals, the checks on receipt) and the export of [data-model.md](../data-model.md) | [`storage.schema.json`](storage.schema.json) |
| [`encryption/`](encryption/) | [encryption.md](../encryption.md) | [`encryption.schema.json`](encryption.schema.json) |
| [`attachments/`](attachments/) | attachment changes in the log and their merging ([storage.md section 15.2](../storage.md#152-attachments-phase-2), [merge-rules.md section 5.7](../merge-rules.md#57-attachments), [data-model.md section 4.1](../data-model.md#41-attachments)) | [`attachments.schema.json`](attachments.schema.json) |
| [`sync/`](sync/) | [sync.md](../sync.md) | [`sync.schema.json`](sync.schema.json); the fields of each kind are in [`sync/README.md`](sync/README.md) |

## Merge vectors

A merge vector describes devices that write and sync, and the state every device must show at the end.

```json
{
  "id": "keep-both-001",
  "description": "Two devices change the same field to different values: a conflict, showing the later value.",
  "spec": ["merge-rules.md#51-keepboth"],
  "schema": { "version": 1, "collections": { "items": { "primaryKey": "id", "fields": { … } } } },
  "devices": ["A", "B"],
  "steps": [ … ],
  "expect": { "items": { "r1": { … } } }
}
```

### Fields

- `id`: the file name without `.json`: the rule's name and a three-digit number.
- `description`: what the case shows, in one sentence.
- `spec`: the sections the case tests.
- `schema`: the starting schema of every device, in the form of [data-model.md](../data-model.md). A custom rule is written `custom:<name>`.
- `devices`: the devices, named by one capital letter. A test runner gives each one a device id; device ids MUST sort in the same order as the letters (for example, the byte of the letter as the id's first byte).
- `steps`: what happens, in order.
- `expect`: the state that **every** device MUST show after the last step.

### Steps

| Step | Meaning |
|---|---|
| `{"device": "A", "time": 2000, "op": "insert", "collection": "items", "values": {…}}` | Insert a record. `values` holds the primary key and values in the record's shape (nested objects as objects). |
| `… "op": "update", "key": "r1", "values": {"address.city": "Leeds"}` | Change fields. Keys of `values` are field paths. `null` unsets. |
| `… "op": "delete", "key": "r1"` | Delete the record. |
| `… "op": "resolve", "key": "r1", "field": "name", "value": "Tea"` | Resolve a field's conflict. |
| `… "op": "resolveDelete", "key": "r1", "keep": true` | Resolve a delete conflict. |
| `… "op": "add", "key": "r1", "field": "stock", "amount": -2` | Add to a counter. |
| `… "op": "setAdd"` or `"setRemove", "key": "r1", "field": "tags", "value": "a"` | Add a value to a set, or remove it. |
| `… "op": "textInsert", "key": "r1", "field": "notes", "index": 6, "text": "big "` | Insert text at a position (in code points). |
| `… "op": "textDelete", "key": "r1", "field": "notes", "index": 2, "length": 2` | Delete text. |
| `{"device": "A", "op": "migrate", "schema": {…}}` | Move the device to the next schema version. `renamedFrom` on a field marks a rename; `migrate` on a collection gives its migration steps (below). |
| `{"sync": ["A", "B"]}` | The listed devices exchange every write any of them holds. |
| `{"check": ["B"], "expect": {…}}` | The listed devices MUST show this state now. |

- `time` is the device's own clock at the write, in milliseconds. It is the *now* of [merge-rules.md section 3.2](../merge-rules.md#32-hybrid-logical-clock); the write's clock reading follows from it.
- A write step with `expectError` MUST fail with that error, and MUST write nothing.

### Expected state

`expect` maps collection names to records by key. A record the device holds that is not listed MUST NOT exist (it is deleted or was never made).

| Field | Meaning |
|---|---|
| `exists` | `false` for a deleted record. Defaults to `true`. |
| `values` | Every field that has a value, provisional values included, in the record's shape. Fields with no value are left out. A set is always listed, empty or not. |
| `valuesOneOf` | Instead of `values`, where the spec allows several results (concurrent text inserts at one place). The device MUST show exactly one of them; all devices MUST show the same one. |
| `conflicts` | Open field conflicts, by field path: `base` (`null` if absent) and `versions` in write order, each with `value` (`null` for unset), `device` and `time` (the *wall* part of the clock reading). Left out if there are none. |
| `deleteConflict` | An open delete conflict: the deleting `device` and `time`. Left out if there is none. |

Counters with a `scale` above 0 are written as decimal strings with exactly that many decimal places (`"12.05"`); other counters as integers.

### Test functions

Vectors that test custom rules use functions every test runner MUST provide:

| Name | Result |
|---|---|
| `test.max` | The greatest of the versions' values (numbers). |
| `test.fail` | Always fails. |
| `test.none` | No value (`null`). |

### Migration steps

A collection in a `migrate` step's schema MAY have a `migrate` list ([migrations.md section 3](../migrations.md#3-declaring-a-migration)). Vectors use only built-in steps, whose results [migrations.md section 3.3](../migrations.md#33-built-in-steps) defines exactly, so every language runs them the same way. Custom functions and their examples are tested per binding.

- **A value step** is `{"from": [...], "set": {"<output path>": <expression>, …}}`.
- **A delete step** is `{"from": [...], "deleteIf": {"<path>": <value>, …}}`.

Expressions: `copy`, `value`, `split`, `join`, `concat`, `trim`, `lower`, `upper` and `number`, as in [migrations.md section 3.3](../migrations.md#33-built-in-steps).

### Checks

Every vector MUST be valid against [`merge.schema.json`](merge.schema.json) (JSON Schema 2020-12).

### Not covered here

- Generated keys: they are random. The format rule is in [data-model.md section 5](../data-model.md#5-primary-keys).
- Value validation errors (`invalidValue`, `required`, `counterOverflow`) and rejected schema changes: these are local checks, tested per binding. The storage vectors cover the value refusals every binding shares.
- The history setting: it only limits what history reads return, and format 1 removes nothing from the log ([data-model.md section 8.2](../data-model.md#82-how-long-it-is-kept), [ADR 0009](../../decisions/0009-format-1-keeps-the-whole-log.md)). Merge vectors check merged state, not history reads.
- Readings beyond the clock ceiling ([merge-rules.md section 3.2](../merge-rules.md#32-hybrid-logical-clock)): an honest device gets there only after 2³² writes in one millisecond at the ceiling, and a merge vector cannot send a reading of its own. The storage vector `clock-001` sends such readings as received entries. Nor can a vector make two writes of one device with the same reading, which the write-number tie-break of section 3.3 decides between.
- The `text` vectors (`text-001` to `text-004`) describe collaborative text, which is not offered yet ([data-model.md section 6.2](../data-model.md#62-types)): a schema with a `text` field is refused today. Runners skip them until `text` fields are offered.

## Query vectors

A query vector sets up a device, runs one query on it, and gives the result the device MUST return. A live vector then makes more writes and gives the update the subscriber MUST receive after each.

```json
{
  "id": "where-001",
  "description": "A plain value is shorthand for $eq.",
  "spec": ["query.md#31-the-where-object"],
  "dataset": "products",
  "read": "find",
  "collection": "products",
  "query": { "where": { "category": "tea" } },
  "expect": { "keys": ["p01", "p02", "p09", "p12"] }
}
```

### Fields

- `id`, `description`, `spec`: as for merge vectors.
- **Setup**, one of:
  - `dataset`: the name of a file in [`query/datasets/`](query/datasets/). Device `A` inserts its records in the listed order, each in its own transaction, at times 1000, 2000, 3000 and so on. If `devices` lists more devices, they then sync. `steps`, if given, run after that.
  - `schema`, `devices` and `steps`: as for merge vectors.
- `options`: database options. `requireIndex` is the only one so far ([query.md section 10.3](../query.md#103-queries-with-no-usable-index)).
- `read`: `find`, `findOne` or `count`.
- `collection` and `query`: the query, in the form of [query.md](../query.md). It runs on the first device in `devices` (`A` for a dataset).
- `expect`: the result (below).
- `live`: optional. The query is subscribed instead of run once; `expect` is the first result. Then each entry's `step` runs (a step in the merge vector form), and its `expect` is the last update the subscriber MUST have received after that step, or `null` if it MUST have received none.

Datasets hold a `name`, a `schema` (the merge vector form, plus `indexes` per collection) and `records`: a list of records per collection, in the record's shape.

The `products` dataset has a `text` field, `description`, queried only with `$contains`. Until `text` fields are offered ([data-model.md section 6.2](../data-model.md#62-types)), a runner declares that field as a `string`: queries read a `text` field's current content as a string ([query.md section 4.1](../query.md#41-strings)), so the results are the same.

### Results

| Result | Meaning |
|---|---|
| `{"keys": [...]}` | The primary keys of the records returned, in order. For `findOne`, one key or none. |
| `{"records": [...]}` | The records returned, in order, with exactly the values listed (used with `select`). |
| `{"count": n}` | The number `count` returns. |
| `{"error": "..."}` | The read MUST fail with this error. |

Values are written as in merge vectors: scaled counters as decimal strings with exactly the scale's decimal places. Runners MUST read whole JSON numbers exactly, beyond 2⁵³ too (vector `error-015` uses 2⁵³ + 1); in JavaScript, for example, with a parser that keeps them as `bigint`.

### Checks

Every query vector and dataset MUST be valid against [`query.schema.json`](query.schema.json) (JSON Schema 2020-12). It refers to definitions in `merge.schema.json`, so a validator needs both files.

## Storage vectors

A storage vector opens one device with a list of schema versions and checks, byte for byte, what [storage.md](../storage.md) fixes: the ids and hashes the list gives, the canonical encoding of the device's transactions, the values inside them, what the device takes in or refuses from other devices, and its exports. Two implementations that differ by one byte here would refuse each other's transactions, so every core and binding runs them. Their bytes were worked out by an implementation of these rules written apart from the Rust core, and their CBOR was read back with a second CBOR library. A new case is written in the same form, by hand or with any tool, and every runner MUST agree with it.

```json
{
  "id": "entry-001",
  "description": "Local transactions of every kind of write, in their canonical encoding and digest: …",
  "spec": ["storage.md#56-canonical-encoding-and-digest"],
  "schemas": [{ "version": 1, "collections": { … } }],
  "device": "41000000000000000000000000000000",
  "steps": [
    {
      "time": 1000,
      "transaction": [{ "op": "insert", "collection": "items", "values": { "id": "r1", "name": "Tea" } }],
      "expect": { "entry": "86504100…", "digest": "…" }
    }
  ]
}
```

### Fields

- `id`, `description`, `spec`: as for merge vectors.
- `schemas`: every schema version the app gives, oldest first, in the form of [data-model.md](../data-model.md) (with `local`, `history`, `indexes` and `migrate` where a version has them). The runner opens one device with them, named `test`, with a clock it sets. Its device id starts with the byte of `A`, as in merge vectors.
- `open`: instead of `device` and `steps`: opening with `schemas` MUST fail with this error.
- `device`: the device id the vector writes in place of the device's own: in an expected entry, the 16 bytes after the first two (the array's head and the id's) are the device's id, and a runner compares the entry with them replaced by `device`. Entries from other devices never name it.
- `forms`: for each version, its resolved form as stored (`resolved`, canonical JSON), the form without each collection's `history` and `indexes` that is hashed (`hashed`), and the chained hash (`hash`), [storage.md section 4.3](../storage.md#43-schema-versions-and-ids).
- `ids`: the collection id and field ids of the newest version, by collection name and field path, collections and fields that version removed left out.
- `steps`: what happens, in order (below). After each one the record tables MUST equal what the log gives.

Byte strings are lower-case hexadecimal. A long one is written as `{"parts": [...]}`: its parts in order, each hexadecimal or `{"byte": "61", "times": 1048576}`, a run of one byte.

### Steps

| Step | Meaning |
|---|---|
| `{"time": 1000, "transaction": [writes], "expect": {"entry": …, "digest": …}}` | Sets the clock and makes the writes as one transaction. Writes are in the merge vector form (`op`, `collection`, `key`, `values`, `field`, `amount`, `value`, `keep`). The device MUST then hold one more entry, the vector's bytes (with `device` in place of its id), whose SHA-256 is `digest`. `digest` checks the vector itself. |
| `… "expect": {"error": "invalidValue"}` | The transaction MUST fail with this error and add no entry. |
| `{"receive": [entries], "expect": {"applied": 1, "alreadyHeld": 0, "heldBack": 0, "refused": [{"index": 0, "error": "invalidEncoding"}]}}` | Takes in the entries as if another device sent them, in one call. The counts and the refused entries, by their place in the list, MUST be these. |
| `{"export": {}, "expect": [lines]}` | Exports every collection (or `{"collections": [...]}`, those). The text MUST be the lines, each ended by a line feed. |
| `{"import": {"lines": [lines], "onExisting": "replace"}, "expect": {"records": 1, "replaced": 1, "skipped": 0}}` | Imports the lines, each ended by a line feed (or `"text": "…"`, the input as it is), with `onExisting` (`fail` when left out) and `maxLineBytes` (4 MiB when left out). The counts of records inserted, replaced and skipped MUST be these; or, with `"expect": {"error": "exists", "line": 3}`, the import MUST fail with this error, its message naming the line (`line 3: …`), and store nothing. |
| `{"column": {"collection": "c", "key": "big", "field": "n"}, "expect": {"blob": "…"}}` | The record column of that field in the database file MUST hold these bytes (`blob`) or this text (`text`). |
| `{"snapshot": {"<device id>": 3}, "expect": {"content": "…"}}` | The snapshot content at that frontier ([storage.md section 5.9](../storage.md#59-snapshot-content)) MUST be these bytes. A new, empty database that loads it MUST hold the frontier as its version vector and show the same records. |
| `{"load": "…", "expect": {"error": "invalidEncoding"}}` | A new, empty database MUST refuse to load this content with this error, and stay empty. |
| `{"take": "<new id>", "from": {"<device id>": 1}, "expect": {"entries": [entries], "lines": [lines]}}` | The device takes this id, and the transactions above the numbers in `from` move under it ([storage.md section 15.1](../storage.md#151-tables-for-sync-and-encryption-phase-2), "Taking a device id"). The entries under its id MUST then be these bytes (with `device` in place of the id it had), and an export with conflicts these lines. |
| `{"restart": "…", "expect": {"entries": [entries], "lines": [lines]}}` | The device starts again from this content ([storage.md section 5.9](../storage.md#59-snapshot-content), "Starting again"). The entries under its id and the export MUST be these, as for `take`. |

`note`, where given, says what a step tests. In `values`, `{"$bytes": "00ff"}` is a `bytes` value and `{"$repeat": "a", "times": 1048577}` a string of the text repeated; whole numbers MUST be read exactly, as for query vectors.

A runner that cannot read the database file, such as a binding's, skips `forms`, `ids` and `column` steps, and one whose API has no snapshots skips `snapshot`, `load`, `take` and `restart` steps; it says how many it skipped, and the core's runner makes them. A binding's runner still checks every hash and id through the entries: a transaction under another hash is refused, and the record a received entry makes shows each field by its id. `schema-003` and `schema-004` each take in one entry made under the hash they share.

Not covered here: a received `saw` that names the receiving device (its id differs between runners), and a local write of NaN or an infinity (JSON cannot write them; the core's own tests cover them).

| Files | What they test |
|---|---|
| `schema-001` to `schema-004` | Ids, resolved forms and chained hashes of one version and of a chain with renames, removals, a collection added again and migration steps; two spellings of one version with one hash. |
| `schema-005` to `schema-008` | Lists of versions refused with `invalidSchema`. |
| `entry-001` | The canonical encoding and digest of every kind of write, clock readings in a transaction and behind a received one, `saw` with two devices. |
| `values-001`, `values-002` | Values of every type in deterministic CBOR and in exports; values a write refuses. |
| `received-001`, `received-002` | Received transactions refused for their encoding (check 1), schema (check 2) or values (check 3), and some that are taken in. |
| `received-003`, `received-004` | Transactions no honest device makes that are taken in all the same, and translated: a clock that went back, and a `saw` that leaves out what a write it names had seen. |
| `clock-001` | Ranges of clock readings and the ceiling, on receipt. |
| `size-001` | The largest transaction on receipt and the largest an app may write. |
| `export-001`, `counter-001` | Canonical JSON in exports and array columns; counter totals as 16-byte columns and exact decimals. |
| `export-002` | An export with conflicts. |
| `import-001` | What an import does with a key the database holds: `fail`, `skip` and `replace`. |
| `import-002` | Line ends, blank lines, a skipped line's values, `maxLineBytes` and its value count, and a replaced counter difference beyond 64 bits. |
| `snapshot-001` | A snapshot's content, and contents refused whole. |
| `take-001`, `restart-001` | Transactions never sent: moved under the id of new keys, and kept byte for byte when the device starts again from a snapshot with newer edits. |

### Checks

Every storage vector MUST be valid against [`storage.schema.json`](storage.schema.json) (JSON Schema 2020-12). It refers to definitions in `merge.schema.json`, so a validator needs both files.

## Encryption vectors

An encryption vector gives the inputs and outputs of one object of [encryption.md](../encryption.md), byte for byte. Every input that is random in use (keys, nonces, seeds, X-Wing's 64 bytes of encapsulation randomness) is given, so an implementation that takes its randomness from the test reproduces every output exactly.

```json
{
  "id": "seal-001",
  "description": "The committed seal: ...",
  "spec": ["encryption.md#42-the-committed-seal"],
  "kind": "seal",
  "seal": { "key": "…", "nonce": "…", "aad": "…", "plaintext": "…", "sealed": "…" },
  "open": [ { "key": "…", "aad": "…", "sealed": "…", "expect": { "error": "commitment" } } ]
}
```

### Fields

- `id`, `description`, `spec`: as for merge vectors.
- `kind`: what the vector tests, which decides its other fields.
- Byte strings are lower-case hexadecimal. Numbers are JSON numbers.
- `expect` holds the result: the output, or `{"error": "<name>"}` with an error of [encryption.md section 12](../encryption.md#12-errors) (or `storage`, `formatTooNew`, `invalidValue`), or, for opening a sealed object, `"commitment"` (the commitment did not match) or `"tag"` (it matched, the tag did not).

| Kind | Files | What a runner does |
|---|---|---|
| `derive` | `derive-001` | Runs `derive` (section 3) for each case and compares `output`. |
| `padding` | `padding-001` | Computes `padme` and the padded length with the default and a larger minimum (section 4.4). |
| `seal` | `seal-001` | Seals with the given nonce and compares; opens each case and compares the result (section 4.2). |
| `page`, `walFrame` | `page-001`, `page-002`, `wal-001` | Derives the page key, builds the associated data, seals the plain page or frame with the given nonce and compares `disk`; checks that another page number, frame index or salts fail (sections 5.3 and 5.4). |
| `header` | `header-001` | Builds the 100-byte header for each page size (section 5.5). |
| `keyFile` | `keyfile-001` | Builds both copies of the key file from the inputs and compares `file`; opens it with each slot and with the file key (sections 5.1 and 5.2). |
| `keyFileOpen` | `keyfile-002` | Changes the bytes of the named key file as each case says (`flip`: XOR 0x01 at these offsets; `set`: write these bytes at an offset; `truncate`: cut the file to this length), opens it as `unlock` (a slot's secret) or `fileKey` says, and compares the result: an error, or the sequence number and copy it opened from, and, where `needsRepair` is given, whether a copy must be rewritten. |
| `identity` | `recovery-001`, `recovery-002` | Turns the root into words and back, derives the 32-byte root and the identity's seeds, public keys and fingerprint (section 6). |
| `words` | `recovery-003` | Reads each string of words back into a root, or fails as `expect` says (section 6.1). |
| `signature` | `signature-001` | Verifies each case with the signer's ML-DSA-65 public key and the context string, and compares `valid`; re-signs the valid case with deterministic ML-DSA and compares (section 7). |
| `grant` | `grant-001` | Builds the header, encapsulates with `eseed`, exports the grant key, seals, signs and compares each step; opens the grant with the recipient's seed (section 8). |
| `batch` | `batch-001`, `batch-002` | Builds the content and the payload (compression 0), the signed message, hash, signature, body, padding and sealed object and compares them; opens the object and reads the transactions back (section 9). The transactions are opaque bytes standing for canonical encodings. |
| `attachment` | `attachment-001`, `attachment-002` | Builds the header and chunks of the content (byte `i` is `i` mod 251) and compares the tags, length, address and, when given, the whole ciphertext (section 10). |
| `batchOpen` | `batch-003`, `batch-004` | Takes in each sealed batch as [encryption.md section 9.4](../encryption.md#94-taking-in-a-batch) steps 1 to 6 say, for a device that holds batch 1 (hash `heldPrevious`) and has the device id bound to `boundTo`; compares `{"accepted": true}`, with the `transactions` in hexadecimal where they are given, or the error. The payloads of `batch-004` are compressed (section 4.6). |
| `grantOpen` | `grant-002` | Opens each grant as the recipient, checking it against the epoch's `keyCheck` (section 8.3); compares the database key or the error. |
| `attachmentOpen` | `attachment-003` | Rebuilds the named attachment, applies the edit (`dropLastChunk`, `swapChunks`, `repeatLastChunk`, `flip`: XOR 0x01 at offsets of the encrypted bytes; or a metadata `contentHash` or `size` to check against), decrypts it (section 10) and compares the content length or the error. |

### Checks

Every encryption vector MUST be valid against [`encryption.schema.json`](encryption.schema.json) (JSON Schema 2020-12).

## Attachment vectors

Attachments come with the attachments add-on (phase 2). Their vectors have three forms, told apart by the file name.

- **`encoding-NNN`**: local transactions that put and remove attachments, in the storage vector form (section "Storage vectors"), with the encodings and digests they MUST give. `canonical` and `schemaHash` are the resolved form, written as the hash's input, and the chained hash of the schema, which names `attachments` (storage.md section 4.3). `contents` names each content a step puts: its bytes (`pattern` and `length`, as in the encryption vectors), and the attachment key and nonce prefix the runner MUST use in place of random ones, through a hook that only test builds have, so the address comes out as given; `encryption` names the encryption vector with the same stream. `manifests` gives each attachment's CBOR as the log holds it. A write step may put attachments with an insert (`attachments`, by id), or with `putAttachment` and `removeAttachment`.
- **`received-NNN`**: transactions the device receives, in the form of the storage vectors' `receive` steps, each with a `note` saying what it tests. Refusals give the check's error.
- **`merge-NNN`**: devices that write and sync, in the merge vector form (section "Merge vectors"), with these steps and expected fields added:

| Step or field | Meaning |
|---|---|
| `… "op": "insert", "attachments": {"photo": {"mediaType": "image/png", "content": "v1"}}` | An insert that puts attachments. |
| `… "op": "putAttachment", "key": "r1", "id": "photo", "mediaType": "image/png", "content": "v2"` | Put an attachment. `content` stands for its bytes: the UTF-8 of the string. The runner picks keys and nonces at random. |
| `… "op": "removeAttachment", "key": "r1", "id": "photo"` | Remove an attachment. |
| `… "op": "resolveAttachment", "key": "r1", "id": "photo", "value": {…}` or `null` | Resolve an attachment's conflict, with an attachment or none. |
| `attachments` | In an expected record: the attachments it shows, by id, each with `mediaType` and `content`. Left out when there are none. |
| `attachmentConflicts` | In an expected record: open attachment conflicts, by id: `base` (`null` if none) and `versions` in write order, each with `value` (an attachment, or `null` for a removal), `device` and `time`. Left out when there are none. |

Two attachments are the same in an expected state when their media types and contents are; keys and addresses are not compared.

### Checks

The core's runner (`crates/cairndb-core/tests/attachment_vectors.rs`) runs every attachment vector natively. It makes each attachment as the add-on would, from the content's hash, the vector's key and address or unique ones, and the stream length of the default padding minimum. The JavaScript package's runner (`bindings/js/test/vectors/attachments.ts`) runs every one in WebAssembly, in Node and in browsers, through the package's own calls: it takes no key, so for `encoding-NNN` it compares every byte of the entries but the keys and addresses of the puts, and takes the vector's own entries in on another device. The core's merge and storage runners do not read this folder. The streams themselves are tested by the encryption vectors `attachment-001` to `attachment-003`.
