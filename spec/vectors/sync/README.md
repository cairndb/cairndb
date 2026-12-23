# Sync vectors

Test cases for [sync.md](../../sync.md). Each file is one JSON object with `id` (the file name), `description`, `spec` (the sections it tests) and `kind`, which says what else it holds. Every file is valid against [`sync.schema.json`](../sync.schema.json).

- Bytes are lower-case hexadecimal strings. Messages hold no text strings, so in a CBOR value written as JSON (`value`, `body`, `content`) every string is a byte string, and so is every map key.
- Signatures are placeholders (3,373 zero bytes): these vectors test layouts, hashes and rules, not signing, which encryption.md's vectors test. A runner treats every signature as valid.
- Keys are filler bytes of the right lengths; fingerprints are computed from them as encryption.md section 4.3 says.

## Kinds

| Kind | Files | A runner MUST |
|---|---|---|
| `messages` | `message-001` to `message-005` | For each case, encode `value` and get exactly `cbor`, and decode `cbor` and get `value`. `fields` names the items; `diagnostic` is the same value in [RFC 8949 section 8](https://www.rfc-editor.org/rfc/rfc8949#section-8) notation. |
| `invalidMessages` | `message-006` | Refuse every `cbor` as `malformed`. `why` says what is wrong. |
| `entries` | `entry-001` | Build `bodyCbor` from `body`, the signed message from it, the `hash` (SHA-256 of the signed message), and the `entry` with the placeholder signature; derive `deviceIdB` from B's fingerprint. |
| `invalidEntries` | `entry-002` | Give each `entry` to a device that holds no entry yet and knows the database's `syncId` and the `identity` fingerprint (sync.md 6.2); it MUST refuse it with `error` before it needs any key of the list, whatever its signature. `why` says what is wrong. |
| `deviceList` | `devicelist-001` to `devicelist-035` | Add each step's entries to a set (in any order) and compute the state (sync.md 6.2 to 6.5, and 8.4 for snapshots); it MUST equal `expect`. |
| `relayBatches` | `relay-001` | Starting from an empty store with the device list described by `list` and the relay limits in `limits`, give each batch in `steps` to `putBatches` in order and return `expect`. |
| `relayEntries` | `relay-002` | Give each entry in `steps` to a relay in order; it MUST store it (`stored`) or refuse it with the error named. Entries named in `missing` are never sent. A step with `withinRaceWindow` arrives less than the race window after the relay stored its signer's removal (6.7). |
| `stability` | `stability-001` to `stability-003` | From the current devices, their own device ids, the removed devices' cut-offs and every report's `held` (numbers only), compute the highest stable batch of each device id (sync.md 8.2). |
| `snapshot` | `snapshot-001` | For each case, build `bodyCbor` from `body`, the `signedMessage` from it, and the `header` with the placeholder signature; derive `snapshotKey` from `databaseKey`, `syncId`, the epoch and the snapshot id (sync.md 8.4). |
| `snapshotContent` | `snapshot-004` | For each case, read `stream`, the decrypted stream of a snapshot, as `compression` says, with `contentSize` bytes of content: the SHA-256 of the content MUST be `contentDigest`, or it is refused with `error` (sync.md 8.4). |
| `lateTransactions` | `snapshot-002` | For each case, say whether a transaction of `device` with first write number `first` and `saw` is late under `frontier`, given as each device id's last write number (sync.md 8.4). |
| `invalidSnapshots` | `snapshot-003` | Refuse every `header` with `error`, whatever its signature (sync.md 8.4). `why` says what is wrong. |
| `report` | `report-001` | Build `contentCbor`, `header`, `signedMessage`, `plaintext` (with the placeholder signature) and `reportKey`; pad to `paddedLength`. |
| `pairingScan` | `pairing-001` | Build the code, the mailbox id, the MAC key and each slot's MAC and body. |
| `pairingTyped` | `pairing-002` | Read each text in `readings` (to the 8-byte secret, or the error), and compute the mailbox id, the slots and the comparison code. |
| `storageKeys` | `storage-001` | Give each object's key in the developer's storage. |
| `syncState` | `syncstate-001` | For each case, encode `state` as the `syncState` row of [storage.md section 15.1](../../storage.md#151-tables-for-sync-and-encryption-phase-2) and get exactly `cbor`, and decode `cbor` and get `state`. A part not given is at its default. |
| `admissionToken` | `admission-001` | With the operator's `key`, the database `syncId` and the relay's time `now`, check each `token` as sync.md 10.3 says ("Admission by token"): admit it and give its `subject`, or refuse it. `why` says what is wrong. |

## Device list vectors

`entries` lists the entries in an abstract form: `name`, `hash` (used for ordering and tie-breaks), `number`, `parents` (names), `signer` (`identity` or a device name), `kind`, and the kind's fields: `device`, `ids`, `keep`, `cutoffs` (device id name to `[number, hash label]`) and `epoch`. Device names stand for fingerprints and device id names for device ids; for `addDevice`, `ids` holds the one id derived from the device's fingerprint. An entry with an `epoch` carries a well-formed identity grant (6.3) unless it has `identityGrant: false`, which stands for a grant that is missing or fails a check.

A vector with `snapshots` lists snapshots by `name` and `signer`; its `expect` also holds `countingSnapshots`, the names of those that count (8.4), sorted, for a device that holds every batch their frontiers name.

`expect` holds:

| Field | Meaning |
|---|---|
| `current`, `removed` | Device names, sorted |
| `void` | Entries that are void (6.4 steps 2 and 6) |
| `refused` | Entries refused on receipt, with the error: `invalidEntry`, `deviceRemoved`, or `badSignature` for an entry signed by a device that none of its ancestors adds, so that there are no keys to check its signature with (6.2, 6.3). They are not part of the set. |
| `ids` | The device ids of each current device |
| `cutoffs` | For each device id of a removed device, `[number, hash label]`, or `[0, null]`; when trusted removal points name the lowest number with different hashes, `[number, [hash labels]]` (6.6) |
| `superseded` | Removals and resets that a later reset saw (6.4 step 1) |
| `untrusted` | Removal points whose cut-offs do not count (6.4 step 8) |
| `epoch` | The current epoch's number and entry, or `null` |
| `needsRotation`, `needsReset`, `resetAdvised` | As 6.4 and 6.5 say |
| `addedByRemoved` | For each removed device, the current devices it added in entries that a removal saw |
| `heads` | The heads of the set of authorised entries, sorted by hash |
| `countingSnapshots` | Only with `snapshots`: the snapshots that count (8.4), sorted. Every snapshot is known from the first step on |
