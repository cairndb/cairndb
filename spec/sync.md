# Sync

- **Status:** draft (phase 2)
- **Covers:** how devices sync a database through a relay or through the developer's own storage: objects, transport, messages and their encoding, the device list and how its forks merge, logging in, creating and joining a database, pairing, sending and taking in batches, removal and reset, reports, stability, compaction and snapshots, the relay's rules, the storage interface, state machines, errors, limits, sync status and options.
- **Related:** [ADR 0012](../decisions/0012-sync-protocol.md), [ADR 0011](../decisions/0011-encryption.md), [ADR 0009](../decisions/0009-format-1-keeps-the-whole-log.md), [threat-model.md](threat-model.md), [storage.md](storage.md), [data-model.md](data-model.md). The sealed batch, grants, fingerprints, key derivation, signatures and the kind bytes of sealed objects are defined in [encryption.md](encryption.md).

The key words MUST, MUST NOT, SHOULD, SHOULD NOT and MAY are used as described in [RFC 2119](https://www.rfc-editor.org/rfc/rfc2119).

## 1. Overview

A database that syncs has a random 16-byte **sync id**. Its devices send their transactions in sealed, signed **batches**, and keep a signed **device list** that says which devices may write and which key epoch is current. A **relay** stores these objects and passes them on; it can read the device list and the clear headers, nothing else. Every device checks every object it receives and computes the same state from the same objects, so the relay is trusted with nothing but availability.

- Devices learn what is new by asking for batches above the numbers they hold, per device id (section 7.4).
- The device list is a set of entries that can fork when devices are offline; its state is a function of the set (section 6).
- Each device publishes a sealed **report** of what it holds; from the reports, devices know when a batch is **stable** and old log entries may be removed, and a joining device can start from a **snapshot** (section 8).
- The developer can use their own object storage instead of a relay, through a four-operation interface (section 11).
- CairnDB returns sync status and notices as data; the app decides what to show (section 15).

## 2. Terms and conventions

- **Device id, sync id, snapshot id, mailbox id:** 16 bytes. **Hashes, fingerprints, nonces, tokens:** 32 bytes.
- **Fingerprint:** the name of a key set, a device's or the identity's (encryption.md section 4.3). Devices are named by their fingerprint in the device list, in logins, in grants and in reports. A device makes a new key set for each database it syncs ([ADR 0012](../decisions/0012-sync-protocol.md) decision 3), and one device's keys are never used by two copies of its database (7.9).
- **Batch, epoch, grant, suite, key check value, committed seal, hybrid signature, `derive`:** as in [ADR 0011](../decisions/0011-encryption.md) and encryption.md (sections 3, 4.2, 7, 8 and 9).
- **Batch vector:** a map from device id to batch number: for each device id, the highest batch number such that the device has **processed** every batch from 1 to it: stored it, and taken in or quarantined each of its transactions (7.6). A device's **fetched vector** is the same over the batches it has stored, processed or not; it asks the relay for batches above it.
- **Current device:** a device that the state of the device list (section 6.4) counts as current.
- **Labelled hash:** `H(label, x)` = SHA-256(`"cairndb/s1/" || label || 0x00 || x`), with the labels of [encryption.md section 3.1](encryption.md#31-labels-of-signatures-and-hashes).
- **Times** are milliseconds since 1970-01-01 UTC, as unsigned integers.

**Encoding.** Messages, device list entries, report contents and snapshot headers are **deterministic CBOR** ([RFC 8949 section 4.2.1](https://www.rfc-editor.org/rfc/rfc8949#section-4.2.1)), as the log's values are ([storage.md section 6.1](storage.md#61-in-the-log-deterministic-cbor)): definite lengths, the shortest form of every integer and length, map keys in the order of their encoded bytes and never repeated, no tags. Only these items are allowed: unsigned integers, byte strings, arrays, maps, `false`, `true` and `null`; no negative integers, text strings, floating-point numbers, `undefined` or other simple values. A receiver MUST refuse with `malformed` any item that is not in this form, that has bytes after it, that nests deeper than 16 levels, or whose array has another length than its type defines. Byte strings have the length their field names (16 or 32) where one is given. Lists of hashes, fingerprints and device ids that this document calls **sorted** are in increasing byte order with no repeats.

Objects defined by encryption.md (sealed batches, grants) are carried as byte strings, unchanged.

## 3. Objects

| Object | Defined in | Who can read it | Kept by the relay |
|---|---|---|---|
| Sealed batch | encryption.md section 9 | Its 47-byte header: everyone. The rest: holders of the epoch's key | By device id and batch number |
| Grant | encryption.md section 8 | Its 87-byte header: everyone. The key: its recipient | By recipient |
| Device list entry | section 6.1 | Everyone (signed, not sealed) | All, for good |
| Report | section 8.1 | Its header: everyone. The rest: holders of the epoch's key | The latest per device |
| Snapshot header | section 8.4 | Everyone (signed) | The current one, and those it replaced until deleted |
| Blob | sections 7.10 and 8.4 | Its address and size: everyone | By address |
| Mailbox body | section 9 | The two devices that pair | Ten minutes |

The relay reads the clear headers to store and serve objects. It never holds a database key.

## 4. Transport

### 4.1 Endpoints

A relay serves one origin (scheme, host and port), for example `https://relay.example.org`, over TLS only.

| Method and path | Purpose |
|---|---|
| `GET /v1/sync`, WebSocket upgrade | Messages in both directions, pushes included (4.2) |
| `POST /v1/sync` | One request message in the body, its reply in the response (4.3) |
| `PUT /v1/blobs/{syncId}/{address}` | Upload a blob; `Content-Range` allowed for resuming; `?snapshot=1` marks snapshot content (8.4) |
| `HEAD /v1/blobs/{syncId}/{address}` | Whether a blob exists, and how many bytes of it are stored |
| `GET /v1/blobs/{syncId}/{address}` | Download a blob, with `Range` |
| `DELETE /v1/blobs/{syncId}/{address}` | Delete a blob: snapshot content that the session's device uploaded first, while that device is current, and that no snapshot header the relay stores names; or, after a grace period, attachment content asked by any current device (7.10); a blob not yet whole at once; any other is kept, with HTTP 409 |
| `GET /v1/health` | `ok`, for the operator |

`{syncId}` and `{address}` are lower-case hexadecimal. Blob requests carry the session token as `Authorization: Bearer` followed by the token in unpadded base64url ([RFC 4648 section 5](https://www.rfc-editor.org/rfc/rfc4648#section-5)). The relay MUST check that the SHA-256 of an uploaded blob equals its address, else `addressMismatch`, and that the session holds the database.

The WebSocket's upgrade request and each blob request MAY also carry the **app token**: the app's own sign-in, which an access check that the operator adds may use to let a request through or refuse it (401 `unauthenticated`); CairnDB's own login does not depend on it, and it never sees a key. The open-source relay reads it from the header `cairndb-app-token`, or, from a request without that header, from the cookie `cairndb-app-token` (a browser's WebSocket cannot send a header; the program can name another cookie), and refuses a request that sends that header twice, or a value over 8 KiB, with 400 `malformed`.

Blob answers:

- `PUT` sends the bytes from the offset that `Content-Range: bytes {first}-{last}/{size}` gives, or the whole blob from 0 with `Content-Length` and no `Content-Range`; one of the two is required. It answers 200 once the blob is whole, and 202 while bytes are missing. A relay MAY stop reading a `PUT` that sends too slowly or stalls, keeping the bytes received, and answer 202 or close the connection; after a 202 that leaves bytes missing, or a broken connection, the device asks `HEAD` and goes on from the bytes stored.
- `HEAD` answers 404 when the relay holds none of the blob. Otherwise it answers 200 with the blob's size as `Content-Length`, and the bytes stored as `Content-Range: bytes 0-{last}/{size}` (`bytes */{size}` when none is stored yet).
- `GET` takes an optional `Range` of one span (`bytes={first}-{last}` or `bytes={first}-`; a span past the end is cut at it) and may answer fewer bytes than asked, at least one: 206 with `Content-Range` saying which, and the device asks again for the rest. A device MAY give up a download that takes more than one request per 64 KiB of the blob and 16 more, and try it again later, so a store that answers a few bytes at a time cannot keep it busy. Without `Range`, a blob that fits in one answer comes with 200.
- A refused request answers with the `error` message of section 13 as its body (`application/cbor`) and an HTTP status: 400 `malformed` (also for a path or a `Range` that cannot be read), 401 `unauthenticated`, 403 `deviceRemoved` or `notDevice`, 404 `blobNotFound` or `unknownDatabase`, 409 `conflict`, 413 `tooLarge`, 416 `malformed` for a range that starts at or after the end of a blob that is not empty (an empty blob answers 200 with no bytes), 422 `addressMismatch`, 429 `rateLimited`, 507 `quotaExceeded`, and 500 for anything else. A bare 404 with no body is a version the relay does not serve.

The relay records the device that uploaded a blob first; a later upload of the same address does not change it. It makes the checks of a `DELETE` and the deletion in one transaction with `putSnapshot`'s check that the blob is stored (8.4), so no header becomes current for a blob being deleted. A device sends `DELETE` for the content of a snapshot it drops (8.4, "Upload") and for attachment content that no record can show again (7.10). An upload says whether it is snapshot content (`?snapshot=1`), and the relay records that with the first uploader. Any current device may delete a blob that is not yet whole, whatever its mark, which cancels an upload that has not finished. For whole snapshot content, the relay deletes only under the rule above, and answers 409 otherwise; a device that took new keys (7.9) can no longer delete snapshot content it uploaded before, which then stays until the operator removes it. Any other whole blob is attachment content, and its deletion is **deferred**: a `DELETE` by any current device of the database, whoever uploaded it, only marks the blob with the asking device and the time (answered 202), and the relay goes on serving `HEAD` and `GET` for it. The relay deletes a marked blob after the attachment grace period (30 days by default, an operator setting of at least 7 days, apart from the snapshot grace period of 8.4) counted from the first mark still standing. A mark is cancelled when the relay stores an entry that removes the asking device, or a reset that does not keep it, before then; a `PUT` of a marked address by a current device clears every mark on it. Marked blobs count against the quota. The relay answers 409 if a snapshot header it stores names the address. So a thief or a device about to be removed cannot destroy content at once by its own deletions: its marks fall with its removal. Marks honest devices made stand: content they dropped that a later removal's cut-off brings back (7.10) still goes after the grace period. Deleting a blob that is not yet whole stays immediate. A `DELETE` of a blob the relay does not hold answers 404 `blobNotFound`, which the device counts as done.

The protocol version is the `/v1/` in the path. A relay that does not serve a version answers HTTP 404; a device then reports `unsupportedVersion` (section 13). A new version may change any message; sealed batches, grants and entries keep their own formats and suite ids.

### 4.2 WebSocket

- Every WebSocket message is one **binary** message holding one CBOR message (section 5). A text message, or a message that is not valid, closes the connection with close code 1002 after an `error` message `malformed`.
- On opening, the relay sends `challenge` (request id 0); a device that has none 10 seconds after opening, when it wants to log in, asks with `getChallenge`. The device logs in (7.1) before any other request but `getChallenge`, `createDatabase`, `mailboxPut`, `mailboxGet` and `ping`; another request before login gets `unauthenticated`.
- The relay handles one connection's requests in order and replies in that order. A device MAY send further requests before earlier replies arrive, up to the limit of section 14.
- **Keepalive.** Browsers cannot send WebSocket pings from script, so keepalive is a message. A device sends `ping` when it has sent nothing for `keepAlive` (25 seconds by default), and treats `deadAfter` (60 seconds) without any message from the relay as a dead connection; `deadAfter` is at least twice `keepAlive`, so that a quiet, healthy connection is not closed. A request with no reply after `replyTimeout` (60 seconds) also closes the connection, as the relay may have lost it. That time counts from when the request was sent, or from the last reply to a request sent before it if that is later: the relay replies in order, so until then it was not its turn. The relay closes a connection from which no whole message came for 90 seconds (a relay MAY leave out the time in which it is still writing a message to the device), and one with no login 60 seconds after it opened or after its last mailbox request not refused with `rateLimited` (12.2). Section 16 gives the ranges.
- **Slow links.** A device sees whole messages only, so a message that takes longer than `deadAfter` looks like a dead connection. A device that then asked for the same again would never get it, and would hold the relay's memory for replies each time. So:
  - After a connection closed with a `fetchBatches` waiting, or one was refused with `rateLimited`, a device MUST ask for fewer bytes of batches the next time, down to a least size it chooses. The reference does this for each database: it starts at a `maxBytes` of 1 MiB, halves it down to 256 KiB, and doubles it up to 4 MiB when a reply of at least half that size came within a quarter of the shorter of `deadAfter` and `replyTimeout`. It limits the batches of one `putBatches` in the same way, after a connection closed.
  - Some messages cannot be made smaller: one batch may be 5 MiB, and entries, grants and reports have no size to ask for. When one did not come in time, a device SHOULD wait longer for it on the next connection, up to a fixed limit: a relay that sends a message a few bytes at a time looks the same as a slow link. The reference waits twice the shorter of `deadAfter` and `replyTimeout`, then twice as long each time, up to 384 seconds (the largest message at 16 KiB a second), or for the option itself where that is longer. It does so for each direction on its own, only while such a message may be on its way, and until every database on the connection has nothing left to fetch or send, or the link proves fast enough.
  - A relay that closes a connection for reading slowly SHOULD give a message at least 30 seconds, or its length at 16 KiB a second if that is longer (except on a connection it closes for its unread pushes, section 14). It SHOULD NOT count as silence the time in which a message arrives at that rate or faster. It MUST bound that time, or a client could hold a message it never ends (the reference: 390 seconds after the last whole message).

  Every reply that came whole before a connection closed is kept, so each connection goes on from where the last one ended.
- **A clock set back.** Every wait in this document is counted in the time the app gives. When the device's clock is set back while sync runs, a wait MUST NOT last longer for it: CairnDB goes on from the time it had reached, until the clock is past it or sync starts again.
- **Opening.** A device gives up a connection that has not opened after `replyTimeout`, or after 30 seconds if that is longer, so that a short `replyTimeout` does not keep a slow network from connecting: a relay or a network may take the connection and never answer. It closes the connection, ignores anything it still says, and connects again as after a failure.
- **Reconnecting.** After a close or a failure, the device waits a random time from 0 to *b*, where *b* starts at `reconnect.first` (1 second by default) and doubles after each failure up to `reconnect.max` (60 seconds); *b* goes back to `reconnect.first` once a connection has lasted 60 seconds. The random wait is not an option, `reconnect.first` is at least 1 second and `reconnect.max` at least 10 seconds: together they stop every device of a relay connecting again at once. A `goodbye` or an error with a retry time sets the least wait.
- **Stopping.** A relay that stops, for an upgrade or a restart, sends every open connection `goodbye` `unavailable` with a retry time, and closes it with close code 1001. Their tokens end 10 minutes later, as after any close (7.1 step 4); the devices log in again once the relay is back.
- **One connection per relay** carries every database the device syncs there, unless the app asks for one per database (section 16).

### 4.3 Plain HTTPS requests

Where a WebSocket cannot be used, a device sends each request as `POST /v1/sync` with `Content-Type: application/cbor` and gets the reply as the response body, with HTTP status 200 for every reply that is a message, `error` included. `getChallenge` gives a nonce valid for 60 seconds; `login` then gives a token, which every later request carries as on blob requests. There are no pushes: the device sends `getHeads` on its timer (section 16) or when the app asks.

### 4.4 Other transports

Messages are independent of how they travel. Phase 3 carries the same batches, entries and reports between devices directly; the device then plays the relay's part for what it holds, with the same checks on the receiving side.

## 5. Messages

### 5.1 Form

Every message is a CBOR array whose first item is its **type** and whose second is its **request id**:

`[type, requestId, field, field, …]`

- A device gives each request a request id from 1 to 2³² − 1, not used by another request still waiting for its reply on the connection. A reply carries its request's id. Pushes from the relay (`challenge` on opening, `heads`, `goodbye`) carry 0. A request with id 0 or above 2³² − 1 is `malformed`; one whose id is already waiting gets `error` `malformed` and is not run. A `ping` from the relay uses the relay's own ids, from 1, which the device only echoes.
- Each type has a fixed number of fields, in the order of 5.2. An unknown type, another number of fields, or a field of the wrong kind is `malformed`.

Field kinds: `uint` (an unsigned integer up to 2⁶⁴ − 1), `bool`, `null`, `bytes` (a byte string; `bytes16` and `bytes32` have that exact length), `list<T>`, `map<K, V>` (keys sorted as CBOR requires), and `T | null`.

### 5.2 Types

C: from the device. R: from the relay.

| Type | Name | From | Fields after the request id | Reply |
|---|---|---|---|---|
| 1 | `challenge` | R | `version uint` (1), `nonce bytes32` | — |
| 2 | `getChallenge` | C | — | `challenge` |
| 3 | `login` | C | `clientNonce bytes32`, `signer bytes32` (fingerprint), `syncIds list<bytes16>`, `suite uint`, `signature bytes` | `loginResult` |
| 4 | `loginResult` | R | `token bytes32`, `expires uint` (time), `results map<bytes16, uint>` (error code per sync id; 0 when opened) | — |
| 5 | `findDatabases` | C | — | `databases` |
| 6 | `databases` | R | `syncIds list<bytes16>` | — |
| 10 | `createDatabase` | C | `syncId bytes16`, `entry bytes`, `grants list<bytes>`, `admission bytes \| null` | `ok` |
| 11 | `appendEntries` | C | `syncId bytes16`, `entries list<bytes>`, `grants list<bytes>` | `results` |
| 12 | `results` | R | `results list<[code uint, value]>` | — |
| 13 | `fetchEntries` | C | `syncId bytes16`, `heads list<bytes32>`, `want list<bytes32>` | `entries` |
| 14 | `entries` | R | `syncId bytes16`, `entries list<bytes>`, `more bool` | — |
| 15 | `fetchGrants` | C | `syncId bytes16`, `have list<bytes32>` | `grants` |
| 16 | `grants` | R | `syncId bytes16`, `grants list<bytes>`, `more bool` | — |
| 20 | `putBatches` | C | `syncId bytes16`, `batches list<bytes>` | `results` |
| 22 | `fetchBatches` | C | `syncId bytes16`, `since map<bytes16, uint>`, `maxBytes uint` | `batches` |
| 23 | `batches` | R | `syncId bytes16`, `batches list<bytes>`, `more bool` | — |
| 24 | `getHeads` | C | `syncIds list<bytes16>` | `heads` |
| 25 | `heads` | R | `databases list<[syncId bytes16, batchHeads map<bytes16, uint>, entryHeads list<bytes32>, reports uint, snapshot bytes16 \| null]>` | — |
| 30 | `putReport` | C | `syncId bytes16`, `report bytes` | `ok` |
| 31 | `fetchReports` | C | `syncId bytes16` | `reports` |
| 32 | `reports` | R | `syncId bytes16`, `reports list<bytes>` | — |
| 40 | `putSnapshot` | C | `syncId bytes16`, `header bytes` | `ok` |
| 41 | `fetchSnapshot` | C | `syncId bytes16` | `snapshot` |
| 42 | `snapshot` | R | `syncId bytes16`, `header bytes \| null` | — |
| 50 | `mailboxPut` | C | `mailbox bytes16`, `slot uint` (1 to 4), `body bytes` | `ok` |
| 51 | `mailboxGet` | C | `mailbox bytes16`, `slot uint` | `mailboxBody` |
| 52 | `mailboxBody` | R | `body bytes \| null` | — |
| 60 | `ping` | C or R | — | `pong` |
| 61 | `pong` | C or R | — | — |
| 70 | `goodbye` | R | `code uint`, `retryAfter uint` (milliseconds) | — (the relay closes) |
| 98 | `ok` | R | — | — |
| 99 | `error` | R | `code uint`, `value` | — |

Any request may get `error` instead of its reply. `value` in `error` and in each item of `results` is a `uint`, `bytes` or `null`, as the code's row in section 13 says. In `results`, code 0 means stored, with value 0 if it was new and 1 if the relay already held the same bytes.

- **`login`** signs the message of section 7.1. A device's keys belong to one database, so a device's login opens exactly one; the identity's login MAY open many. `results` says which opened. A device logs in again on the same connection, with a fresh `challenge`, for each further database; the connection then holds one session per sync id, and each request acts as the signer that opened its sync id.
- **`fetchEntries`** returns, in an order where parents come first, every entry the relay holds that is neither one of `heads` nor an ancestor of one, plus every entry named in `want`, up to 4 MiB; `more` is true if any was left out, and the device asks again with its new heads. A head the relay does not know is ignored. `want` lets a device ask for an entry it saw named in a report (section 6.8).
- **`fetchGrants`** returns the grants whose recipient is the signer of the session for that sync id and whose SHA-256 is not in `have`, up to 4 MiB; `more` as for entries. `have` holds at most 16,384 hashes, as many as the relay keeps grants for one recipient (section 14), so a device can name every grant it has.
- **`fetchBatches`** returns batches of the database with, for each device id, a number above `since` (the device's fetched vector; 0 for a device id not in `since`), the lowest first for each id, and ids in byte order, until adding the next batch would pass `maxBytes`; at least one batch is returned if any is due. `more` is true if any was left out.
- **`fetchReports`** returns the report the relay keeps of each device (8.1), but not the asking device's own, which that device made. A relay MAY send that one too: a device ignores it.
- **`heads`** gives, per database, the highest batch number stored or deleted per device id (8.4), the heads of the device list (6.4), a counter that grows when a report is stored, and the current snapshot's id. The relay pushes it, with request id 0, to every connection that has the database open, when any of these change, or when it stores a new grant, at most once per second per connection, leaving out the change's own sender.

Vectors: `message-001` to `message-005` give every type with its encoding; `message-006` gives encodings a receiver MUST refuse.

## 6. The device list

The device list of a database is a set of signed **entries**. Each entry names the entries its signer held when it made it (its **parents**), so the entries form a graph in which an entry comes after its ancestors. Devices offline at the same time can add entries from the same parents: the list **forks**. There is no entry that merges a fork. The state of the list (6.4) is a function of the set of entries a device holds, so devices and the relay that hold the same set compute the same state, whatever order the entries arrived in.

### 6.1 Entries

An entry is the CBOR array `[suite uint, body bytes, signature bytes]`:

- `body` is the deterministic CBOR of the array `[syncId bytes16, number uint, parents list<bytes32>, signer bytes32, kind uint, …the kind's fields]`.
- `signature` is a hybrid signature (encryption.md section 7) by the signer's keys over `M = "cairndb/s1/device-list" || 0x00 || suite (u16) || body`, with `"cairndb/s1/device-list"` as the ML-DSA context.
- The entry's **hash** is SHA-256(`M`). Parents and heads name entries by it. It covers everything but the signature, so the same entry signed twice (signatures may be randomised) has one hash.
- `parents` is sorted, holds from 1 to 256 hashes, and names heads (6.4) of the set the signer held: all of them, or, if there are more than 256, a choice that together sees every removal point the signer holds (6.4 step 3). Either way no parent is an ancestor of another. `number` is 1 for `create` and otherwise one more than the highest number among the parents.
- `signer` is the fingerprint of the identity or of a device.

| Kind | Name | Fields after `kind` | Signer |
|---|---|---|---|
| 1 | `create` | `suite uint`, `identityKeys`, `deviceKeys`, `deviceIds list<bytes16>`, `keyCheck bytes32`, `identityGrant bytes` | the identity |
| 2 | `addDevice` | `deviceKeys` | a current device or the identity |
| 4 | `removeDevice` | `device bytes32` (fingerprint), `cutoffs map<bytes16, [number uint, hash bytes32 \| null]>`, `epoch uint \| null`, `keyCheck bytes32 \| null`, `identityGrant bytes \| null` | a current device or the identity |
| 5 | `rotate` | `epoch uint`, `keyCheck bytes32`, `identityGrant bytes` | a current device or the identity |
| 6 | `reset` | `keep list<bytes32>`, `cutoffs map<bytes16, [number uint, hash bytes32 \| null]>`, `epoch uint`, `keyCheck bytes32`, `identityGrant bytes` | the identity |

- `identityKeys` and `deviceKeys` are `[ed25519 bytes32, mldsa65 bytes, xwing bytes]`, the public keys (32, 1,952 and 1,216 bytes in suite 1). A device's fingerprint is computed from them.
- **Device ids.** The first device's ids are those `create` lists (sorted, not empty): the ids its log already uses. A device added later has exactly one device id, derived from its keys: the first 16 bytes of `H("device-id", syncId || fingerprint)`. So no device can claim another's id, and a device that needs another id (a copy, 7.9) makes new keys.
- `create` starts epoch 1; its `keyCheck` is epoch 1's key check value (encryption.md section 8.1), and its `suite` is the database's suite.
- `cutoffs` names, for each device id of the removed devices, the last batch that stays accepted: its number and hash, or `[0, null]` if none. So the hash is null exactly when the number is 0.
- A `removeDevice` whose signer is the device it removes (a device leaving by itself) has `epoch`, `keyCheck` and `identityGrant` null: it cannot give a key it holds itself to the others, so another device rotates (6.5). Every other `removeDevice`, every `rotate` and every `reset` starts a new epoch, with its key check value. A `removeDevice`'s `epoch`, `keyCheck` and `identityGrant` are all null or all set.
- An `epoch` is below 2³²: grants and batch headers carry it in 32 bits.
- `identityGrant` is the grant of the entry's epoch to the identity ([encryption.md section 8](encryption.md#8-grants)), made by the entry's signer. It is part of the entry, so the recovery words can always open every epoch's key ([ADR 0011](../decisions/0011-encryption.md) decision 4.2): an entry that starts an epoch without it is not authorised (6.3).
- `keep` is sorted and not empty.
- An entry that breaks a rule of this section that its bytes alone show is refused on receipt with `invalidEntry`, before it waits for its parents (6.2): a list that is not sorted, more than 256 parents, parents on `create` or none on another kind, no device ids in `create`, an empty `keep`, an `epoch` of 2³² or more, a cut-off or a removal's epoch fields as above.
- Kind 3 is not used, and is not given to a later kind. Kinds 7 (a change of suite) and 8 to 31 (phase 4: members, roles) are reserved. A device that holds an entry of a kind it does not know MUST stop syncing the database and report `unsupportedVersion`: it cannot compute the state without it. The relay refuses such an entry with `unsupportedVersion` until it knows the kind.

Vectors: `entry-001` gives each kind's encoding and hash; `entry-002` gives entries refused on receipt for their form or the keys they carry.

### 6.2 Checking an entry on receipt

A device and the relay MUST check, before they keep an entry:

1. It is a well-formed entry (else `malformed`) of a known kind and suite (else `unsupportedVersion` or `unsupportedSuite`), of this database's sync id (else `invalidEntry`).
2. Every parent is held. If not, the entry is kept aside until its parents arrive, or refused by the relay with `unknownParent` and the first missing hash. A device keeps at most 4,096 entries, and at most 16 MiB of them, aside per database, dropping the newest beyond either limit; it asks for their parents again at its next exchange. An entry waits aside through at most three exchanges: one whose parents have not all arrived by the end of the third is dropped, so entries whose parents never come do not hold the limits.
3. Its signature is valid under the signer's keys, as the state of its ancestors (6.4) gives them; for `create`, under the identity keys it carries (else `badSignature`). A device signer that no `create` or `addDevice` among the entry's ancestors adds has no keys there, so its entry is refused with `badSignature`, whatever its signature. Every public key in an entry MUST pass encryption.md section 7's checks before it is kept (else `invalidEntry`), and no device's keys are the identity's: a `create` or `addDevice` that adds the identity's fingerprint as a device is refused with `invalidEntry`. (The `identityGrant` is checked in step 4, signature included, with `invalidEntry`.)
4. It is **authorised** (6.3) in the state of its ancestors (else `invalidEntry`, or `deviceRemoved` when its signer is not current there).

An entry that fails is not kept, and neither is any entry that has it as an ancestor; the device reports `invalidEntry` to the app. Honest devices never build on such an entry. A device remembers the entries it refused in steps 3 and 4 whose signature checked, to refuse at once those built on them: at most 4,096 per database, forgetting the oldest beyond. An entry built on one it forgot waits aside, as one whose parent is missing does. One whose signature did not check is not remembered (anyone can make it): another copy, signed by its signer, may still come.

### 6.3 Authorised entries

For an entry `e`, let `S(e)` be the state (6.4) of the set of `e`'s ancestors. A device is **known** in `S(e)` if a `create` or `addDevice` among `e`'s ancestors adds it, void or not. `e` is authorised if all of these hold:

- **Number and parents.** As 6.1 says: `number` one more than the highest among the parents, and the parents heads of `e`'s ancestors, none an ancestor of another. Only `create` has no parents, and a database has one `create`: the one the relay stored when the database was created. (Among several, a device takes the one whose identity fingerprint it was given, section 7.3, and refuses the others.)
- **Signer.** The identity, for any kind; or a device that is current in `S(e)`, for kinds 2, 4 and 5.
- **`create`:** number 1, epoch 1.
- **`addDevice`:** the device is neither current nor removed in `S(e)`. (A removed device comes back only by a reset that keeps it.)
- **`removeDevice`:** the device is current in `S(e)`; `cutoffs` names exactly its device ids; `epoch` is null if the signer is the removed device, and otherwise one more than the highest epoch in `S(e)`.
- **`rotate`:** `epoch` is one more than the highest epoch in `S(e)`.
- **`reset`:** every fingerprint in `keep` is known in `S(e)`; `cutoffs` names exactly the device ids of the devices known in `S(e)` and not kept; `epoch` is one more than the highest epoch in `S(e)`.
- **The identity's grant.** An entry whose `epoch` is not null has an `identityGrant` that passes these checks ([encryption.md section 8.2](encryption.md#82-making-a-grant)); an entry whose `epoch` is null has none.
  1. It is a well-formed grant of the database's suite, of the suite's length.
  2. Its header names this sync id.
  3. Its header names the entry's `epoch`.
  4. Its recipient is the identity's fingerprint: the one the `create` names (for `create`, its own).
  5. Its maker is the entry's signer.
  6. Its signature is valid under the signer's keys.

  Only the identity can open the grant, so no one else can check the key inside it against `keyCheck`: a signer that seals a wrong key there is caught only when the recovery words are used ([threat-model.md section 5.3](threat-model.md#53-an-unlocked-device)).

The **highest epoch** of a state is the highest `epoch` of any authorised entry in its set, void or not (6.4).

### 6.4 The state of a set of entries

The state of a set `T` of entries (each authorised, with all its ancestors in `T`) is computed in these steps. "`e` saw `p`" means that `p` is `e` or an ancestor of `e`.

1. **Superseded.** A `removeDevice` or `reset` that some later `reset` saw (it is that reset's ancestor) is **superseded**: a reset restates the whole list as of what it saw, so the removals before it count only through it.
2. **Void by a reset.** An entry `e` signed by a device `D` is **void** if some `reset` `z` did not see `e`, `D` is known in `S(z)` and not in `z`'s `keep`, and no reset that saw `z` and keeps `D` saw `e` or was seen by `e`. So a device that one reset drops and a later reset keeps acts again in the entries that saw the later reset, unless another reset that they did not see drops it again. If `T` holds a reset, `e` is also void if every `create` or `addDevice` of `D` that `e` saw, other than `e`, is void by this step, and no reset that `e` saw keeps `D`: a device known only through adds that a reset voids acts in nothing. (Work out an entry's ancestors first; this step reads only resets and the ancestors of `e`.)
3. **Removal points.** Each `removeDevice` that is neither void nor superseded is a removal point of the device it names. Each `reset` that is not superseded is a removal point of every device known in it and not kept. These are the **removal points** of the set.
4. **Standing.** The entries that **stand** are the smallest set that holds every entry signed by the identity and every entry `e`, not void by a reset, signed by a device `D`, for which both of these hold:
   - a `create` or `addDevice` of `D` that stands, or a `reset` that keeps `D`, is an ancestor of `e`;
   - every removal point of `D` other than `e` saw `e`, or one that stands did.

   So an entry of a device no one removed stands if the device's add does. An entry of a removed device stands only if the removals of it vouch for it: all of them saw it, or one that stands did. A removal stands only if its signer is vouched for in the same way, so a removed device cannot vouch for itself, and two removed devices cannot vouch for each other.
5. **Removed** devices are those with at least one removal point, and those added by a `create` or `addDevice` that is not void by a reset, but by none that stands and kept by no reset. (A device whose every add is void by a reset, and that no reset keeps, is neither current nor removed.)
6. **Void.** An entry that does not stand is void, unless it is a `removeDevice` not void by a reset: a removal counts as a removal point even when it does not stand (step 3), so a race removes both devices rather than neither.
7. **Current** devices are those added by a `create` or `addDevice` that stands, or kept by a `reset`, and not removed. A device's **device ids** are those its `create` lists, or the one derived from its keys.
8. **Cut-offs.** A removal point is **trusted** if it is a `reset`, or a `removeDevice` that stands; the others are **untrusted**. For each device id of a removed device, the cut-off is the **lowest** number that any removal point of the device names for it, with the hashes that trusted points name at that number. If they name it with different hashes, the cut-off is **disputed** (6.6). If no trusted point names that number (an untrusted removal names the lowest), or no removal point names the id, the cut-off is `[0, null]`.

   So no removal, trusted or not, gets a batch of a device accepted above what every removal of it names, and only a removal that stands can say which batch is the device's at that number. A removed device that removes itself on parents that did not see its removal, or that removes the device that removed it, does not stand: it cannot get more of its batches accepted, and the lowest number it names sets the cut-off to `[0, null]` until a reset.
9. **Reset advised** if some removal point is untrusted, or a cut-off is disputed: devices disagreed about who removes whom, or a device signed two histories, and only a reset (7.8) settles the cut-offs. CairnDB reports `resetAdvised`.
10. **Epoch.** See 6.5.
11. **Heads** are the entries of `T` that are no entry's parent, sorted by hash.

What the rules give:

- **Removals add up** (steps 3 and 5): a device named by any removal point is removed, trusted or not. Two devices that remove each other at the same time are both removed. No tie-break decides a race, so an attacker cannot win one by choosing an entry's bytes.
- **A removed device's work counts only where a removal of it vouches for it** (step 4). What it signed where some removal of it did not see, and no removal of it that stands saw, is void, except its removals, which remove but are untrusted. Nothing a removed device signs on old parents can make a device current or get a batch accepted, unless a removal of it that stands saw that entry: then that removal's signer vouches for it, as it could have added the device itself.
- **Devices that a removed device added unseen are removed with it** (steps 4 and 5): their add does not stand, so nothing they sign stands either, however far the chain goes, unless an add that stands added them too. Those it added in entries that a removal of it that stands saw stay current; CairnDB returns them to the app with the removal (section 15), and the app decides whether to offer removing them.
- **The lowest number counts** (step 8). The lowest number named only falls as removals arrive. An honest device names every batch it holds, so its removal never cuts below a batch that was stable (8.2); a removed device's can, until a reset (see the limits below). A cut-off can rise in two ways: a reset restates it, or an entry arrives that makes a removal stand (a removal of its signer that saw it), so that a cut-off of `[0, null]` gets the lowest number named, with a trusted hash.
- **A reset restates the list** (steps 1 and 2): it keeps the devices it names, even ones removed before or dropped by an earlier reset, removes every other device it knows, sets their cut-offs, and voids what it did not see from devices it does not keep, and what devices known only through those void entries signed. Devices added at the same time by devices it keeps are not affected.
- **Removed devices come back only by a reset**, with one exception: a device removed only because no add of it stands (step 5) becomes current when an entry arrives that makes an add of it stand, such as a removal that stands and saw the add (vector `devicelist-034`). A removed device that wants to sync again otherwise makes new keys and is added as a new device.

What the rules do not give (stated limits; [threat-model.md section 5.3](threat-model.md#53-an-unlocked-device)):

- **A race advises a reset.** When two devices remove each other, or a device leaves while another removes it, a removal of a device did not see an entry of it that another removal also missed. That entry does not stand, so a removal is untrusted and a reset is advised, even when every device involved was honest. A removal that stands keeps its cut-off: in the common case, a device that leaves while another removes it, the remover's cut-off is the lower one and holds.
- **A removed device can set work aside until a reset.** Signing on old parents, a removed device, or a device it added there, can remove the device that removed it, or remove an honest device that left. Neither of the two removals then stands, and the cut-offs they name fall to `[0, null]`: the removed device's own, and those of the devices it removed. It can never get a batch accepted above what a removal of it names (until a reset, see 7.8 step 3), nor make a device current where no removal of it that stands saw the add. A reset is advised, and a reset (7.8 step 3) restores the cut-offs that the removals by the devices it keeps name.
- **A removal on early parents removes what its target did later.** A removal of a device `P` that did not see an entry of `P`, such as an add, makes that entry void unless a removal of `P` that stands saw it. So a device that `P` added after the parents of a removal of `P` is removed too, even when no removal names it, and its removals become untrusted (they still remove). One entry signed by a removed device, or one stale removal by an honest device, can do this. When the removal of `P` is untrusted, a reset is advised. When it stands (an honest device that had not seen the add), nothing is flagged: the device goes with the device that added it, as a device added unseen by a removal always has. A reset that keeps those devices restores them.

Each step depends only on the steps before it and on the authorised entries: steps 1 and 2 on resets and the ancestors of each entry; step 3 on those; step 4 is the smallest set that its rule holds for, and is unique, since an entry that stands never stops another from standing; steps 5 to 9 read the result. So the state is unique, whatever order the entries arrived in.

Vectors: `devicelist-001` to `devicelist-017`, `devicelist-021` (a device dropped by a reset and kept by a later one), `devicelist-022` (a leaving that a removal by a removed device missed), `devicelist-023` (a removed device that removes its remover, then itself), `devicelist-024` (two removed devices that remove their remover and each other), `devicelist-025` to `devicelist-028` (devices that a removed device added on old parents), `devicelist-029` (a device known only through an add that a reset voids), `devicelist-030` to `devicelist-033` (the stated limits: races and a removed device that sets work aside), `devicelist-034` (a removal that stands vouches for an add by the device it removes) and `devicelist-035` (a reset keeps a device known only through an add a reset voided); `devicelist-019` (parents that are not heads) and `devicelist-020` (signers no ancestor adds) for 6.2 and 6.3.

### 6.5 Epochs

An **epoch entry** is a `create`, `removeDevice` (with an epoch), `rotate` or `reset` that is not void.

- An epoch entry is **safe** if it saw every removal point of the set (6.4 step 3).
- Let `K` be the highest epoch among the epoch entries. The **current epoch** is `K`, with the key of the safe epoch entry of epoch `K` whose hash is lowest.
- If no epoch entry of epoch `K` is safe, the database **needs a rotation**. A device MUST NOT seal a new batch until the list has a current epoch. A current device that holds the grants it needs MUST then add a `rotate` whose parents see every removal point; it is safe. Two devices may do this at the same time; the lowest hash wins, as above. If no choice of 256 heads sees every removal point, the database needs a reset.
- If no device is current, the database **needs a reset** (7.8), and CairnDB reports `needsReset`: only the identity can act.

Two epoch entries can start the same epoch number on two branches of a fork. Batches sealed under either key stay readable: a device holds the grants of both, and the committed seal (encryption.md section 4.2) tells which key opens a batch, so a device tries the keys of the batch's epoch number one after the other. New batches use the current epoch's key only.

**The key of a void entry** opens what was sealed under it and is granted like any other, but never seals: a device may have started an epoch, and others sealed under it, before they learned of a removal that makes the entry void. So a batch, report or snapshot of an epoch that a void entry starts too waits for that entry's key when no key held opens it (encryption.md section 9.4 step 2). A removed device can sign any number of such entries on old parents, so a device asks for the key of one, names it in `missing` (at most 16 of them in a report) and keeps its grant only while a batch it fetched, or a snapshot it wants, waits for a key of that epoch number. Until then it sets the grant aside, and reads it again when something does. A batch above a removed device's cut-off never asks for such a key: it is refused, and asked for again after the next heads or the next key. A device that lacks the current epoch's key seals its report under the newest key it holds of an entry that is not void. Such a key gives a removed device nothing: it is granted only to current devices, what it opens still needs the signature of a current device or a place below a cut-off, and the void entry changes nothing in the list.

**Grants.** An epoch entry gives its key to the identity inside itself (`identityGrant`, 6.1), and to the devices current in its own state as separate grants: a `removeDevice` to those current in `S(e)` other than the removed device, a `reset` to the kept devices. A device that adds another MUST also give it grants for every epoch it holds, so the new device can read older batches. The grants go to the relay with the entry, in the same request. Because the list forks, some current device can still lack a key (it was added, or kept by a reset, on another branch than the epoch entry). Each report says which epochs' keys its device lacks (8.1, `missing`); a current device that holds such a key, named by an epoch entry of its list, void or not, and reads that report from a current device MUST grant it to that device. Several devices may do so; the grants carry the same key, and the relay keeps them all.

**Grants to devices are not part of authorisation.** An entry counts whether or not its grants to devices arrived; only the identity's grant, which is part of the entry, is checked (6.3). A current device that, after fetching grants, still lacks the current epoch's key for three exchanges in a row adds a `rotate` (it needs no old key to make one), so a device that withholds grants cannot stop others from sealing. While it lacks the key it asks the relay for its heads and grants every 60 seconds, and it counts an exchange only once the relay holds a report of it that names the key (8.1), and 60 seconds after the one it counted before, so the others had time to answer. It adds such a `rotate` at most once an hour, and not while it joins. Two devices that do so at once start the same epoch twice, as in any fork: each grants its key to every current device, and the rule above chooses one. The relay refuses a removed device's `rotate`.

### 6.6 Cut-offs and batches of removed devices

- A device takes in batches of a removed device's id up to its cut-off only. If the cut-off names number `n` with hash `h`, the accepted batches are batch `n`, which MUST have hash `h`, and the batches it chains back to (through each batch's `previous`). If the cut-off is disputed, the accepted batches are those that every named batch at `n` chains back to.
- A batch below the cut-off's number that arrives before the batch after it cannot be checked yet, and is quarantined; once the batch after it is accepted and names it, it is accepted too, and so all that an accepted batch chains back to, each by the hash it was held under. The device holds their transactions already, so it fetches nothing again: it takes them back in ("Cut-offs follow the state" below).
- Batches above that, already taken in, are quarantined with every transaction that depends on them ([storage.md section 5.7](storage.md#57-quarantine), reason `removed`), and so is one that arrives later and depends on writes above a cut-off, whether or not the device ever held those writes: it does not wait for them. If any of this device's own transactions is among them, it makes new keys and is added again (7.9).
- **Equivocation.** If two batches under one device id and number are both validly signed (a device checks every batch fetched at a number it already holds, and keeps a second one waiting beside the first), or a removal point names a batch whose chain does not pass through a lower named batch, the removed device's keys signed two histories. The device keeps the batches as proof ([storage.md](storage.md) `cairn_batch_proofs`) and reports `equivocation`. A batch it stored and then let go of before taking in its transactions (memory ran short, or a restart) counts as held: fetched again as another batch, it is the second one, never stored over the first, and that device id's later batches wait until the relay serves the stored one. The cut-off rule above already accepts only what every named chain agrees on.
- **Cut-offs follow the state.** Entries arriving later can lower a cut-off (a second removal that names an earlier batch, or one that does not stand), restate it (a reset), or raise it from `[0, null]` (an entry that makes the removal naming the lowest number stand, 6.4). For the same reason a device removed only because no add of it stood can become current again. Writes that a device compacted meanwhile stay pinned (8.3), and a reset is advised whenever a removal is untrusted. Whenever the state changes, the device computes again the cut-offs and the snapshots that count (8.4). It quarantines what they exclude. The batches it holds as quarantined that no cut-off excludes any more (their id lost its cut-off, or its cut-off rose to or above them) count as accepted from then on, in what it keeps as well, so that a later cut-off finds them so. It takes back in, as received transactions ([storage.md section 9.2](storage.md#92-a-transaction-from-another-device)), the transactions it quarantined for reason `removed` or `late`, and those quarantined as `dependent` on them, that no cut-off excludes and no snapshot that counts makes late any more. The sync state machine tells the core of each change as it comes, per device id, as the last write number the cut-off accepts that the batches held prove: the cut-off's batch once it is taken in with the hash named, else the last batch taken in below it (for both, the frontier batch of the snapshot the device started from counts as taken in unless a batch after it did not chain to it (`forkSuspected`, 8.4); a cut-off below that frontier accepts only what a batch taken in below it proves, since the device holds none of the batches the snapshot covers), and never from the first write of a batch held but still quarantined, since it is not yet proven to be on the chain (encryption.md section 9.4 step 7). When the cut-off is disputed, or the batch held at its number (taken in, or that frontier batch) has another hash than the one named, the id's chains split at or below it and nothing held is proven: the number is 0, and a batch taken in under another hash is reported as `equivocation`. When only that frontier batch has another hash, no second batch is held as proof: the device reports `forkSuspected` naming the snapshot's signer, as for a frontier that a batch after it does not chain to (8.4). It tells the core again whenever that number changes, as when the cut-off's batch arrives; the core quarantines above it and takes back in at or below it. When the database starts, and after it loaded a snapshot, it also tells the core of every id of another device that the core still excludes writes of and that has no cut-off any more, since the app may have ended between keeping the entry and telling the core. So devices that hold the same entries, batches and snapshots hold the same writes, whatever order they arrived in, once every device that compacted has a snapshot covering its compacted frontier that counts (8.3).

### 6.7 What the relay stores

The relay runs the checks of 6.2 and computes the state of the set it holds. In addition it refuses, with `deviceRemoved`, an entry signed by a device that is not current in the state of everything it already holds, even if the entry was authorised in its own state: a device that was removed meanwhile gets no more entries in. Entries signed by the identity are never refused for this.

**The race window.** Two devices can remove each other at nearly the same time, each before it learns of the other's removal. So that whichever reaches the relay first does not simply win (removals add up, 6.4), the relay accepts a `removeDevice` from a device it removed less than the **race window** ago (10 minutes by default; an operator setting of at most 1 hour), if the entry is authorised in its own state. For that window, a removed device may still log in to that database and may send only `appendEntries` with such entries. Outside the window, the rules of 6.4 matter only when entries reach devices by other paths (a relay that does not refuse, the developer's own storage, or direct sync in phase 3).

After it stores a removal, the relay refuses logins of the removed devices (except as above), and refuses their batches above the cut-off with `beyondCutoff`. It keeps those it already holds, because a reset may restate the cut-off; they count against the quota, and the operator MAY delete them 90 days after the cut-off was last set or moved (by a removal, a racing removal that lowers it, or a reset that restates it). After it stores a `reset`, it does the same for the devices the reset removes, and lets devices the reset keeps log in again.

The relay also limits device list entries: at most 100 per device per day and 10,000 per database (operator settings), refused beyond with `rateLimited`. Entries signed by the identity count only against the database limit.

### 6.8 Forks shown by a relay

A relay that shows different devices different sets of entries cannot forge entries, but can hide some. Devices find out by comparing: each report (8.1) names the heads of the device list its device holds. A device that reads a report naming a head it does not hold asks for it with `fetchEntries` (`want`). If the relay does not return it, the device tries again at its next exchange; after three exchanges without it, it reports `forkSuspected` with the report's device. A relay that hides reports too cannot be detected this way ([threat-model.md section 5.2](threat-model.md#52-things-the-relay-can-still-do)).

A device also keeps every entry it has held; a relay that later serves fewer cannot make it forget them.

## 7. Sessions and flows

### 7.1 Logging in

1. The relay sends `challenge` with a fresh random `nonce` (on a WebSocket, at once; over HTTPS, in reply to `getChallenge`). A nonce is valid for 60 seconds and for one `login`. A connection has one nonce at a time, and a `getChallenge` replaces it: a `login` does not name its nonce, so the relay checks it against the last one it sent. A device therefore logs in with the nonce of the last `challenge` it received, and not while its own `getChallenge` waits for its reply.
2. The device sends `login` with a fresh random `clientNonce`, its fingerprint as `signer` (or the identity's), the sync ids it opens (sorted; exactly one for a device, at most 256 for the identity), the suite of its signature, and a hybrid signature over

   `"cairndb/s1/login" || 0x00 || suite (u16) || SHA-256(origin) || nonce || clientNonce || signer || SHA-256(CBOR of syncIds)`

   with `"cairndb/s1/login"` as the ML-DSA context. `origin` is the relay's origin as the app configured it, in the ASCII serialisation of [RFC 6454 section 6.2](https://www.rfc-editor.org/rfc/rfc6454#section-6.2) (lower-case scheme and host, the port only if it is not the scheme's default), for example `https://relay.example.org`. The relay is configured with its own public origin and uses that, so a reverse proxy in front of it changes nothing. Binding the origin stops a hostile relay from passing a real relay's challenge to a device and replaying the answer there.
3. The relay checks that the nonce is current and unused (else `unauthenticated`) and, for each sync id, that the database exists (else `unknownDatabase` for that id) and that `signer` is a current device of it, or its identity (else `notDevice`, or `deviceRemoved` for a removed device, which may still open the database within the race window, 6.7). It then checks the signature with the keys from the device list (else `badLogin` for that id). A login whose every id fails is refused with `error`, and the relay closes the connection if no database is open on it yet; otherwise it replies `loginResult` with a token and the code of each id. A device holds back only the database refused: after a retry code (`rateLimited`, for example) it logs that database in again once the wait given has passed (at least 1 second; `retryLater` when none is given), whatever connection it is on then, and the connection, shared with other databases, stays open.
4. The token holds at least 128 random bits. It is valid for 24 hours from the login, but no longer than 10 minutes after the WebSocket that made it closes, so a blob transfer can finish across a short reconnect. At its expiry the relay sends `goodbye` `sessionExpired`; the device logs in again.

A device logs in with the identity only to recover or reset (7.3, 7.8). An identity login with no sync ids is allowed: the relay checks its signature against the identity keys of any `create` that names that fingerprint, and refuses it (`notDevice`) if there is none. The identity may then send `findDatabases` (the relay returns the sync ids whose `create` names this identity), `fetchEntries`, `appendEntries` and `fetchBatches`; nothing else. It needs no `fetchGrants`: its grants are in the entries that start each epoch (6.1).

### 7.2 Creating a database

When an app turns sync on for a database that has never synced:

1. The device makes the recovery root (returned to the app, encryption.md section 6), the identity's keys, its own device keys for this database, a random sync id and epoch 1's database key.
2. It signs a `create` with the identity, naming its own keys and its device id and holding the identity's grant of epoch 1, and makes a grant of epoch 1 to itself.
3. It sends `createDatabase` with the entry, the grants and the app's admission value. The relay checks the entry (6.2) and that no database has this sync id (else `databaseExists`), and asks its admission policy (10.3; else `admissionRefused`). Then it stores all of it in one transaction.
4. It logs in, and syncs its log as batches like any device (7.5).

Unless the app keeps it (encryption.md section 11), the device then forgets the root and the identity's private keys.

### 7.3 Joining

A device joins a database that already syncs with an **empty** database: CairnDB refuses to join with a database that holds data (`databaseNotEmpty`). Writes to local-only collections do not count: they never leave the device, and stay (storage.md sections 4.7 and 5.9). Its own earlier writes were made without seeing any of the synced writes; after compaction (section 8) they could no longer be merged the way they would have been. An app that wants to keep such data reads it and writes it again after joining.

A device joins in one of two ways:

- **Pairing** with a current device (section 9). The current device adds it with `addDevice`, grants it every epoch's key, and tells it the sync id, the identity's fingerprint and its own batch vector.
- **Recovery** with the words (planned: CairnDB does not build it yet, so a device joins by pairing only): the device derives the identity, logs in as the identity (7.1), finds the database with `findDatabases`, fetches the entries, opens the identity's grant in each epoch entry, adds itself with an `addDevice` signed by the identity, grants itself every epoch's key (signed by the identity), and logs in again as itself.

Either way, the device checks that the list's `create` names the identity fingerprint it was given (it computes the state only from that `create`), and then catches up (7.4): first the current snapshot, if there is one (8.4, "Using one"), then every batch the relay offers, at least up to the batch vector its pairing partner gave it (for a removed device's id, no higher than its cut-off: a batch above it may never open), or, when recovering, up to the highest `held` of every current device's latest report (8.1). If the relay cannot produce those batches, the device keeps trying and reports `forkSuspected`. Only then does CairnDB open the database for writing; until then the app sees it as joining (section 15).

### 7.4 Learning what is new

After logging in, and after each `heads` push, the device, for each open database:

1. compares the relay's entry heads with its own and, if they differ, sends `fetchEntries` with its own heads, checks and keeps what comes back (6.2), again while `more` is true, and sends `fetchGrants` if it lacks the key of an epoch entry it holds, after each `heads` while that is the current epoch's;
2. compares the relay's batch heads with its fetched vector and, for any id where the relay holds more, sends `fetchBatches` with its fetched vector and the room it has (the memory option, section 16, at most 4 MiB, less on a slow link, 4.2), again while `more` is true. A refusal to try again later holds back only this step: the device's own batches still go (7.5);
3. takes in what it fetched (7.6);
4. fetches reports when the reports counter changed (8.1), again if they were refused or the connection closed before they came, the snapshot header when the snapshot id changed (to apply the late rule, 8.4), and the snapshot's content only when it joins or gets `snapshotRequired`.

With plain HTTPS or the developer's storage, the device does the same on its timer and when the app asks.

### 7.5 Sending

**Batching.** A device gathers its own transactions into batches, not one per transaction, because each batch carries about 3.4 KB of signatures that stay in every log:

- The first transaction after a quiet time is sealed and sent at once, which starts a **window** (the batching window, 2,000 ms by default, section 16). Transactions made during the window wait; when it ends they are sealed into one batch and sent, which starts the next window. A window that began later than the clock now reads, because the clock was set back, is over.
- After 5 batches in a row, the window is longer (the steady batching window, 10,000 ms by default), so that someone who writes for an hour costs about 360 batches and not 1,800. A transaction that waits for nothing, made at least the steady window after the last batch, ends the row: it is sent at once, and the next windows are short again. So a single edit after a pause never waits.
- Transactions are sealed only when the batch can be sent: the device is logged in, it has fetched the entries the relay's first `heads` of the session named (they may remove a device or start an epoch), and the relay has acknowledged the batches before it. Those made offline, or while a batch is on its way, wait together and go in as few batches as their size allows.
- A batch holds whole transactions, made under one device id, consecutive, up to the largest batch size (1 MiB of canonical encodings by default), or less on a slow link (4.2). A transaction larger than that is a batch on its own. No transaction is larger than the limit of [storage.md section 5.5](storage.md#55-taking-in-a-transaction-from-another-device) (section 14).
- The app can end the window at once (`flushSync` or `syncNow`, section 15); bindings do so when the app goes to the background or closes, where the platform tells them.
- Waiting loses nothing: a waiting transaction is already in the log, and the next start of sync sends it.

**Sealing.** Before a batch is sent for the first time, the device numbers it, signs it, seals it under the current epoch, records it in the database, and claims its number in the record outside the file (encryption.md section 9, [ADR 0011](../decisions/0011-encryption.md) decision 1.2, storage.md section 15.1). The record holds the id's write number plus the batch numbers claimed, and the claim moves it by one with a compare-and-set; when that fails, the file is a copy or a restore, and the batch is forgotten and never sent: the device makes new keys (7.9). It keeps the sealed bytes until the relay has acknowledged them, and sends **the same bytes** every time, so that a resend after a lost reply is acknowledged as the same batch. It never seals a batch again after a rotation; a batch sealed under an older epoch is still stored and read. If the list needs a rotation (6.5), the device seals nothing until it has one.

**Order.** In one exchange, a device sends first its device list entries and their grants (`appendEntries`), then batches (`putBatches`), each device id in increasing number. A batch under a device id needs the entry that adds its device; a batch under an epoch needs the entry that starts it; the relay refuses with `unknownDevice` or `unknownEpoch` otherwise, and the device sends first every entry it holds that the relay's heads do not cover, then the batch again. A refusal of another device's entry sent this way does not change the device's list.

**Passing on.** A device sends, whole, other devices' batches that it holds and the relay lacks (as `heads` shows), as the sealed bytes it received. It never passes on a batch above a cut-off. A device that has compacted no longer holds whole batches below its snapshot frontier, and passes on only those above it; a relay that lost older batches serves the snapshot instead. Since every device takes in a transaction only with what it saw, and sends what it holds, every batch a transaction depends on reaches the relay before or with it.

**Results.** For each batch, `results` says one of:

- stored (`0`);
- `gap`: send from the number given;
- `unknownEpoch` or `unknownDevice`: send the entries first;
- `beyondCutoff`: drop it, the id's device was removed;
- `tooLarge`, `quotaExceeded`, `rateLimited`: as section 13 says;
- `conflict`: the relay holds other bytes under this number. The device fetches them and decides in this order:
  1. If the relay's batch names, in its header, another sync id, device id or batch number than the batch sent, or does not open under the device's key, or keys, of the epoch its header names, or does not pass the checks of [encryption.md section 9.4](encryption.md#94-taking-in-a-batch) steps 1 and 3, the relay holds bytes no holder of the epoch's key made for this slot. The device keeps its keys and its id, reports `relayFault`, and tries again later; it does not make new keys for a relay that answers with junk. A device that holds no key of the epoch the relay's header names first fetches entries and grants and waits for the key as encryption.md section 9.4 step 2 says, within `catchUpMemory`. If, with the entries fetched, no entry it holds starts that epoch, the bytes are `relayFault`. If one does but the grant has not come after three exchanges, the device reports `relayFault` and tries again later. It never goes to step 3 with bytes it could not open.
  2. If the batch opens and is this device's own signed batch with the same transactions, sealed twice (for example after a crash before the reply), it counts as stored.
  3. Otherwise a holder of the epoch's key stored other bytes under this device's id and number. The device stops sending that id, keeps the relay's batch as possible proof, and reports `equivocation` if both batches are validly signed under its keys, or `batchConflict` if not. Its own batches under that id from that number on are dropped, since the relay never takes them, and its chain for the id goes back to the batch before, the last the relay holds, which is what cut-offs of that id name: its number, hash and last write, in memory and in the file alike. It seals nothing more under that id and makes new keys (7.9); the dropped batches' transactions are then above the chain's last write, and move under the new keys' id with the others never sent (storage.md section 15.1, "Taking a device id"). With the claim of each number (7.5, "Sealing"), two copies of one device never both seal a number, so only a peer that signs two histories, or a bug, leads here.

### 7.6 Taking in

A device takes in fetched batches at the level of transactions, across all the batches it fetched:

1. Each batch is checked as encryption.md section 9.4 says, and against cut-offs (6.6).
2. The device repeatedly takes, from any batch, the next transaction not yet held whose dependencies it holds ([storage.md section 5.5](storage.md#55-taking-in-a-transaction-from-another-device)), until none is left that can go in. Transactions of different batches can depend on each other in both directions (a batch of device A holds a transaction that a transaction in B's batch saw, and the reverse); taking in transaction by transaction never blocks on that, because the transactions themselves never depend on each other in a circle.
3. A batch counts as processed, and the batch vector moves past it, when each of its transactions is held or quarantined (for any reason). A batch with transactions still waiting for others, and a batch kept back until its epoch's grant or the entry that binds its device id arrives ([encryption.md section 9.4](encryption.md#94-taking-in-a-batch) steps 2 and 4), is kept in memory up to the memory option (`catchUpMemory`, section 16), all such batches together; beyond that it is dropped and fetched again later with a `since` just below it, its held transactions skipped by digest. The fetched vector moves past every batch stored, so a waiting batch never blocks the ones after it. A batch that has waited for its grant or entry for `waitingBatchAge` (section 16) is dropped and fetched again at the next exchange, so a relay cannot keep memory taken with batches whose key never comes.
4. Several transactions MAY go in one SQLite transaction, each in its own savepoint ([storage.md section 9.2](storage.md#92-a-transaction-from-another-device)).

Transactions that wait are counted in the sync status (section 15). A device that waits for the same transaction through three exchanges in which the relay offered nothing new reports it as waiting, with the device ids it waits for.

### 7.7 Removing a device

To remove a device `X` (the app asks; CairnDB never removes a device on its own):

1. The device holds as many of `X`'s batches as it can, so the cut-off loses as little as it can: CairnDB makes the removal from the batches it holds when the app asks, so an app that can asks for an exchange first (`syncNow`) and removes once the status is `upToDate`.
2. It adds a `removeDevice` naming, for each of `X`'s device ids, the last batch it holds with every batch before it, by number and hash (the frontier batch of the snapshot it started from counts as held with every batch before it, 8.4), and a new epoch with the identity's grant; it makes grants of the new epoch to every other current device; it sends them with `appendEntries`. To remove several devices, it adds one `removeDevice` for each, in one request, and grants none of those devices the key of any of the request's epochs; the last one's epoch is the one others seal under, and devices that `X` added stay current until removed in the same way.
3. It quarantines its batches of `X` above the cut-offs (none, since it named what it holds), and seals its next batches under the new epoch.
4. CairnDB returns the devices `X` added in entries that the removal saw, for the app to offer removing them too.

A relay that under-reports `X`'s batches in step 1 only makes more of `X`'s late work set aside; one that claims batches it never produces is waited for and then ignored. Neither can make a batch accepted that the remover did not hold, because the cut-off is pinned by hash.

A device leaving by itself sends a `removeDevice` naming itself, with no epoch, and as cut-offs the last batch it sealed under each of its ids; the next current device to sync rotates (6.5). It makes that entry only once the relay has acknowledged every batch it sealed and no transaction waits to be sealed (`pendingUp` is 0), since the relay refuses its logins once the removal is stored: when the app asks to leave earlier, CairnDB waits until then (the app stops writing to the database), and remembers the request across a restart. Its sync for the database stops once the entry is sent, and until it restarts it does not log in again to learn of a reset. A leaving that races a removal of the same device by another device (neither saw the other) advises a reset on the other devices: the other removal did not see the leaving, so the leaving does not stand and is untrusted (6.4 steps 4 and 8). The other removal names no later batch than the leaving does, since no device holds more of a device's batches than it sealed, so its cut-offs count. The app can tell the person that the device left while another device removed it.

### 7.8 A reset with the recovery words

When the person has lost control of the list (a thief holds a device, mutual removals left no device, or a removed device keeps adding entries through a relay or storage that does not refuse it), the app MAY offer a reset (CairnDB reports `needsReset` when no device is current):

1. A device derives the identity from the words.
2. It holds as many entries and batches as it can: it logs in as the identity (7.1) and fetches the entries the relay holds before it makes the reset, so that the reset sees every removal the relay stored, including one of itself that it learned of only from the relay's `deviceRemoved`; a removal the reset does not see still counts (6.4 step 1). CairnDB makes the reset from the batches it holds, so an app that can asks for an exchange first. If a device the app chose to keep was current in the list the person was shown and is not current once the fetched entries are in, or a device is current that the list the person was shown did not know (another device added it meanwhile, and the reset would cut it off unseen), the list changed under the person's choice: the device signs nothing, ends the identity's session, forgets its keys, and reports `resetNotMade` with reason `listChanged`; the status shows the list as it is now, and the app asks the person again. The reset never keeps a device the app did not choose.
3. It adds a `reset`, signed by the identity, keeping itself among the devices it names (a device that was removed comes back through the reset's `keep`, 6.3; a device that no entry adds, such as a new install, recovers first, 7.3, which is not built yet, then resets), with every head as parent where it can. The reset keeps the devices the app chose: at least itself, and possibly devices that were removed before, which it brings back. It names the cut-off of every device id of every other device known in the list: the last batch it holds and has taken in of each (the frontier batch of the snapshot it started from counts, 8.4), never one it holds quarantined, since nothing proves that one is the device's (encryption.md section 9.4 step 7). For a device removed before, the reset keeps the cut-off the list gives when that is above 0. If that cut-off is disputed, it names the last batch it holds below it. A cut-off of `[0, null]` may come from a removal that names 0. It may also come from untrusted removals that name the lowest number (6.4 step 8). So the reset reads the removal points that name the id and that it vouches for. It vouches for the trusted ones, and for those signed by a device it keeps, since the person resetting vouches for the devices kept. It names the lowest number among those. If it vouches for none, it keeps `[0, null]` for a device none of whose adds stands and that no reset keeps. For any other device it names what it holds. That is a trade-off: a reset that does not keep a device's remover may accept batches that the remover's untrusted removal cut, if this device took them in before it learned of the removal. It starts a new epoch, granted to the kept devices and, inside the reset, to the identity.

   With the identity's keys it also opens the `identityGrant` of each epoch entry whose key it lacks (its `missing`, 8.1), checks the key against the entry's key check value, and keeps it as a grant to itself; the others then get it as they get any key they report missing (6.5). A batch can count and be sealed under a key that only a device removed since held: one that started an epoch and wrote while offline, then left before the others, whose keys had changed, could ask for the key. No device gives that key again, and until the batch is taken in nothing is stable (8.2), so no snapshot is made and a device that joins may wait for one. A device whose batch still waits, at the end of three exchanges, for a key that the latest report of every other current device names as missing (its own earlier keys, 7.9, left out) reports `resetAdvised`.
4. Still logged in as the identity, it sends the entries and grants with `appendEntries`, then logs in again as itself, and forgets the identity's private keys unless the app keeps them. It makes one reset for each time the app asks: entries or pushes that arrive afterwards never make it sign another. If the device restarts before the reset is made, nothing was signed and the app asks again; if it restarts after the reset is made but before it is sent, CairnDB asks the app for the recovery words again and does not log in until it has them.

Every entry that the reset did not see, signed by a device that existed before it and that it does not keep, is void (6.4 step 2), whenever it arrives, unless a later reset that saw this one keeps the device and saw the entry or was seen by it. The removals the reset saw count no more (6.4 step 1): what it keeps is current, with all its batches, except those that are late (8.4). Snapshots signed by the devices it does not keep stop counting (8.4), so a thief's snapshot cannot keep the person's writes set aside after the reset.

A removed device whose sync is on tries to log in once a day; when a reset has kept it, the login works again, the device fetches the list, sees itself current, and CairnDB reports `reinstated`. A relay's `deviceRemoved` alone, at login or for a request, counts the same for the login schedule: it stops the database and starts the daily login, and `syncNow` does not log it in sooner. (A `goodbye` `deviceRemoved` names no database, so the device logs each database in again, and the login's answer decides.) `reinstated` is read from the list: it comes when the list gains a reset that saw a removal of this device that counted (a `removeDevice` signed by another device, or a reset that did not keep it, not void by 6.4 step 2) and leaves it current, whether the list showed it removed first or only the relay said so. For a reset the device makes itself, it comes once the relay stores the reset, also after a restart; if the relay refuses the reset for good, it leaves the list and its grants are not sent again (7.9). Other devices grant it the epochs it lacks once its report says so (6.5).

### 7.9 A copied or restored database

[storage.md section 4.5](storage.md#45-a-copied-or-restored-database) detects a database that was copied or restored from a backup. In a database that syncs, the copy, or a device that finds its own device id in another device's `refused` (8.1), MUST NOT go on under its keys: two copies under one fingerprint would mix their reports and could seal two different batches under one number. It makes new device keys for the database and adds itself with an `addDevice` signed by its old keys (which are still current), with grants of every epoch key it holds, so its new device id is derived from its new keys, and writes only under that id from then on. It logs in with its old keys until the relay has stored that entry, and seals its first batch under the new id after that, so the relay knows the new device before it sees its batches; then it logs in with the new keys and forgets the old ones. If the device restarts after the relay answered but before it learned the answer, it logs in with the new keys, and forgets the old ones only once that login works. If the relay refuses the entry for good, or refuses the new keys' login with `notDevice` after such a restart, the relay's word alone could make the device forget keys that an entry the others hold names: the device logs in with its old keys and asks for the entry by hash (`fetchEntries` `want`). If the relay serves it, it holds it, and the device goes on with the new keys and forgets the old ones. Only if it does not does the device take the entry back out of its list (with any entry built on it), log in with its old keys again, still sealing nothing under their id, and ask for other keys; the app can also recover with a reset (7.8). Every entry of its own the relay refuses for good leaves its list in the same way, so that its list stays the one the others hold. When that entry started an epoch (a removal, a rotation, a reset), the device seals nothing until no device that such a refused entry removed is current any more in its list (after a refused rotation, also until an entry of its own that starts an epoch is stored, or another device's rotation gives the list a current epoch), or the relay serves every refused one after all; several refusals add up, and the caller keeps the hold, so it holds across a restart; and no grant goes to a device such an entry removed. A device seals nothing under the key of an epoch it started until the relay has stored the entry, and forgets that key when the entry is refused for good, so that no write goes under the key a removed device may hold; the status gives the relay's error, and the app removes the device again or resets. Its old keys stay with the other copy, if there is one. A device whose old keys no other copy uses (no report under them is newer than the change) stops reporting under them, and CairnDB names them in the status as this device's earlier keys, blocking compaction, so the app can offer removing them. CairnDB does not remove them by itself, not even when the device leaves (7.7), since another copy may be a device the person still uses, away or behind. While new keys are needed, the device sends no report under its old keys either.

The same holds whenever the core moves this device to a device id its keys do not own: after a copy (storage.md section 4.5), or when a cut-off or a late rule sets its own writes aside (storage.md section 5.7). A device's keys own an id the device list binds to them, the id derived from them, and an id under which the device sealed a batch (a batch row or one not yet acknowledged). CairnDB checks, before it hands sync any transaction and after each step of sync, that the core's current id is one of those. When it is not, it hands nothing, seals and reports nothing, and asks for new keys (`idNotOwned`); once no change of keys or reset is under way and the device is current, it makes them as above. It hands sync only transactions of the core's current id, and only while its current keys own that id and no new keys are awaited: so a copy never seals what the original wrote under its id before the copy (the original sends it), nor seals under the original's id with the keys they share. With the new keys the core takes the id derived from them, in one transaction with the keys and the entry and grants that add them, and moves under it every transaction the device never sent: those of the ids no keys own, and those of the id it wrote under above what it sealed (storage.md section 15.1, "Taking a device id"). None of them is in a batch the relay holds under the old id, so no device takes them in under it: they reach the others under the new id. Their write ids change with it. Taking the id also moves the record of each id they leave (storage.md section 15.1), so a backup or a copy on the same machine that still holds those transactions under the old id is found when it opens, or at its next write or claim, and moves none of them again: they reach the others once. A copy finds that another holder of its id moved on at its first write or claim after they part (one record value moves with both, storage.md section 15.1), and a restored file when it opens: either way the core moves to a new id at once, and new keys follow. The writes it held under the old id before then are the other holder's to send, and it never seals or moves them; after a restore, those that were never sealed reach no other device, and what its later writes saw of them is capped, so no device waits for them (storage.md sections 4.5 and 15.1). Until its new keys are made, it logs in and reports nothing under the old ones. Sync drops the transactions it was handed and had not sealed, and is handed them again under the new id.

### 7.10 Attachment content

Attachments ([data-model.md section 4.1](data-model.md#41-attachments)) travel in two parts. Their metadata, a write's attachment changes ([storage.md section 15.2](storage.md#152-attachments-phase-2)), is part of the write's transaction and goes in batches like any other change. Their content, the encrypted stream of [encryption.md section 10](encryption.md#10-attachments), goes to a **remote store** as a blob named by its address, and is downloaded from there.

**The remote store** is set by the option `attachmentStore` (section 16):

- `sync`, the default: where the database syncs. With a relay, its blob endpoints (4.1); with the developer's storage, the key `cairndb/v1/{syncId}/blobs/{address}` there (11.2).
- An object store of the app's own, with the three operations below, under the same keys. So an app can sync through a relay and keep content in storage it runs.
- `none`: content stays on the device that put it. Other devices show the attachments with the content state `unavailable` (`noStore`). Nothing about content is sent to the relay: no upload, download or deletion, and nothing counts as pending. Content no record can show again (below) is deleted from the device that holds it.

A database that does not sync has no remote store, and content of a local-only collection is never uploaded. Every device of a database MUST give the same `attachmentStore`, since devices upload to and download from the store it names; apps built from one codebase do.

**The attachment store interface.** What CairnDB needs of a remote store, by key (the blob key above), the same in every binding:

| Operation | Does |
|---|---|
| `put(key, stream)` | Stores the stream at the key. Storing the same bytes again is harmless. |
| `get(key, offset)` | Returns a stream of the bytes from `offset` to the end, or nothing if the key holds nothing. |
| `delete(key)` | Removes the key; a key that holds nothing is not an error. |

A relay gives these with `PUT` and `Content-Range`, `GET` and `Range`, and `DELETE` (4.1). An app's own store gives them as functions; the developer's object store (11.1) has them in this form already. The store cannot change once content was uploaded to it: `remote` (storage.md section 15.2) means the store the database has, and content already deleted from devices is only there. An app that moves to another store copies the blobs itself, keys unchanged, before its devices use the new one.

**Uploading.** While sync runs, the device uploads the content it prepared that a committed write in a collection that syncs names and that the remote store does not hold yet (`own` 1, `remote` 0; storage.md section 15.2), oldest first. That includes content prepared before sync was turned on, or before the remote store was set; content named only by local-only collections never leaves the device. Batches do not wait for uploads, nor uploads for batches: records sync at once, and a large file does not hold back the writes after it. A device that takes in an attachment before its content is uploaded finds it missing (below) until it is. With a relay, the device asks `HEAD` first and sends only the bytes the relay lacks (4.1); if `HEAD` gives another size than the stream's length, or a `PUT` is refused with `malformed` or `addressMismatch`, another device has started the blob with other bytes: the device deletes it (any current device may delete a blob that is not whole, 4.1) and uploads again. It does so once, whatever other errors come in between and however many exchanges; it may do so once more after each of the waits that double, below. Before it deletes or sends again after such a `PUT`, the device checks the SHA-256 of the bytes it holds ("Damaged content", below). If they are the content's and that `DELETE` is refused, or it would have to delete the blob a second time, the store is wrong: the device raises `attachmentNotUploaded` and tries again after `retryLater`, then after twice as long each time, with no longest wait, since each try may cost the traffic of the whole content. Neither `syncNow` nor a new start of sync ends this wait. It waits in the same way, with no notice, when `HEAD` gives fewer bytes than the store said it had stored after a part. A `DELETE` that fails because the store cannot be reached, or refuses every request alike ("Refused", below), does not make the store wrong: every upload waits `retryLater`, with no notice, and the device then asks for the same deletion again before it sends anything. The count of these waits lasts until the upload is done. The device MAY keep the wait and the count in memory only: a database opened again then tries at once. With an object store, it puts the whole stream, which is harmless if it is there already. When the store holds the whole stream, `remote` becomes 1. An upload refused with `tooLarge` or `quotaExceeded` keeps the content and raises the notice `attachmentNotUploaded`; one refused with `quotaExceeded` is tried again at a later exchange, after `retryLater`, and one refused with `tooLarge`, a limit that does not pass, only when the app asks for an exchange (`syncNow`) or sync starts again. Other errors are handled as section 13 says. An upload that fails or is refused waits on its own, so the newer ones go on meanwhile; when the store cannot be reached, refuses every request alike ("Refused", below), or refuses with `quotaExceeded`, every upload waits `retryLater`. So does each when the store refuses 8 different uploads in a row, with none that gained bytes between them (its disk is full, say): it is then not sent a part of every one. `tooLarge` does not count. An upload that failed is tried again after those that did not, the one that failed longest ago first, so that however many keep failing, each other one is tried. A part after which the store holds no more than before counts as a failure. Content that is dropped (below) before it is uploaded is not uploaded.

**Damaged content.** The bytes a device holds of content it put may be damaged: its disk changed them, say. The device finds that when a `PUT` is refused with `malformed` or `addressMismatch`, and when `HEAD` says that the store holds the whole stream though this device did not just send its end: it then checks that the SHA-256 of the bytes it holds is the address. If it is not, the device MUST NOT delete the bytes, and MUST NOT count itself as holding the content. After a refused `PUT` it stops uploading the content until the database is opened again, and raises `attachmentNotUploaded` (`tampered`). When the store holds the whole stream, the device downloads it beside the damaged bytes, as below, whatever `attachmentDownload` says, and puts it in their place only once it is whole and matches the address. A download that fails, or whose bytes are wrong, is tried again as below, also when `attachmentDownload` is `onDemand`, and a read asks at once. When good bytes came whole but this device's storage cannot put them in place, it keeps them and tries only that again, after `retryLater`, then after twice as long each time, up to `attachmentRetryMax`. Until good bytes are in place the content state is `unavailable` (`tampered`). What came of them is removed when no record shows the attachment any more. When the device cannot read its own storage to check the bytes, it does not count the store as holding the stream, and tries again later.

**Downloading.** A device downloads content:

- when the app reads an attachment whose content it does not hold;
- with `attachmentDownload` set to `all` or `upTo` (section 16), for each attachment a record shows, up to the size `upTo` gives (the size of the content), once it has taken in the transaction that put it. These downloads go after the others and after uploads, and make way for one a read asks for ("Order", below).

It asks for the stream from `stored`, the bytes it already holds, and adds parts as they arrive (storage.md section 15.2), so a broken download goes on where it stopped, and it checks the download in the order of encryption.md section 10: no byte past the attachment's `length`, then the address over the whole stream, then the content. A read waits until the whole stream is held and matches its address (a binding whose reads cannot wait fails it with `downloading` meanwhile, data-model.md section 4.1), then streams the content from the device store; it never hands the app bytes of a download in progress. Downloads under `all` or `upTo` take what current devices put, up to 4 GiB each whatever the collection's `maxSize`, so an app that sets them should expect the storage that takes. Then:

- **One place.** Each stream wanted, by its address and length, is in one place until its download ends: in the queue, waiting on its own until a time, or with its request out. So a read that waits always has a request under way, a wait with an end, or an answer.
- **Refused.** A download the store refuses with an error about its blob (any but `blobNotFound`, below, and those of the next sentence), or gives a few bytes at a time (4.1), waits on its own until `retryLater`, and goes on from the bytes held; the others go on meanwhile. For one that no read waits for, the wait after a few bytes at a time grows as in "Missing", and a refusal between the parts does not start the count of parts again. When the connection breaks in the middle of a part, the bytes that came SHOULD count as a part of fewer bytes, so that a store that cuts every answer short is asked for less and less often too. When it was the device's own time limit that ended the part, the stream also takes the last turn ("Order"), so that others go before its next part. A store that cannot be reached, gives no answer in time, or refuses every request alike (`rateLimited`, `unavailable`, `unauthenticated`, `sessionExpired`, `deviceRemoved`, `notDevice`, `unknownDatabase`) holds every download until `retryLater`. So does one that refuses 8 different downloads in a row with one of the errors about their blobs, and none that gained bytes between them; `blobNotFound` neither counts nor ends the row. A read that asks again ends both waits.
- **Order.** One transfer runs at a time. The candidates for the next request are each stream that waits for nothing, the deletions together, and the uploads together. Each has a turn: it takes the last one when it is first wanted and whenever a request of its own fails or its part runs out of time, and a read that asks again does not change it. The next request goes by priority: streams a read waits for, deletions, uploads, then streams only `attachmentDownload` wants; the oldest turn first within each. The requests of an upload up to the one that fails, or to the part after which it gives way to another, are one turn of the uploads. A request forgotten because sync stopped counts as failed, without a wait. After a turn given by priority that gained nothing (no bytes, no content whole, no deletion done, or a download left for later because its bytes come a few at a time), the next one is that of the candidate with the oldest turn, whatever its kind, which then takes the last one. While that candidate is held (above), others go meanwhile, and the next turn stays owed to it. A device looks for content `attachmentDownload` wants and it has not found yet whenever it may go to that kind or to the oldest candidate, so that failing transfers do not keep it from being found. So of the turns that gain nothing, at most two for each other candidate go before one that could go itself, however the others fail and whoever wants them. An upload gives way to another only after it sent a part. Of the deletions, one that failed is asked again after the others, and content found dropped meanwhile goes before the next that failed.
- **Not stored.** When this device cannot store a download (`storageFull`, say), a read that waits fails with that error. When the download was only for `attachmentDownload`, all of those stop until `retryLater`, so that parts are not fetched again and again only to be thrown away.
- **Bounded.** A `get` from an object store reads at most the largest length the attachment's size allows (encryption.md section 10), whatever the store sends. A relay `HEAD` that says it holds more bytes than the blob's size is not believed: the upload waits `retryLater`. A transfer's request with no answer after `transferTimeout` (section 16; five minutes by default) is forgotten as one that did not reach the store (reads say `offline`), and tried again after `retryLater`; a late answer is ignored.
- **Missing.** A store that does not hold the stream (`blobNotFound`, or `get` returns nothing) gives the content state `unavailable` (`notFound`), and a read fails with `attachmentUnavailable` (`notFound`). The device that put it may not have uploaded it yet, so the download is tried again: by the app's next read, and, for content `attachmentDownload` wants, after `retryLater`, then after twice as long each time it is still not there, up to `attachmentRetryMax` (section 16; an hour by default). So a file that never comes, because its device was lost, costs one request an hour, and one uploaded late comes on its own within `attachmentRetryMax` and its turn. A read, `syncNow` and a new start of sync end the wait, and the waits after it start from `retryLater` again; after bytes were thrown away (below), only a read does. A stream that a read waits for never waits so: its read ends with the first answer. A store that cannot be reached, or sync that does not run, fails a read with `attachmentUnavailable` (`offline`).
- **Another size.** A store that gives the stream another size than the attachment's `length`, or an empty blob (200 with no bytes, 4.1), does not hold this attachment's stream (another attachment may name the address with that size, [encryption.md section 10](encryption.md#10-attachments) step 1): nothing is downloaded, and the content counts as missing for that address and length, as `notFound`, with no notice, and is asked for again as in "Missing". A device that learns the size from `Content-Range` SHOULD NOT read the body then: a false length costs it one request, not up to 1 MiB. What the device holds of the address from an unfinished download at another length stays while it asks, and is replaced only by the first part of a stream the store gives at the length asked: a false length in one attachment does not cost another the bytes it holds.
- **Wrong bytes.** A stream whose SHA-256 is not its address (the relay checks on upload, a store of the app's own does not) is discarded, and the download counts as missing; the device raises `attachmentNotDownloaded` (`addressMismatch`), and waits as in "Thrown away". It is never `tampered`: the store's fault does not make the attachment unreadable for good.
- **Thrown away.** When bytes that came are discarded, because they are wrong or because the store then says that it does not hold the stream, or holds it at another size, asking again may cost the traffic of the whole stream each time. So the device asks for it again without a read only after `attachmentRetryMax`, then after twice as long each time it did so without a read, with no longest wait. Neither `syncNow` nor a new start of sync ends this wait. A read asks at once; if its bytes are discarded too, the wait begins again and is as long as the last, so the wait stays in proportion to how long the store has been wrong, however often the app reads. The wait and the count are those of the address, not of one length: when attachments name one address with several lengths, no stream there is asked for without a read before the wait ends. The first part of a stream at one length that replaces bytes held at another (above) throws those away, and counts in the same way for the length that lost them. The count lasts while the device wants a stream at the address: it starts again for an attachment that is removed and added again. The device MAY keep it in memory only: a database opened again then asks once more.
- **Tampered.** A stream at the right address that does not fit the attachment's key, size or hash is `tampered` for good (encryption.md section 10): every read of that attachment fails with `tampered`, and the device raises `attachmentNotDownloaded` (`tampered`) once per opening of the database. The content is checked when it is read, so a stream that `attachmentDownload` fetched shows as `local` until a read finds it tampered.

**Deleting content.** On a device, content is **dropped** when no record can show it again:

1. no row of `cairn_attachments` names its address (it is not in use, storage.md section 15.2); and
2. every write the device holds of every record whose writes name the address is in a stable batch (8.2); and
3. this device holds no quarantined transaction, and no current device's latest settled report (8.1, 8.2) shows `quarantined` above 0, as for compaction (8.3): a quarantined transaction taken back could name the address again.

An honest device names an address in the writes of one record only: a put names new content, and a resolve that keeps a version names that version's address, in the same record. A write that names it in another record only makes the device wait for that record too. A stable batch is held by every current device, and every transaction still to come from a current device saw it. So every write still to come to that record saw every write that named the address and every write that took it out of use: none competes with them, and none can show the attachment again. A record that keeps getting writes keeps its old content until it is quiet long enough for its writes to become stable.

The device looks at the addresses in `cairn_unused` whenever stability moves (8.2), and when its keys change, a bounded number of rows at each step, and a current device deletes content it finds dropped from the remote store. Every current device does so for the addresses it has seen leave use. A deletion done (204), of what is already gone (404), or of what the relay keeps as snapshot content (409) removes the address from `cairn_unused` and, if the device holds it, the content from its device store. A deletion the relay marks for later (202) removes the content from the device store, and keeps the address with the fingerprint of the keys the device asked under (`asked`, storage.md section 15.2). A mark falls when the device that made it is removed (4.1), and a device's old keys are removed after it takes new ones (7.9): so the device asks again, under its current keys, for every address marked under other keys, and does not ask again under the same keys. It sends no deletion while a change of its keys is under way, nor until its session is one its current keys logged in, so that the keys it records are those the relay marked under. An address marked under the current keys stays in `cairn_unused` after the relay deletes the content, since the device is not told: one row of 64 bytes or less for each, read past at each look. Content that is in use, or not yet dropped, is never deleted by CairnDB. Device ids that are not current, and transactions taken back after a quarantine (storage.md section 5.7), can bring back an attachment whose content was deleted; it then shows as `unavailable` (`notFound`).

**Known limit.** A device's mark is not cancelled when the content comes back into use. So content that honest devices dropped, and that a later removal's cut-off brings back (the removal sets aside the writes that took it out of use), stays marked: the relay deletes it after the grace period (devices let their copies go once it is marked, and do not put content back), and the attachment then shows as `unavailable` (`notFound`). Nothing is read wrong, and the loss shows, but it is not undone. This version has no request that cancels a mark.

On the device, content leaves the device store as storage.md section 15.2 says: when it is dropped, when it is out of use and the remote store holds it, or when the app releases it.

## 8. Reports, stability, compaction and snapshots

### 8.1 Reports

A **report** tells the other devices what its device holds. It is signed by the device, so no one else can make one in its name (stability and compaction depend on it), and sealed, so the relay learns only its header.

- **Header**, 63 bytes, readable by the relay: `0x04 || suite (u16) || sync id || epoch (u32) || fingerprint (32) || sequence (u64)`.
- **Report key:** `derive(epoch's database key, "report-key", sync id || epoch (u32))`.
- **Plaintext:** `length (u32) || inner`, padded with zeros as sealed batches are (encryption.md section 4.4), where `inner` is the CBOR array `[content bytes, signature bytes]`, `signature` is the device's hybrid signature over `"cairndb/s1/report" || 0x00 || header || content` (with that label as the ML-DSA context), and `content` is the deterministic CBOR of

  `[fingerprint bytes32, sequence uint, time uint, held map<bytes16, [number uint, hash bytes32]>, heads list<bytes32>, schema uint, quarantined uint, refused list<bytes16>, missing list<[epoch uint, keyCheck bytes32]>]`

  - `held`: for every device id, the device's own ids included, the highest batch of its batch vector (it has processed every batch up to it) and that batch's hash. For its own ids, these are the batches it has sealed.
  - `heads`: the heads of the device list it holds.
  - `schema`: the newest schema version it holds; `quarantined`: how many transactions it has quarantined; `refused`: the device ids whose transactions it refuses with `writeIdReused` ([storage.md section 5.5](storage.md#55-taking-in-a-transaction-from-another-device)), sorted; `missing`: the epoch entries of the list whose key it lacks, by epoch and key check value, sorted; of the void ones only those that something waits for (6.5).
- The report is `header || seal(report key, associated data = header, plaintext)` (encryption.md section 4.2), under the current epoch, or under the newest epoch whose key the device holds if it lacks the current one.

A device sends a report after an exchange in which it took in new batches or sent its own, at most once per report interval (one hour by default), and always after sealing its waiting transactions, so its `held` for its own ids covers every transaction it made before the report. CairnDB sends it once no transaction waits to be sealed and the relay has acknowledged every batch sealed under the device's current ids. A device that writes without pause may never get there: it then reports the `held` and `heads` it had at a moment when it had just sealed every transaction, once the relay has acknowledged the batches of its own that this `held` names. Every transaction it made since has seen all that the report says. A device that lacks the current epoch's key can seal nothing, so it does not wait: its report, which names the key in `missing`, goes while transactions wait, with a `held` no higher than at the last such moment, or than its last report's (empty if it knows of neither), since a transaction that waits may not have seen the batches taken in after it. A report that got no reply, since the connection closed, or a retry code, is made again, 60 seconds after it at the earliest and once a wait the relay gave is over; one refused with another code, at the next report time (below, "When"). What the device compares with to know whether there is something to report is the last report the relay acknowledged. No report goes before the app has told it what the core holds (`schema`, `quarantined`, `refused`), so a report never says the device refuses no ids when it does. `sequence` is the larger of the previous sequence plus one and the current time in milliseconds, and the device keeps it in the record outside the database file, as well as with the database, before the report is sent, so it still grows after a restore (storage.md section 15.1). The relay keeps, per fingerprint, the report with the highest sequence, and refuses one with a sequence not above the stored one (`conflict`). A receiving device MUST check the signature, that the header's fingerprint and sequence equal the content's, that the fingerprint is a current device of the list (it ignores reports of removed devices), and that the sequence is not below one it has already read from that device (else it ignores the report and reports `forkSuspected`). A report is refused with `tooLarge` above 64 KiB; with `tampered` if its kind byte is not `0x04`, it names another sync id, no key of its epoch opens it, its padding is not zeros or its length does not fit, or its header's fingerprint or sequence is not the content's; with `malformed` if `inner` or `content` is not in its form; with `badSignature` if the signature does not check. A report of an epoch whose key the device lacks, including the other branch's key of an epoch a fork starts twice (6.5), waits, as a batch does, until it has the grant. A report from a fingerprint that is not current, removed or not yet in the device's list, is ignored. A report sealed and not yet sent when the current epoch changes (a removal, a rotation or a reset, by this device or another) is dropped and made again under the new epoch, since the old key may be a removed device's. A device does not send a report whose sealed form would pass 64 KiB; it reports `tooLarge` to the app and goes on syncing. With about 60 bytes per id in `held`, that happens only past about 1,000 device ids in one database; until a later format makes `held` shorter, stability (8.2) then stops where it was, so compaction waits, while batches still go both ways. It keeps, per device, the latest report and the latest settled one (8.2).

**When.** The first report after sync starts goes without waiting, if there is something to report: the device keeps its own last report once the relay has it, and compares. After that, one that says only which batches the device holds can wait: everything read from it (8.2) is a lower bound, so an older report makes a decision later, never wrong. A report goes 60 seconds after the last one, if the interval is longer, when another device waits for what it says:

- its `schema`, `quarantined`, `refused` or `heads` are no longer what the last report said;
- the last report named a key in `missing`, or the device now lacks the key of an epoch and that report did not name it, or there was none;
- the device processed more batches of a removed device's id than the last report said: nothing new is stable until every current device reached the cut-offs (8.2);
- since the last report, the batches it took in or sealed pass `snapshotTransactions` or `snapshotBytes`: a snapshot waits for every device to say it holds them (8.4).

What gets older with a long interval: the batches each device is shown to hold and the time of its report (section 15), what a fork is found by (6.8) when nothing else changed, and what waits for stability: snapshots, compaction, and the deletion of batches and attachment content.

What a device does with reports:

- **Stability** (8.2) and the sync status of each device (section 15).
- **Forks:** heads it does not hold (6.8); a `held` hash that differs from the hash of the batch it holds under that number (it reports `forkSuspected`, or `equivocation` once it holds both batches).
- **Its own refused ids:** a device that finds its own current device id in another device's `refused` MUST make new keys and add itself, as 7.9 says: another copy of it used those write numbers. One device's `refused` makes it change keys at most once a day, counted from this device's last change of keys (the report sequence then, kept with its earlier keys, 7.9; a sequence ahead of the clock, after the clock was set back, counts from the first report the device reads while that change is its last, so the change is held off a day from then in each run, never longer than the sequence itself would hold it), and the reports a device kept and reads again at a restart make it change none, so a device that refuses every new id cannot make it change keys without end.
- **Keys others lack:** see 6.5, "Grants".

A device keeps the latest report it read from each device, in the record kept with the database, so that the sequence check holds after a restart. A report it cannot read yet (its epoch's key or its device's entry has not come) waits and is read again when they come; it keeps at most one waiting report per device, and at most 64 in all.

### 8.2 Stability

A device decides stability from the reports it keeps (8.1), using only valid reports whose `heads` it holds all of (so it knows every device those reports' devices knew). Let `C` be the current devices, and for each device `Q` in `C` let its usable reports be those it keeps.

- For each device id `i`, `F[i]` is the lowest, over the devices `Q` of `C`, of the highest `held[i]` in `Q`'s reports (0 if `Q` has none).
- A report `R` of `Q` is **settled** if, for every one of `Q`'s own device ids `j`, `F[j]` is at least `R.held[j]`: everything `Q` had sealed when it reported is held by every current device.
- Batch `n` of id `i` is **stable** if every device `Q` of `C` has a settled report with `held[i]` at least `n`, and, for every device id of a removed device, `F` is at least its cut-off.

A stable batch is held by every current device, and every transaction still to arrive from a current device was made after its device held it, so saw it. A current device that has never reported keeps everything unstable; CairnDB names it in the sync status (`blocksCompaction`), and the app decides whether to offer removing it. A device added while others compute stability is counted once they hold the entry that adds it; until it reports, nothing more becomes stable.

Vectors: `stability-001` to `stability-003`.

### 8.3 Compaction

With compaction on (section 16), a device MAY remove from its log the writes that later stable writes replaced, under the rules of [storage.md section 5.8](storage.md#58-compaction): only whole transactions of updates that only set values, each replaced field by field by a later write, while inserts, deletes, keeps, counter additions and set changes always stay. Each transaction's row (its range, `saw`, hash and digest) stays, so the chain can still be checked and the batch described. Stable means stable by the device's own reports (8.2), whatever a snapshot's frontier says. A compaction looks at a bounded number of transactions; while the core reports more, the device calls it again at later exchanges.

**A cut-off or late frontier below what was compacted.** The core never moves out a transaction at or below what it compacted, since its writes or the writes it replaced are gone; it keeps the rule, moves out the rest, and reports the ones it kept as `pinned` (storage.md section 5.8). Honest devices never cause this, but a cut-off of `[0, null]`, a reset from an old backup, or a thief acting as a current device can. When the core reports any `pinned`, the device keeps the cut-off or frontier as given, never retries the change, never sends the pinned transactions on (to a device joining from it, or in a snapshot), and raises `resetAdvised`, since it now holds writes the others do not until the person resets.

A device compacts only up to the frontier of a snapshot that counts (8.4), its own or another's, and never while it holds transactions quarantined for `schemaMismatch` (they would go in later, against writes it removed). The snapshot is what makes compaction safe for everyone: while it counts, every device refuses the same late transactions (8.4), whether it compacts or not, so devices that compact and devices that do not compute the same records ([ADR 0009](../decisions/0009-format-1-keeps-the-whole-log.md)). A device that has compacted MUST keep what it removed behind a snapshot that counts. If every snapshot whose frontier covers its compacted frontier stops counting (its signer was removed, 8.4), the device, while current, makes a snapshot whose frontier is, for each device id, the higher of its compacted frontier and the current snapshot's, if the relay has one, taking the current snapshot's number only where that batch is stable by its own reports and held, and raised where needed so that it is a snapshot frontier (8.4). Where it is not, the device waits, and tries again at the next exchange. On `snapshotConflict` it fetches the new current snapshot and does the same again, unless that one already covers its compacted frontier and counts. Until a snapshot that covers its compacted frontier counts, it keeps its late transactions quarantined (8.4). Compaction itself is local and changes no object on the relay.

### 8.4 Snapshots

A **snapshot** lets a device that joins catch up without every batch from the start.

- **Content:** the device's compacted log at a **snapshot frontier**: one whose batches are all stable (8.2), whose writes the device holds with none quarantined, under its own earlier ids too (so it names no removed device's batch above its cut-off), and which, for each own device id `j` of every current device `Q`, is at least `held[j]` of `Q`'s latest settled report. The second condition makes every transaction above the frontier one that saw all of it: `Q` sealed it after that report, which held every stable batch. The content is in the form of [storage.md section 5.9](storage.md#59-snapshot-content), at the frontier's last write number of each batch it names, encrypted as an attachment's stream (encryption.md section 10) under `derive(epoch's database key, "snapshot-key", sync id || epoch (u32) || snapshot id)`, and uploaded as a blob.
- **Header:** the CBOR array `[suite uint, body bytes, signature bytes]`, where `body` is the deterministic CBOR of `[syncId bytes16, snapshotId bytes16, previous bytes16 | null, heads list<bytes32>, frontier map<bytes16, [number uint, hash bytes32]>, epoch uint, address bytes32, size uint, signer bytes32]`, signed by a current device over `"cairndb/s1/snapshot" || 0x00 || suite (u16) || body`. `heads` are the heads of the device list the signer held; `frontier` names, for every device id, the last batch the content covers and its hash; an id it does not name counts as number 0, nothing covered; `address` and `size` are the blob's. A header is at most 64 KiB (section 14). `heads` are sorted with no repeats, every number in `frontier` is at least 1, and `epoch` fits in 32 bits; a header that breaks this, or does not decode to these fields, is `malformed`, and one with a suite the device does not know is `unsupportedSuite`.
- **Counts:** a snapshot **counts** on a device while its header's signature checks with the keys of a device that is current in the device's own state of the device list (6.4), once the device holds, for every device id its frontier names, the batch of that number with that hash (taken in, or named by the snapshot it started from). A device holds a batch once it has received it and it passed encryption.md section 9.4 steps 1 to 6, whether its transactions went in or were quarantined. A frontier names only batches that were stable, so every current device comes to hold them; a frontier naming a batch that does not exist never counts. A device that starts from a snapshot (below, "Using one") holds none of those batches yet: for it, the snapshot it starts from counts while its signer is current, and the frontier's hashes are checked against the `previous` hash of the batches that follow them as they arrive; a mismatch is `forkSuspected`, and the device does not start from that snapshot: it keeps that across a restart (storage.md section 15.1, `startedBroken`), so its frontier batches no longer count as held, until it takes in another snapshot. A current device that holds the batches at every number of the current snapshot's frontier and finds a hash that differs reports `forkSuspected` and MUST publish a snapshot of its own, at a snapshot frontier at least as high, so a snapshot that never counts does not stay current. The checking device first fetches the entries `heads` names, so it judges with at least what the signer held. The signer's own `heads` decide nothing: a device removed since, or a thief who kept a removed device's keys, cannot make a snapshot count by naming old heads. A snapshot whose signer is removed, by a removal or by a reset that does not keep it, stops counting, and counts again if a reset keeps its signer. The device cannot check that the frontier was stable; a current device that publishes a frontier beyond what was stable makes others' concurrent writes late until it is removed ([threat-model.md section 5.3](threat-model.md#53-an-unlocked-device)).
- **Upload:** the device uploads the blob, then sends `putSnapshot`. Refused with a retry code, a code to log in again, `unknownEpoch` or `unknownDevice`, it sends the same header again once it has waited, logged in, or sent the entries the relay lacks. Refused with `snapshotConflict` naming its own snapshot id, it was stored by an earlier send whose reply was lost, and it is current. Refused with any other code, or made under an epoch that is no longer current before it is put, the header is dropped, and the device deletes the content's blob (4.1); the snapshot id is never used again, so no header can name it. A header not yet put is not kept across a restart: its content then stays until the operator removes it. The relay checks the signature with the device list (else `badSignature`), that the signer is current (else `deviceRemoved` or `notDevice`), that at most 16 hashes of `heads` name entries it does not hold, which the signer may not have sent yet (else `unknownParent`, with the 17th such hash in the order of `heads`), so that made-up hashes cannot fill a header, that `previous` is the current snapshot's id (or null if there is none), that no number in `frontier` is below the current snapshot's (else `snapshotConflict` with the current id) or above the highest batch the relay holds or deleted for that id (else `gap`, with that highest number plus one for the lowest device id at fault; the device takes its frontier from batches the relay holds), and that the blob is stored whole and was uploaded as snapshot content (`?snapshot=1`, 4.1; else `blobNotFound`), so that no header names an attachment or any other blob, that `size` is the blob's size (else `malformed`), since devices weigh the next snapshot against it ("When"), and that the header fits the database's quota (else `quotaExceeded`; 10.3). Then it makes it current. The relay keeps at most 64 headers per database, the current one and those replaced and not yet deleted (section 14): when it already keeps 64, it deletes the oldest replaced one at once, with its blob as the grace period would (below), so a device still downloading that snapshot gets `blobNotFound` and fetches the current one. When the relay stores an entry that removes the current snapshot's signer, it has no current snapshot until a current device puts one.
- **When:** a device MAY make a snapshot when its stable frontier has moved by more than 10,000 transactions or 64 MiB of batches since the current snapshot (the options `snapshotTransactions` and `snapshotBytes`, section 16), and those batches are together at least as large as the current snapshot's content: the transactions and the sealed bytes of the batches above the current snapshot's frontier, up to the frontier it would make. Batches with at least as many writes as the current snapshot covers count as large enough too, so that a false `size` in its header, which only a relay that does not check it lets pass, cannot put off the next snapshot for good. A batch whose sealed size the device no longer knows MAY be counted from its writes, each as large as the current snapshot's are on average. So all snapshots of a database together cost no more upload than its batches did, and a joining device fetches at most the current snapshot, as much again (or up to the two options, if that is more), and the batches not stable yet. Any snapshot frontier it holds will do, no lower than the current snapshot's and within what the relay holds; the highest such frontier lets the most time pass before the next. Only one device needs to; a `snapshotConflict` tells the others one exists. So that they do not all upload one at the same moment, a device that finds this true waits 30 seconds for each current device whose fingerprint sorts before its own, at most 5 minutes in all, then looks again; the relay's heads tell it of a snapshot made meanwhile. A current device MUST make one, at a snapshot frontier it holds, when the relay has no current snapshot and has deleted batches (`snapshotRequired` with value null), and when 8.3 says. After a removal or a reset the relay may have no current snapshot while it has deleted the batches an earlier one covered. Then a device may be waiting for the next snapshot while the others wait for its report: one just added, which reports nothing until it has joined, or one that a reset kept after it was removed. So while the relay has no current snapshot and the list has a second epoch, a device computes stability (8.2) and the frontier without the other current devices that never reported a batch and of which the relay holds none, and those whose last report is below the frontier of an earlier snapshot it knows. If there is such a device, it makes the snapshot whatever its size, after its wait above. A device left out starts again from the snapshot ("Using one") when the relay deleted what it lacks; what it wrote and did not send sees the frontier then.
- **Using one:** a device that joins takes the current snapshot before it fetches any batch, even while the relay still has them all, since each batch costs its signatures as well. It chooses this once, and only when it holds no batch yet, its `compaction` option is off and the content is at most `catchUpMemory`. If anything then keeps it from that snapshot (its signer is not current, its key has not come, the download fails, the core refuses it), it fetches the batches at once and does not raise an error, except the notice for a content that was wrong or refused. It stores that it began the download before it does (storage.md section 15.1, `snapshotTried`): what came of a download is lost when the app closes, while each batch taken in is kept, so after a restart it fetches the batches. Where the relay has deleted them, only the snapshot is left, and each run of the app downloads it from the start. It needs the snapshot only when it gets `snapshotRequired`. A joining device that holds anything by then (batches of a join that was cut off, writes the app made meanwhile) starts again from the content, as below, with the check of the hashes it holds; so its own writes are kept, made again on top of the content. A device that starts again lets go of its own batches whose transactions it made again (storage.md section 5.9): it takes the relay's as another device's, where they are late, so that it holds what the others hold when that snapshot stops counting. In both cases, a joining device fetches the header, checks that its signer is current, downloads and opens the content, takes it in as its starting log, checks each id's frontier hash against the batches that follow it, and fetches batches above the frontier. A device that is not joining and gets `snapshotRequired` takes the snapshot only if its signer is current and its frontier is at or below what it has sealed for its own ids, and every batch the frontier names that it holds has the frontier's hash; otherwise it reports `forkSuspected`. Batches of other ids it holds beyond the frontier stay: it is behind on some other id. One that gets `snapshotRequired` with no snapshot waits and asks again. The joining device loads the content with the core's checks (storage.md section 5.9), giving it the device ids the header's frontier names, and taking a content made by a device that compacted only while its `compaction` option (section 16) is on. While the option is off, the core refuses a compacted content; while it is on, the device takes the header's `compacted` as its own, so a signer's raised value outlives its removal (storage.md section 5.9, threat-model.md section 5.3). When the core refuses the content, the device does not ask for that snapshot again and raises the notice `snapshotNotTaken` (`refused`): its signer is at fault, or the app is too old for it. When no byte of the content came (the network failed, the relay refused, or its first answer is not one to the request), the device tries again after `retryLater`. When a download breaks off, the device MAY go on from the bytes it holds, a bounded number of times (the reference: 6 times over about a minute without 64 KiB more, and not once `transferTimeout` passed without them). Each request carries the session token of its time, as one ends 10 minutes after its connection closed (7.1 step 4). When bytes came and the content was not taken in, each try costs a download, so the device downloads that snapshot again after `retryLater`, then after twice as long each time, whichever of these happened: the connection broke or the relay refused the rest; the device's storage failed; no key of the header's epoch opens the content, since on a forked list the other branch's key may still come; or the bytes are not the content (the size or the SHA-256 is wrong). After wrong bytes the longest wait is 24 hours, `syncNow` does not end the wait, and the device raises the notice `snapshotNotTaken` (`addressMismatch`); after the others it is one hour, `syncNow` ends it, and so does a new key after "no key". Neither starts the count again. Meanwhile the device asks for batches every `retryLater`, downloads another snapshot the relay names at once, and shows the error `snapshotRequired` with the time of the next download. It MAY keep the count in memory only, so that opening the database again tries at once. When the answer to `fetchSnapshot` is not a header of the snapshot `snapshotRequired` named (another device may have put a newer one meanwhile), or not one the device can read, the device asks for batches again after `retryLater`; when it is, but entries it needs are missing (its signer's, or those `heads` names), after three exchanges or `retryLater`, whichever is first. A device that is not joining, or that holds transactions, **starts again** from the content (storage.md section 5.9, "Starting again"), with the same checks and options: it stays a device of the database, with its local-only records; its own writes above the frontier, which did not see the writes the content brings and so are late (below), are made again on top of it, with new clock readings, so that they see the frontier (except those of an id left for another copy, which that copy sends; storage.md section 5.9). Those that never left it keep their write ids and the device its keys. Once one of them is in a batch it sealed (it seals and sends what it wrote before it learns that it is behind), the others may hold that batch, set aside as late: the core makes them again under a new device id, and the device makes new keys (7.9). Sync then drops the own transactions it was handed and had not sealed, and is handed them again. Its sealed late batches stay set aside on the other devices while the snapshot counts. If it stops counting, which happens in the ordinary course when its signer is removed, they are taken back in beside the writes made again from them, so their effects count twice (threat-model.md section 5.3); a later version cuts the old id off at the frontier. A content larger than the option `maxSnapshotBytes` (section 16) is not taken either (`tooLarge`): the device opens it in memory.

**Late transactions.** A transaction is **late** if some snapshot that counts names in its frontier, for a device id `i`, a batch `n` whose transactions the transaction did not see, while the transaction lies above that frontier for its own device id. It did not see them when its `saw` number for `i` (0 if it names none) is below the last write number of batch `n`; it lies above the frontier when its first write number is above the last write number of the frontier's batch for its own id (0 if the frontier names none). A snapshot that counts says nothing here while another that counts covers it (names every device id of its frontier, each at the same write number or a higher one, and is not equal to it): what lies above the other saw both, and what lies within it was not late for the device that made it. So a device that joined later, and never heard of the earlier snapshot, judges as the others do once a newer one is made. Every device MUST quarantine late transactions (reason `late`) whenever it learns of such a snapshot, and MUST NOT take them in, whether it compacts or not; if one of its own transactions is late, it makes new keys (7.9). When a snapshot stops counting, the transactions it alone made late are taken back in (6.6): at once by a device that did not compact behind it, and by one that did only once a snapshot covering its compacted frontier counts (8.3). Until then, that device holds fewer writes than the others. A transaction from a device that was current throughout, and whose reports or batches reached the device that made the snapshot, is never late, because a snapshot frontier covers only stable batches and reaches each device's last settled report (8.4, "Content"). A device from which nothing came is left out when the relay has no snapshot to give ("When"): what it wrote without seeing the frontier is late. It is one that joined and never sent anything, or one whose reports and batches the relay hides ([threat-model.md section 5.2](threat-model.md)). Late ones also come from a device whose writes a reset brought back after others moved on, or from a snapshot published beyond what was stable by a device that is still current. So devices that hold the same snapshots, entries and batches hold the same writes, once every device that compacted has a snapshot covering its compacted frontier that counts, and compaction never meets a write that needs what it removed.

**The relay deletes covered batches** (those at or below the current snapshot's frontier) only after the snapshot has been current for its grace period (30 days by default, an operator setting), and keeps the highest deleted number per id. It answers `snapshotRequired` to a `fetchBatches` whose `since` is below a deleted number, with the current snapshot's id, or null if it has none. Since a snapshot covers only stable batches, every current device already holds them: only a joining device, or one restored from an old backup, ever needs one; the second starts again from it ("Using one").

Snapshots replaced by a newer one, or no longer current because their signer was removed, are deleted with their blobs after the same grace period, or the oldest at once when the relay keeps 64 ("Upload" above): a blob only if it was uploaded as snapshot content and no header the relay still keeps names it.

Vectors: `devicelist-018` (which snapshots count as the device list changes), `snapshot-001` (headers and the content key), `snapshot-002` (late transactions), `snapshot-003` (headers refused for their form).

## 9. Pairing

Pairing adds a new device `N` to a database through a current device `E`. `E` makes a code, which the app carries to `N` (as a QR code to scan, or as text to type; CairnDB returns the code and draws nothing). The two devices then talk through a **mailbox** on the relay: four write-once slots under a mailbox id that only holders of the code can compute.

A device's public keys are about 3.2 KB, too large for a QR code, so the code holds a secret and `E`'s side of the facts, and `N`'s keys travel through the mailbox, protected as below. ([ADR 0011](../decisions/0011-encryption.md) decision 4.5 describes the same direction.)

### 9.1 Scanned codes

- **The code:** the deterministic CBOR of `[1, secret bytes32, syncId bytes16, identity bytes32]`, with a fresh random secret. CairnDB returns these bytes; the app shows them as it likes.
- **Keys from the secret:** mailbox id = the first 16 bytes of `derive(secret, "pairing-mailbox", "")`; MAC key = `derive(secret, "pairing-mac", "")`.
- **A slot body** is the CBOR array `[payload bytes, mac bytes32]`, where `mac = HMAC-SHA-256(MAC key, slot (u8) || payload)`. A device MUST check the MAC in constant time and ignore a body that fails.

Steps:

1. `N` reads the code, makes its device keys for this database, and puts in slot 1 the payload `[deviceKeys]`. Its device id follows from its keys (6.1).
2. `E` reads slot 1 and checks it. CairnDB returns to `E`'s app that a device asks to join, with its fingerprint, and goes on once the app confirms. Anyone who saw the code within its lifetime (9.3) could have written slot 1 first, with keys of their own. CairnDB also returns `N`'s fingerprint to `N`'s app, so an app SHOULD show the same part of it, at least its first 16 hexadecimal digits, on both screens and ask the person to compare them before confirming (a relay working with someone who saw the code learns `N`'s keys from slot 1, and has the pairing's lifetime to search for keys of its own that match the digits: 8 digits can be matched in that time, 16 cannot); an app that confirms at once accepts that race ([threat-model.md section 5.14](threat-model.md#514-pairing)). `E` then adds `N` with `addDevice`, with grants of every epoch it holds (6.5), and once the relay has stored the `addDevice` puts in slot 2 the payload `[addEntry bytes32, held map<bytes16, uint>]`: the hash of the `addDevice` and its batch vector. If the relay refuses the `addDevice`, the pairing fails and `E` writes nothing in slot 2.
3. `N` reads slot 2, logs in (retrying with backoff while the relay answers `notDevice`), fetches the entries, checks that the list's `create` names the code's identity and sync id and that the entry `addEntry` adds its own keys, and joins (7.3).

The relay sees the mailbox id and the bodies but cannot compute the MAC key, so it cannot change `N`'s keys or `E`'s answer.

### 9.2 Typed codes

- **The code:** 12 characters of Crockford base32 (`0123456789ABCDEFGHJKMNPQRSTVWXYZ`) holding a 60-bit random secret, most significant bits first. When reading one, CairnDB ignores case, spaces and hyphens and reads `I` and `L` as `1` and `O` as `0`; anything else is `invalidValue`. The secret, as key material, is the 8-byte big-endian number.
- **Mailbox id:** as for scanned codes, from this secret.
- Sixty bits are too few to keep a MAC safe from a relay that tries every secret, so the facts are exchanged with a commitment before they are revealed, and the person compares a short code on both screens, as [ADR 0011](../decisions/0011-encryption.md) decision 4.5 requires.

Steps, with `H` the labelled hash of section 2:

1. `N` makes its keys and a random 32-byte `rN`, with `payloadN` = CBOR `[deviceKeys]`, and puts in slot 1 `commitN = H("pairing-commit", payloadN || rN)`.
2. `E`, after reading slot 1, makes a random `rE`, with `payloadE` = CBOR `[syncId, identity, held]` (`held` its batch vector), and puts in slot 2 `commitE = H("pairing-commit", payloadE || rE)`.
3. `N`, after reading slot 2, puts in slot 3 the CBOR `[payloadN, rN]`.
4. `E` reads slot 3 and checks it against `commitN`, then puts in slot 4 `[payloadE, rE]`.
5. `N` reads slot 4 and checks it against `commitE`.
6. Both compute the **comparison code**: the first four bytes of `H("pairing-code", commitN || commitE || rN || rE)`, read as a big-endian number, modulo 1,000,000, written as six digits with leading zeros. CairnDB returns it to each app. Only after the app on `E` confirms that the person saw the same code on both devices does `E` add `N` with `addDevice` and grants of every epoch it holds; it writes no further slot. `E` tells its app that `N` is added only once the relay has stored the `addDevice`; if the relay refuses it, the pairing fails. `N`, once its own app confirms, logs in (retrying with backoff while the relay answers `notDevice`), fetches the entries, finds the `addDevice` of its own keys, checks that the list's `create` names `payloadE`'s identity and sync id, and joins (7.3), catching up at least to `payloadE`'s batch vector.

Each side commits before it sees the other's random value, so a relay in the middle gets one guess at a six-digit code per pairing: one chance in a million.

### 9.3 Ending a pairing

- A pairing lasts `pairingLifetime` from the side's start: from 1 minute to 10 minutes, 10 by default (section 16). The upper bound is a safety floor. The relay deletes a mailbox 10 minutes after its first put (9.4), and its slots can then be written again. The cap bounds each side's pairing to a mailbox life it starts itself or that starts after it: `N` makes the first put of its own pairing. One case is left: anyone who saw the code can make the first put early, so the mailbox may be deleted before a new device that scanned late ends its pairing, and its slots may be written again in the meantime; the fingerprint or comparison code shown on both screens is then what stops a stranger. A shorter lifetime leaves a shown code usable for less time. A lifetime shorter than the partner's acts as a cancel on that side: with a typed code, `E` may still add `N` after `N`'s pairing ended, leaving a device whose keys nobody holds, which `E`'s app can offer to remove. Either app may cancel its side at any time; the other side then runs out of time. A cancel after `E` added `N` leaves `N` added, and CairnDB returns `N`'s fingerprint so the app can offer to remove it.
- **Timings.** Each side reads an empty slot again after 1 second, doubling up to 8 seconds, and from 1 second again after each step: about 10 reads in the first minute and 8 a minute after, within the relay's limit (section 14). A reply that comes after the pairing's lifetime is ignored, since the mailbox may be gone. A relay error with a retry time sets the next read. These read times are fixed: they have no trade-off for an app. A new device that joined and is not added yet (9.1 step 3, 9.2 step 6) logs in again after `joinRetry.first` (5 seconds by default), doubling up to `joinRetry.max` (60 seconds).
- **Not added in time:** someone who saw a scanned code may have answered in slot 2 first, or `E`'s person cancelled after `N`'s confirmed, so a new device that joined may never be added. Once 10 minutes after its pairing's end have passed (the longest lifetime, whatever this device's, so that a partner with a longer one still had time to add it), the join fails on the relay's word, seen after that time, that the device is not added: a full entries fetch whose list does not add it (for a scanned code, does not hold `addEntry` adding it), or a login refused with `notDevice`. The clock alone never ends it: a device offline or paused past that time, or a relay that does not answer, only delays the join, and a device the list adds joins whenever it learns so. CairnDB then stops syncing the database and returns the error; the app drops the keys `N` made and the joining database, and may pair again.
- **A restart of `E`:** a pairing lives in memory, so a restart ends it. If `E` restarts after its app confirmed and before the relay stored the `addDevice`, the entry is still sent from the outbox; once the relay stores it, CairnDB returns the error with reason `interrupted` and `N`'s fingerprint, so the app can offer to remove `N`.
- Every way a pairing fails is the error `pairingFailed` ([data-model.md section 10](data-model.md#10-errors)), with a reason: `expired` (its lifetime passed), `tampered` (its lifetime passed after a slot held a body that failed its check), `slotTaken`, `addRefused` (the relay refused `E`'s `addDevice`), `notAdded`, `interrupted`, `invalidValue` (`N` already syncs the code's database, or cannot join it), or the name of the relay's error for a mailbox request.

### 9.4 The mailbox on the relay

- `mailboxPut` and `mailboxGet` need no login. A slot can be written once; a second put with other bytes gets `slotTaken`, one with the same bytes `ok`. `mailboxGet` of an empty slot returns null.
- A mailbox exists from its first put for 10 minutes, then the relay deletes it. Bodies are at most 16 KiB.
- The relay limits mailbox requests per IP address, an IPv6 address by its /64 (section 14), and keeps no other record of them.

Vectors: `pairing-001` (scanned) and `pairing-002` (typed).

## 10. The relay

### 10.1 What it stores

Per database: the entries and the state computed from them; the SHA-256 of what its admission was counted under (10.3), if anything; grants; for each device id, the batches by number with their epoch, and the highest number deleted; the latest report per fingerprint; the current snapshot header and those it replaced, until deleted; blobs, each with the fingerprint that uploaded it and the marks of attachment content asked to be deleted (4.1); storage used; creation time. Outside databases: sessions (a hash of each token, its fingerprint, its databases, its expiry) and mailboxes. The relay MUST NOT write IP addresses to its database or logs; it MAY keep them in memory for rate limits.

The relay stores an object and commits before it tells anyone of it (`heads`), so a device never hears of a batch it then cannot fetch.

### 10.2 `putBatches`

For each batch in order, the relay reads its header (encryption.md section 9.3) and gives the first of these results that applies:

1. The header is malformed, or names another sync id: `malformed`.
2. The batch is larger than the limit (section 14): `tooLarge`, with the limit.
3. Its device id is not a device id of a device known in the list: `unknownDevice`.
4. Its device id belongs to a removed device and its number is above the cut-off: `beyondCutoff`, with the cut-off number.
5. The relay holds a batch under this device id and number: stored (`0`, value 1) if the bytes are the same; otherwise `conflict`, with the SHA-256 of the stored bytes.
6. The number is not one above the highest stored or deleted for this device id: `gap`, with the number expected.
7. The epoch is above the highest epoch of the list: `unknownEpoch`, with the highest epoch.
8. The database's quota would be passed: `quotaExceeded`.
9. Otherwise it is stored (`0`, value 0).

The uploader may be any current device: a device passes on others' batches (7.5). The relay cannot check a batch's signature, which is inside the seal; a current device that uploads junk under another's number makes the real batch meet `conflict`, which devices report as `batchConflict`, or as `equivocation` when both batches are validly signed (7.5), before making new keys. A current device can do worse than that anyway ([threat-model.md section 5.3](threat-model.md#53-an-unlocked-device)).

Vector: `relay-001`.

### 10.3 Other requests

- **`appendEntries`:** each entry is checked as 6.2 and 6.7 say (the race window and the entry limits included), in order; each grant then needs its epoch's entry (`unknownEpoch`), its sync id (`malformed`), and a maker that is the identity or a device of the list (`invalidEntry`), and must fit the quota, the limit of 64 grants of one epoch's key per recipient, and the limit of 16,384 grants per recipient in a database (`quotaExceeded`; section 14); a grant the relay holds already is stored again, outside all three. The relay does not open grants. A current device that fills another's grants of an epoch keeps that epoch's key from reaching it; the next epoch, which the attacker's removal starts, has room again, unless the attacker started and filled enough epochs to reach the 16,384, which outlasts its removal ([threat-model.md section 5.3](threat-model.md#53-an-unlocked-device)). Results come in order, entries first. The relay stores an entry and the grants sent with it together.
- **`putReport`:** the header's fingerprint MUST be the signer of the session for that sync id (else `notDevice`), its epoch one of the list (else `unknownEpoch`), and its sequence as 8.1. The relay cannot check the signature inside the seal; devices do.
- **Admission.** Who may create a database is the operator's policy, outside this protocol: open, a token in `admission` that the operator checks (for example one the app's own server signs), or closed. The open-source relay offers these three, and limits an open relay to a few databases a day from one IP address (an IPv6 address by its /64). The project's public demo relay is for trying example apps only: no promise of uptime, data may be deleted, low limits.
- **Admission by token.** The open-source relay's token, which the app's server makes for one database when its device is about to create it: the version `1` (1 byte), the sync id (16 bytes), the expiry in milliseconds since the Unix epoch (8 bytes, big-endian), the length `n` of the subject (1 byte, at most 64) and the subject (`n` bytes: the app's own opaque id for the account the database is for, or none; not personal data such as an email address, since the relay keeps its SHA-256), then `HMAC-SHA-256(key, "cairndb/admission-token" || 0x00 || every byte before)` (32 bytes). The label is deliberately outside suite 1's `cairndb/s1/` names: the token is an agreement between the relay and the app's server, which no encryption suite of the data changes, and whose own version is its first byte. The key is 32 random bytes that the operator gives the relay and the app's server; the relay may hold several, all for that one app's server, to move from one to the next, and the quota below counts a subject the same under each. The relay MUST refuse with `admissionRefused` a token of another length or version, one whose MAC no key gives (compared in constant time, before any field is trusted), one for another sync id, one whose expiry is not after its time, and one whose expiry is further ahead than it allows (the open-source relay: an hour by default, an operator setting), so that a server that writes the time in another unit does not make tokens that never expire. A relay compares the expiry with its own clock, so the app's server and the relay keep their clocks close. A token is a bearer credential for one sync id: whoever holds it while it is valid may create that database, under an identity of their own. The app's server, the device and the relay keep it as secret as a session token and never log it; one that leaks lets someone take that sync id first, which only stops the device from creating its database there (it then makes a new sync id). It is not bound to the identity, since a signed-in user could ask for a token naming any identity. A token creates only the database it names, so one sent again meets `databaseExists`; the app's server should give tokens that expire within minutes. A device refused reports it (section 13), so the app can ask its server for a new token. Vector: `admission-001`.
- **Quotas:** the operator sets bytes per database and databases per admission value (with tokens, per subject; a token with no subject is not counted). A database's bytes are its batches, grants, reports, snapshot headers and blobs (a blob at its full size from its first part); a batch, grant, snapshot header or blob that would pass the quota is refused (a report takes the place of its device's last one, so reports stay at one per device). A refused upload stores nothing.
- **Deletion:** batches above a cut-off, 90 days after the cut-off was last set or moved (6.7); covered batches and replaced snapshots after the grace period, the oldest replaced one earlier when 64 are kept (8.4); mailboxes after 10 minutes; a snapshot's blob when its uploader asks and no stored header names it, and attachment content a grace period after a current device asks, unless that device is removed first (4.1, 7.10); a blob not yet whole when a current device asks, or a while after its last part was stored (7 days by default, an operator setting of at least a day, so that an upload can go on for its session token's life), after which a `HEAD` finds none and the device uploads it again from the start. A database the operator deletes is gone for every device; devices keep their copies.

Vector: `relay-002` (entries the relay accepts and refuses).

## 11. The developer's own storage

### 11.1 The interface

Instead of a relay, the app MAY give CairnDB an object store with four operations:

| Operation | Does |
|---|---|
| `put(key, bytes)` | Stores the bytes, given whole or as a stream, at the key. Storing the same bytes again is harmless. |
| `get(key, offset)` | Returns the bytes from `offset` (0 when left out) to the end, as a stream, or nothing. |
| `list(prefix, after, limit)` | Returns up to `limit` keys that start with `prefix` and come after `after`, in byte order, each with the time the store says it was written. |
| `delete(key)` | Removes the key. |

Keys are ASCII. Object stores of the usual kinds (on a server, in the cloud, or a folder) offer these operations; how the app authenticates to its store is the app's business.

### 11.2 Keys

Everything in hexadecimal is lower-case; numbers are 16 hexadecimal digits, so that byte order is number order.

| Key | Holds |
|---|---|
| `cairndb/v1/{syncId}/entries/{hash}` | A device list entry |
| `cairndb/v1/{syncId}/grants/{recipient fingerprint}/{SHA-256 of the grant}` | A grant |
| `cairndb/v1/{syncId}/batches/{deviceId}/{number}/{SHA-256 of the sealed batch}` | A sealed batch |
| `cairndb/v1/{syncId}/reports/{fingerprint}/{sequence}/{SHA-256 of the report}` | A report |
| `cairndb/v1/{syncId}/snapshots/{SHA-256 of the header}` | A snapshot header |
| `cairndb/v1/{syncId}/blobs/{address}` | A blob |
| `cairndb/v1/identities/{identity fingerprint}/{syncId}` | Empty: lets recovery find the database |
| `cairndb/v1/mailboxes/{mailbox}/{slot}/{SHA-256 of the body}` | A pairing slot body |

Each key names its object's content, so no key ever holds two different objects and nothing can be overwritten or taken by someone else first. Two objects where one is expected show up as two keys: two sealed batches under one device id and number (the device checks both, and if both are validly signed it keeps them as proof and reports `equivocation`), or two bodies in one mailbox slot (pairing fails, as `slotTaken` would). A store has no compare-and-set, so the **current snapshot** there is the one that counts whose frontier numbers add up to the most, the lowest hash among equals; the late rule (8.4) uses every snapshot that counts anyway.

Vector: `storage-001` gives the keys of a set of objects.

### 11.3 How devices use it

- Devices check what a relay would have checked, as far as it concerns what they read: entries as 6.2 says, batches against cut-offs and the device list. A device ignores objects that fail. The relay's extra refusal of 6.7 (an entry signed by a device removed since) does not apply: with a store every device reads the same objects, so each keeps every authorised entry and the rules of 6.4 decide its effect, which keeps all devices in agreement.
- New objects are found by listing: entries (all keys; the list is small), batches per device id after the batch vector, reports per device. Devices list on the timer and when the app asks; the store pushes nothing.
- Times come from `list`. Batches above a cut-off are deleted after 90 days by any current device. A device that makes a snapshot deletes, after the grace period, the batches it covers and the snapshots its frontier is above, and the blob of a snapshot it drops (8.4, "Upload") once it has listed the stored headers and none names it. Mailbox slots are deleted by the device that read the last slot, and by any device that finds one older than 10 minutes. A device writing a report deletes its own reports but the latest two. Attachment content is deleted as 7.10 says.

### 11.4 What a store cannot do

The documentation states these limits plainly:

- **It refuses no one.** A removed device that still has the app's credentials for the store can write entries and batches, and delete objects; devices put back, from what they hold, the entries and batches that disappear (not attachment content, which no device need hold, 7.10) (as they pass on batches to a relay, 7.5), but objects only it held are lost. Devices ignore what is not authorised, but a removed device can still sign removals as if it had not yet learned of its own removal; those count (6.4), and the person may need a reset with the recovery words (7.8). The app should take a removed device's store credentials away; CairnDB returns the removal as data so it can.
- **It pushes nothing.** Other devices see changes at their next listing.
- **It keeps no quota** and runs no grace period on its own.

## 12. State machines

### 12.1 A device, per relay or store

| State | What happens | Moves to |
|---|---|---|
| `off` | Sync is off or paused for every database here | `connecting` when the app starts sync |
| `connecting` | Opening the WebSocket (or, for HTTPS and stores, the first request) | `loggingIn`; `waiting` on failure, or when it takes too long (4.2) |
| `loggingIn` | `challenge`, `login` (7.1) | `catchingUp`; `waiting` on a network failure; per database, retried a little later on `notDevice` or `unknownDatabase` while joining (section 13) and after a retry code (7.1), and `stopped` on `notDevice`, `deviceRemoved`, `badLogin`, `unknownDatabase` otherwise |
| `catchingUp` | For each database: entries and grants, batches while `more`, taking in, then sending what waits (7.4 to 7.6) | `live` when nothing is due; `waiting` on failure |
| `live` | Waiting for `heads` (or the timer), the batching window, or the app; each runs the steps of `catchingUp` for that database | `catchingUp`; `waiting` on failure; `off` when the app stops |
| `waiting` | Backoff (4.2) before connecting again; with no network, until the platform says it is back | `connecting` |
| `stopped` | A database needs the app: removed (it still tries to log in once a day, 7.8), unknown, refused login, `unsupportedVersion`, or `needsReset`. Others on the same relay carry on | `off` when the app stops sync; `connecting` after the app changes something (for example after a reset) |

A device MUST NOT drop a transaction or a sealed batch because of an error. Its log keeps everything, and the next exchange sends what is left.

### 12.2 The relay, per connection

| State | Accepts | Moves to |
|---|---|---|
| `new` | Sends `challenge`; accepts `getChallenge`, `login`, `createDatabase`, `mailboxPut`, `mailboxGet`, `ping` | `ready` on a login that opened a database; closed after a refused login, 90 seconds of silence, or 60 seconds with no login since it opened or since its last `mailboxPut` or `mailboxGet` that was not refused with `rateLimited` (a pairing's mailbox reads keep it open); closed on `goodbye` `unavailable` when the relay stops |
| `ready` | Every request for the databases the sessions opened (one session per sync id); `login` again to open more | closed on `goodbye` (`sessionExpired`, `deviceRemoved`, or `unavailable` when the relay stops, 4.2) or silence |

When a device is removed or reset away, the relay sends its connections `goodbye` `deviceRemoved` and closes them, and its tokens stop working.

## 13. Errors

Each error has a code, a name, the `value` it carries, and what a device does about it: **retry** (later, with backoff), **fix** (send what is missing, then try again), **report** (stop that item or database and tell the app), or **login** (log in again).

| Code | Name | Value | When | Device |
|---|---|---|---|---|
| 1 | `malformed` | null | A message or object is not in its form | report: a bug |
| 2 | `unsupportedVersion` | uint: highest version served | The relay does not serve the version, or a kind is unknown | report: update the app |
| 3 | `unauthenticated` | null | No login, an old or used nonce, or a token that is not valid | login |
| 4 | `badLogin` | null | The login signature does not check | report |
| 5 | `notDevice` | null | The signer is not a device of the database | retry while joining (9.1); report otherwise |
| 6 | `deviceRemoved` | null | The signer was removed | report: this device is removed |
| 7 | `unknownDatabase` | null | No database has this sync id | retry while joining (the partner's `createDatabase` may not have reached the relay yet); report otherwise |
| 8 | `databaseExists` | null | `createDatabase` for a sync id in use | report (a new sync id is random, so this is a bug) |
| 9 | `admissionRefused` | null | The relay's admission policy said no | report |
| 10 | `gap` | uint: number expected | A batch number leaves a gap, or a snapshot's frontier names a batch above what the relay holds (8.4) | fix: send from that number; for a snapshot, take a frontier the relay holds |
| 11 | `conflict` | bytes32: SHA-256 of what is stored | Other bytes are stored under the same batch number, or a report's sequence is not new | report (7.5) |
| 12 | `unknownEpoch` | uint: highest epoch known | A batch or grant of an epoch the list does not have | fix: send the entry first |
| 13 | `unknownDevice` | null | A batch of a device id that no device of the list has | fix: send the entry first |
| 14 | `unknownParent` | bytes32: a missing parent | An entry whose parent the relay lacks | fix: send the parents first |
| 15 | `invalidEntry` | null | An entry or grant that fails 6.2, 6.3 or 10.3 | report |
| 16 | `beyondCutoff` | uint: the cut-off | A batch of a removed device above its cut-off | drop the batch |
| 17 | `snapshotRequired` | bytes16 \| null: current snapshot id | Batches asked for were deleted | fix: take the snapshot; with null, make one if current, or wait (8.4) |
| 18 | `snapshotConflict` | bytes16 \| null: current snapshot id | `previous` is not the current snapshot, or a frontier number is below the current snapshot's | fetch the current snapshot; a device keeping its compacted frontier covered makes one again (8.3), any other drops this one |
| 19 | `blobNotFound` | null | No such blob | report for that blob |
| 20 | `tooLarge` | uint: the limit | Over a limit of section 14 | report for that item |
| 21 | `rateLimited` | uint: milliseconds | Too many requests, or more device list entries than 6.7 allows | retry after at least the value |
| 22 | `quotaExceeded` | null | The database's quota is used up, or, for a grant, its recipient holds as many grants of its epoch, or in all, as the relay keeps (section 14) | report |
| 23 | `unavailable` | uint: milliseconds | The relay cannot serve now | retry after at least the value |
| 24 | `internal` | null | A fault in the relay | retry |
| 25 | `sessionExpired` | null | The session is over (in `goodbye`) | login |
| 26 | `slotTaken` | null | A mailbox slot holds other bytes | report: pairing failed |
| 27 | `addressMismatch` | null | A blob's SHA-256 is not its address | retry once, then report |
| 28 | `badSignature` | null | An entry's, snapshot's or other object's signature does not check (6.2) | report |
| 29 | `unsupportedSuite` | uint: the highest suite served | An entry, grant or batch of a suite the receiver does not know ([ADR 0011](../decisions/0011-encryption.md)) | report: update the app |

Messages carry no text: what a device shows is the app's choice, from the code and the data of section 15.

## 14. Limits

These limits stop memory exhaustion and abuse. A relay MAY set lower ones for uploads and returns its own in `tooLarge`; devices MUST accept the sizes given here.

| Item | Limit |
|---|---|
| A transaction's canonical encoding | 4 MiB (4,194,304 bytes), refused before it is decoded; the core refuses an app transaction over 4 MiB less 64 bytes when it is written, whether or not sync is on ([storage.md section 5.5](storage.md#55-taking-in-a-transaction-from-another-device)) |
| A sealed batch | 5 MiB (5,242,880 bytes) |
| A message | 6 MiB (6,291,456 bytes); a WebSocket message above it closes the connection with code 1009. A device whose WebSocket can be given a limit MUST give it this one, so that a message above it is not read into memory, and MUST NOT offer compression ([RFC 7692](https://www.rfc-editor.org/rfc/rfc7692)), with which a small message can unpack to any size; a browser's WebSocket allows neither, so there the device drops the message once it came |
| Memory to read a message | A receiver SHOULD NOT take more than 4 bytes of memory for each byte of a message, plus 256 KiB, to read it, and refuses with `tooLarge` a message (of many tiny items) that would take more. The reference reads fields straight into their values and counts each piece of memory with what the allocator adds; real messages take less |
| `maxBytes` in `fetchBatches` | at most 4 MiB; at least one batch is returned, so a reply stays under a message's limit |
| Entries or grants in one `entries` or `grants` reply | 4 MiB, then `more` |
| Parents of an entry | 256 |
| Device list entries | 100 a day per device, 10,000 per database (6.7) |
| Entries kept aside for missing parents | 4,096 and 16 MiB per database, each for at most three exchanges (6.2) |
| Refused entries a device remembers | 4,096 per database, the oldest forgotten first (6.2) |
| Batches kept in memory while they wait (7.6) | `catchUpMemory` per database, all waiting batches together |
| Batches in one `putBatches` | 256 |
| Entries in one `appendEntries` | 64, each at most 64 KiB; grants at most 256 |
| `heads` and `want` in `fetchEntries` | 64 each |
| Sync ids in one `login` | 1 for a device; 256 for the identity |
| Sync ids in one `getHeads` | 256 |
| A report | 64 KiB |
| A snapshot header | 64 KiB; a device refuses a larger one with `tooLarge`. At most 16 hashes of its `heads` may name entries the relay does not hold (8.4) |
| Snapshot headers the relay keeps | 64 per database, the current one and those replaced and not yet deleted; one more deletes the oldest replaced one at once (8.4) |
| Grants the relay keeps | 64 of one epoch's key per recipient, and 16,384 per recipient, in a database; one more is refused with `quotaExceeded` (10.3). The grants sent with `createDatabase`, all from the database's creator, are stored without this check |
| `have` in `fetchGrants` | 16,384 hashes |
| A mailbox slot | 16 KiB; 10 minutes |
| Requests waiting for replies on one connection | 32; past that the relay either answers each further one `rateLimited` or reads no more from the connection until it has answered one |
| Logins | 10 a minute per IP address; an IPv6 address counts by its /64 |
| Mailbox requests | 60 a minute per IP address; an IPv6 address counts by its /64 |
| Batches stored | 50 a second per device, bursts of 500 |
| Blobs | an attachment's stream: at most 4,363,141,174 bytes, the stream of 4 GiB of content (encryption.md section 10); a relay MAY set a lower limit and answers a larger upload with `tooLarge` and its limit; snapshots up to the operator's quota |
| A retry time in `goodbye` or an error | at most 24 hours; a device treats a larger value as 24 hours |

A relay MAY also limit its open connections, HTTP requests a second, databases created a day and blob transfers in flight per IP address or per session (an IPv6 address by its /64, or a wider block for transfers), and its memory for requests and replies in flight, overall and per IP address, answering a reply it has no memory for with `rateLimited` and the wait. Replies that wait to be read SHOULD NOT use up the memory other connections' messages wait for. It MAY read no more of a WebSocket while its replies are unread, MAY close one with many pushes unread, and MAY refuse a message over a smaller size (the reference: 256 KiB) on a connection with no login, with `tooLarge`, the limit and code 1009. Past a limit it answers HTTP 429 with `rateLimited` and the wait, reads no more until there is room, or, for a connection it cannot answer, closes it; a device treats a closed connection as a network failure and reconnects with backoff (4.2).

## 15. Sync status for the app

CairnDB is a library: it returns the status as data and emits an event when it changes, and the app decides what, if anything, to show ([ADR 0012](../decisions/0012-sync-protocol.md) decision 9). Names are API-neutral; each binding spells them in its language's style.

On a removed device, making a pairing code and removing a device fail with `deviceRemoved`. Starting, pausing and stopping sync, and asking it to run now, do not: a removed device with sync on still logs in once a day, so it learns if a reset brings it back (7.8).

**Per database:**

| Field | Holds |
|---|---|
| `state` | `off`, `joining`, `connecting`, `syncing`, `upToDate`, `waiting` (backoff or no network, or transactions that cannot be sealed yet, as when this device lacks the current epoch's key, 6.5, a batch that waits for a key, or a current device's batch that was refused), `stopped`. Never `upToDate` while such transactions or batches wait |
| `pendingUp` | Own transactions not yet acknowledged by the relay or store |
| `pendingDown` | Batches the relay announced that are not yet held, without those above a removed device's cut-off |
| `pendingEntries` | Device list entries this device sends that the relay has not yet stored: its removals, a leave, a reset, new keys, entries from pairing, and entries it passes on |
| `identityNeeded` | A reset waits to be sent and the identity's keys are gone, after a restart: the app asks for the recovery words (7.8) |
| `leaving` | The app asked this device to leave, and the entry waits for `pendingUp` to reach 0 (7.7) |
| `snapshot` | The id of the relay's current snapshot, as the device last learned it, or none (8.4) |
| `waitingFor` | Transactions held back, with the device ids they wait for (7.6) |
| `lastExchange` | Time of the last exchange that succeeded |
| `error` | The last error: its name (section 13), and when the device will try again, if it will |
| `notices` | The list below, each with its data, until the app clears it |
| `devices` | The list below |
| `pendingAttachments` | Attachment content this device must still upload: how many streams, and their bytes (7.10) |

**Each device of the list:** its fingerprint; its device ids; whether it is this device; `current` or `removed`; the entries that added it and who signed them; for a removed device, the removal's time as its remover's report gave it (the first report read from the remover that holds the removal; none for a removal by a reset; the device keeps it in memory, so after a restart it is the first such report read again) and the devices it added that stay current; the time and schema version of its latest report; `blocksCompaction` if it is current and has no settled report.

**Notices:**

| Notice | Data | Means |
|---|---|---|
| `deviceRemoved` | the removing device | This device was removed; sync for the database stops |
| `needsReset` | — | No device is current; only the recovery words can go on (7.8) |
| `resetAdvised` | the removals not trusted, the disputed device ids | Devices removed each other, a device left while another removed it (7.7), a removal that does not stand, on early parents, removed devices added later, or a device signed two histories; some writes stay set aside until a reset settles it (6.4 step 9). Also when only a removed device held the key of a batch that counts (7.8) |
| `reinstated` | — | A reset kept this device after it had been removed, and the relay stored it; sync goes on (7.8) |
| `resetNotMade` | `listChanged`, or the error's name | The reset the app asked for was not made and nothing was signed: a device chosen to keep is no longer current in the list the relay holds, or the reset could not be made (7.8 step 2); the app asks the person again |
| `batchConflict` | device id, batch number | The relay holds another device's bytes under this device's batch number (7.5) |
| `equivocation` | device id, batch number | A device's keys signed two different batches (6.6, 7.5); writes beyond the point were set aside |
| `forkSuspected` | the report's device | The relay seems to show this device another history (6.8, 8.1) |
| `relayFault` | the device id and batch number | The relay answered `conflict` with bytes that no holder of the epoch's key made (7.5); this device keeps its keys and tries again |
| `quarantined` | how many transactions, why (`removed`, `late`, `schemaMismatch`, `invalidValue`) | Writes were set aside, as storage.md section 5.7 says |
| `batchRefused` | device id, batch number, the error's name | A batch the relay sent failed the checks of [encryption.md section 9.4](encryption.md#94-taking-in-a-batch); the device does not take it in, and fetches it again at the next exchange. There is none for one above a removed device's cut-off that no key opens |
| `invalidEntry` | the entry's hash | A device list entry failed its checks |
| `unsupportedVersion` | — | Another device uses a newer protocol or entry kind; this app needs updating |
| `attachmentNotUploaded` | the attachments (collection, key, id), the error's name | The remote store refused this device's content: `tooLarge` or `quotaExceeded`, or, when another device's blob of other bytes at its address could not be replaced, or the store refuses the right bytes, `addressMismatch` or the error the relay refused the delete with (`conflict` when it only marked it); it keeps the content and tries again (7.10). Or `tampered`: the bytes on this device are damaged, and are not sent again while the database is open. There is one such notice for each reason, naming every attachment concerned: another refusal for the same reason adds its attachments to it until the app clears it. |
| `attachmentNotDownloaded` | the attachments (collection, key, id), `addressMismatch` or `tampered` | Downloaded content was not the attachment's: the store's bytes were wrong (tried again later), or the device that put it made it so (never tried again) (7.10) There is one such notice for each reason, naming every attachment concerned: another refusal for the same reason adds its attachments to it until the app clears it. |
| `snapshotNotTaken` | snapshot id, reason | A snapshot the relay named is not taken, and batches the relay deleted stay out of reach (8.4). It is not asked for again after `refused` (the core refused its content) or `tooLarge` (its content is larger than `maxSnapshotBytes`), and less and less often after `addressMismatch` (the relay gave other bytes) |

**Helpers** the app calls: start, pause and stop sync; `flushSync` (end the batching window now); `syncNow` (exchange now); make a pairing code and read one (section 9); the comparison code and confirming it; cancelling a pairing (9.3); remove a device; leave (7.7); reset with the recovery words; give new device keys (7.9). Each returns data or an error; none decides what the person sees.

## 16. Options

Every trade-off is an option with a default ([ADR 0012](../decisions/0012-sync-protocol.md) decision 10). Names are API-neutral.

| Option | Values | Default |
|---|---|---|
| `sync` | `on`, `off`, per database; `pause` and `resume` at any time | `off` |
| Per collection | a local-only collection never syncs ([data-model.md section 3.1](data-model.md#31-local-only-collections)) | synced |
| `relay` or `store` | a relay origin, or an object store (section 11) | none: the app gives one to turn sync on |
| `when` | `live`, `interval`, `manual` | `live` |
| `interval` | milliseconds between exchanges with a store, over HTTPS, or in `interval` mode | 30,000 |
| `batchWindow` | milliseconds, 0 or more (0: no transaction waits for a window) | 2,000 |
| `steadyBatchWindow` | milliseconds, 0 or more: the window after 5 batches in a row (7.5). One below `batchWindow` counts as that; with a `batchWindow` of 0 it does nothing | 10,000 |
| `maxBatchBytes` | bytes of canonical encodings per batch, from 64 KiB to 4 MiB | 1 MiB |
| `catchUpMemory` | bytes of fetched batches held while waiting (7.6), for each database, at least 8 MiB | 64 MiB |
| `reportInterval` | milliseconds, at least 10,000; a report that another device waits for goes after 60,000 if this is longer (8.1, "When") | 3,600,000 |
| `waitingBatchAge` | milliseconds a fetched batch waits for its grant or entry before it is fetched again (7.6), at least 1,000 | 600,000 |
| `compaction` | `on`, `off`. Turning it on needs, besides the core's compaction: a core that refuses writes that did not see what it compacted (storage.md section 5.8), the pinning rule of 8.3 with `resetAdvised`, compaction bounded per call, and a settled way to translate writes for a later schema version on a device that compacted (storage.md section 5.8, "Limits"). It stays `off` while that last one is not settled; snapshots do not need it | `off` |
| `snapshotTransactions` | transactions that became stable since the current snapshot before a device makes one, once their batches are as large as that snapshot (8.4), at least 1 | 10,000 |
| `snapshotBytes` | sealed bytes of those batches, at least 1 | 64 MiB |
| `maxSnapshotBytes` | the largest snapshot content, by the size its header gives, that a joining device downloads and opens in memory (8.4, "Using one"); one larger is not taken, with `snapshotNotTaken` (`tooLarge`); at least 1 MiB. In WebAssembly, whose memory ends at 4 GiB, a value above 1 GiB counts as 1 GiB | 1 GiB |
| `keepAlive` | milliseconds without sending before a `ping` (4.2), from 5,000 to 60,000 (under the relay's 90 seconds) | 25,000 |
| `deadAfter` | milliseconds without a message from the relay before the connection is dead (4.2; longer for a large message on a slow link), from twice `keepAlive` to 600,000 | 60,000 |
| `replyTimeout` | milliseconds a request waits for its reply once its turn came, before the connection is closed (4.2; longer for a large message on a slow link), from 10,000 to 600,000; a connection gets as long to open, and at least 30,000 | 60,000 |
| `reconnect` | `first` and `max`, milliseconds of the backoff before connecting again (4.2); `first` at least 1,000, `max` at least `first` and 10,000, at most 24 hours | 1,000 and 60,000 |
| `joinRetry` | `first` and `max`, milliseconds of the backoff before a joining device that is not added yet logs in again (9.3); `first` at least 5,000, `max` at least `first` and 10,000, at most 24 hours; one joining database then stays within section 14's logins a minute | 5,000 and 60,000 |
| `retryLater` | milliseconds before a request refused with an error to fix, or to report for one item, or with a retry error that gave no time, is tried again (section 13); from 1,000 to 24 hours | 60,000 |
| `pairingLifetime` | milliseconds a pairing lasts (9.3), from 60,000 to 600,000 | 600,000 |
| `connection` | `shared` (one per relay), `perDatabase` | `shared` |
| `attachmentStore` | `sync`, an attachment store of the app's (7.10), or `none` | `sync` |
| `attachmentDownload` | `onDemand`, `all`, or `upTo` with a size in bytes: when content is downloaded without the app reading it (7.10) | `onDemand` |
| `attachmentRetryMax` | the longest wait, in milliseconds, before content that `attachmentDownload` wants and the store does not have is asked for again without a read, and the first wait after bytes that came were thrown away, which then doubles (7.10); one shorter than `retryLater` counts as that; from 1,000 to 24 hours | 3,600,000 |
| `transferTimeout` | milliseconds a request of an attachment's transfer, a part of at most 1 MiB, waits for its answer before it is forgotten and tried again after `retryLater` (7.10), from 10,000 to 24 hours; a link slower than about 3.5 KB/s needs more than the default. A binding MAY give the requests of a snapshot's content the same time for each MiB they move, and ends each a little earlier, to tell the failure in time | 300,000 |

`sync`, `relay` or `store`, `attachmentStore`, `attachmentDownload` and the per-collection choice are given for each database; every device of a database gives the same `attachmentStore` (7.10). Every other option is given once for each connection, and every database synced on it uses it: with `connection` `shared`, once for each relay or store; with `perDatabase`, for each database's own connection, so a database that needs other values syncs on a connection of its own.

In every `when` mode the connection stays open while sync runs, the device's own batches go once sealed, and the app can ask for an exchange (`syncNow`). In `live` a `heads` push starts an exchange; in `interval` the interval does, and in `manual` only the app; there a push only updates the status (section 15).

Relay operator settings (not app options): its public origin (7.1), admission policy, quotas, the snapshot grace period (default 30 days), the attachment grace period (default 30 days, at least 7, 4.1), how long a blob not yet whole is kept (default 7 days, 10.3), the race window (default 10 minutes, 6.7), device list entry limits (6.7), rate limits below section 14's, allowed origins for browsers (CORS).

An option outside its values is refused with `invalidValue`, and the message names the option.

Some protocol timings are fixed, as they have no trade-off for an app: the challenge wait (4.2), the mailbox read times and the not-added window (9.3), and the minute after which a connection resets its backoff (4.2).

**Safety floors, not options:** sealing and signing (encryption.md); every check of sections 6 to 10 on receipt; no gaps and the order of section 7; a sealed batch sent only as the same bytes; the device list rules of section 6; the relay's refusals; the limits of section 14, including the longest retry time a relay may set (24 hours); the random reconnect wait (4.2); a pairing of at most 10 minutes (9.3).

## 17. Where the other specs cover sync

The other specs and decisions agree with this document. What each holds for sync:

- [encryption.md](encryption.md): the labels of signatures, keys and hashes (section 3), the kind bytes of sealed objects, the report's `0x04` among them (section 4.5), and the checks of grants made for an earlier epoch or for one of two epoch entries of one number (section 8.3).
- [storage.md](storage.md): the transaction size limit (section 5.5), a copy in a database that syncs (section 4.5), the quarantine reasons `removed` and `late` (section 5.7), what removing log entries needs (section 15) and the tables for sync (section 15.1).
- [data-model.md](data-model.md): the errors an app gets from sync (section 10).
- [threat-model.md](threat-model.md): what the relay, a thief, a removed device and the developer's own storage can still do (sections 4 and 5).
- [ADR 0011](../decisions/0011-encryption.md) and [ADR 0012](../decisions/0012-sync-protocol.md) decide what this document specifies; [ADR 0009](../decisions/0009-format-1-keeps-the-whole-log.md) is amended to point here for when log entries become removable.

## 18. Left to other specs and later phases

- **Bringing devices back to one schema** after quarantines for `schemaMismatch` or `invalidValue`: reports carry each device's schema version and quarantine count, and the app gets them; deciding what happens to quarantined transactions is left to a later decision.
- **Putting back attachment content** that a remote store lost, from a device that still holds it, as devices put back batches (7.5).
- **Backups** made by CairnDB (phase 2): their format comes with them, under the `backup-key` label ([encryption.md section 3](encryption.md#3-key-derivation)).
- **Direct sync** (phase 3): the same objects between devices, with the receiving checks.
- **Members and roles** (phase 4): device list kinds 8 to 31.
- **A suite change** (kind 7).
- **Pushing small batches inline** with `heads`, to save a round trip.

## 19. Test vectors

Vectors are under [`vectors/sync/`](vectors/sync/), in the format of [`vectors/sync/README.md`](vectors/sync/README.md):

| Vectors | Test |
|---|---|
| `message-001` to `message-006` | Every message type's encoding, and encodings a receiver refuses (section 5) |
| `entry-001` | Device list entry encodings and hashes (6.1) |
| `entry-002` | Entries refused on receipt for their form or the public keys they carry (6.1, 6.2) |
| `devicelist-001` to `devicelist-035` | The state of a set of entries: current and removed devices, void and superseded entries, trusted and disputed cut-offs, epoch, rotation and reset needed or advised, entries without the identity's grant, parents that are not heads, signers no ancestor adds, devices kept again by a later reset, a leaving that a removal by a removed device missed, a removed device removing its remover, two removed devices removing each other, devices a removed device added on old parents, the stated limits (6.2 to 6.5); which snapshots count (8.4) |
| `relay-001`, `relay-002` | The relay's results for batches and entries, the race window included (6.7, 10.2) |
| `admission-001` | Admission tokens the open-source relay admits, with their subjects, and refuses (10.3) |
| `stability-001` to `stability-003` | Stable batches from reports (8.2) |
| `snapshot-001` | A snapshot header's body, signed message and encoding, and the content key (8.4) |
| `snapshot-002` | Which transactions are late under a snapshot's frontier (8.4) |
| `snapshot-003` | Snapshot headers refused for their form (8.4) |
| `report-001` | A report's header, content, signed message and plaintext (8.1) |
| `pairing-001`, `pairing-002` | Pairing derivations, MACs, commitments and the comparison code (section 9) |
| `storage-001` | Object keys in the developer's storage (11.2) |
| `syncstate-001` | The sync state a device keeps across a restart ([storage.md section 15.1](storage.md#151-tables-for-sync-and-encryption-phase-2)) |

The vectors of attachment changes, their checks on receipt and their merging are in [`vectors/attachments/`](vectors/attachments/) (section 7.10, [storage.md section 15.2](storage.md#152-attachments-phase-2)).

Signatures in these vectors are placeholders: encryption.md's vectors test signing. A runner treats every signature as valid and uses the hashes the vectors give.

## 20. Checklist for implementations

- Messages and entries in deterministic CBOR, with fixed field counts, refused otherwise (sections 2, 5).
- The device list's state computed from the set of entries by the steps of 6.4, with the epoch rule of 6.5; nothing decided by arrival order on devices.
- Entries checked on receipt (6.2); the relay also refuses entries of devices removed since, except removals within the race window, and limits entries (6.7).
- Cut-offs only from trusted removal points, the lowest counting; a reset restates the list (6.4, 6.6).
- Batches sealed once and sent as the same bytes; entries before batches; ids in order (7.5).
- Less asked for at once after a connection closed or a refusal, and a bounded longer wait for what cannot be smaller (4.2).
- Taking in transaction by transaction across fetched batches (7.6); the batch vector moves only past processed batches, the fetched vector past stored ones.
- Cut-offs checked by hash; equivocation kept as proof (6.6).
- No new batch while the list needs a rotation (6.5).
- Joining only with an empty database (local-only collections aside), and writing only after the first catch-up (7.3).
- Reports signed, after flushing; stability only from settled reports whose heads are held (8.1, 8.2).
- Compaction only up to the frontier of a snapshot that counts, and only of what is stable by the device's own reports; a snapshot counts only while its signer is current in the device's own state; late transactions quarantined by every device, and taken back when no snapshot that counts makes them late (8.3, 8.4).
- A copy makes new keys (7.9); a device login opens one database (7.1).
- The relay's results in the order of 10.2; nothing announced before it is committed (10.1).
- With the developer's storage, content-named keys, and every check made by devices (section 11).
- Attachment content uploaded beside batches, never holding them back; downloads checked against the address; content deleted from the remote store only once dropped (7.10).
- Status and notices returned as data; no screen, no automatic removal (section 15).
