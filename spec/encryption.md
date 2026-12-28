# Encryption

- **Status:** draft (phase 2)
- **Covers:** the bytes of suite 1: key derivations and their labels, the labels of signatures and hashes, the committed seal, padding, the kind bytes of sealed objects, the key file, encrypted pages and WAL frames, creating and copying an encrypted database, the recovery root and its words, the identity's keys, signatures, grants, sealed batches and attachments; the options an app chooses; the errors.
- **Related:** [ADR 0011](../decisions/0011-encryption.md), [threat-model.md](threat-model.md), [storage.md](storage.md), [data-model.md](data-model.md).

The key words MUST, MUST NOT, SHOULD, SHOULD NOT and MAY are used as described in [RFC 2119](https://www.rfc-editor.org/rfc/rfc2119).

## 1. Overview

[ADR 0011](../decisions/0011-encryption.md) decides what is encrypted, with which algorithms and under which keys. This document gives the exact bytes, so that two implementations make objects that open in each other, and every rule has a test vector in [`vectors/encryption/`](vectors/encryption/).

- **At rest** (section 5): each page of an encrypted database file and each frame of its write-ahead log (WAL) is sealed with the device's **file key**. The keys and settings needed to open the file are in a **key file** beside it.
- **Keys** (sections 3, 6 and 8): one HKDF function with fixed labels derives every key that is not random. The **recovery root** derives the **identity**'s keys. A random **database key** per epoch reaches devices as **grants**.
- **On the wire** (sections 7 and 9): devices send **sealed batches**: runs of transactions, signed with a hybrid signature, padded and sealed with a key derived from the database key.
- **Attachments** (section 10): each file is encrypted as a stream of chunks with its own random key.

What a relay sees and what the encryption does not protect are in [threat-model.md](threat-model.md). The wire format (how sealed objects are framed and exchanged), the device list, reports, snapshots, pairing and the relay protocol are in [sync.md](sync.md).

## 2. Conventions and terms

### 2.1 Bytes and numbers

- All numbers in the formats of this document are unsigned and **big-endian**: `u8`, `u16`, `u32`, `u64` are 1, 2, 4 and 8 bytes.
- `a || b` is `a` followed by `b`. A string in quotes, such as `"cairndb/s1/"`, stands for its ASCII bytes, with no length and no terminating zero. `0x00` is one zero byte.
- Test vectors write bytes as lower-case hexadecimal.
- A **device id**, a **sync id** and a **file id** are 16 bytes. Keys, hashes and fingerprints are 32 bytes.

### 2.2 Suite 1

A **suite** is a fixed set of algorithms, named by a `u16` **suite id** that every sealed or signed object carries ([ADR 0011 section 3](../decisions/0011-encryption.md#3-algorithms-and-suite-1)). This document defines suite 1:

| Purpose | Suite 1 | Sizes |
|---|---|---|
| Encrypting | XChaCha20-Poly1305 ([draft-irtf-cfrg-xchacha-03](https://datatracker.ietf.org/doc/draft-irtf-cfrg-xchacha/)) | key 32, nonce 24, tag 16 |
| Hashing | SHA-256 | 32 |
| Deriving keys | HKDF-SHA-256 ([RFC 5869](https://www.rfc-editor.org/rfc/rfc5869)) | 32 |
| Key commitment and MACs | HMAC-SHA-256 ([RFC 2104](https://www.rfc-editor.org/rfc/rfc2104)) | 32 |
| Sending a key to a public key | HPKE ([RFC 9180](https://www.rfc-editor.org/rfc/rfc9180)) base mode, KEM X-Wing (`0x647a`), KDF HKDF-SHA256 (`0x0001`), AEAD export-only (`0xFFFF`) | public key 1,216, encapsulated key 1,120 |
| The KEM | X-Wing as in [draft-connolly-cfrg-xwing-kem-11](https://datatracker.ietf.org/doc/draft-connolly-cfrg-xwing-kem/) (ML-KEM-768 and X25519); KEM id as in [draft-ietf-hpke-pq-05](https://datatracker.ietf.org/doc/draft-ietf-hpke-pq/) | private key 32 |
| Signing | Ed25519 ([RFC 8032](https://www.rfc-editor.org/rfc/rfc8032)) and ML-DSA-65 ([FIPS 204](https://csrc.nist.gov/pubs/fips/204/final)), both (section 7) | public keys 32 and 1,952; signature 64 + 3,309 = 3,373 |
| Stretching a passphrase | Argon2id, version 0x13 ([RFC 9106](https://www.rfc-editor.org/rfc/rfc9106)) | 32 |
| Recovery words | The BIP-39 English word list ([BIP-39](https://github.com/bitcoin/bips/blob/master/bip-0039.mediawiki)) | 24 or 12 words |

The two drafts are pinned at the versions named. A later draft or RFC that changes any byte of their output comes into CairnDB only as a new suite.

- A device MUST refuse an object whose suite id it does not know, with `unsupportedSuite`. It never falls back to another suite and never negotiates one.
- Randomness comes from the operating system's generator, `crypto.getRandomValues` on the web. The platform an app gives the engine is never the source of key material: every key, salt, nonce and id that this document calls random is drawn from the operating system's generator directly. Every nonce in this document is 24 random bytes, picked anew for each seal, and MUST NOT be derived from a counter, a time or a page number. The one exception is an attachment's chunks (section 10): their nonces are a random 19-byte prefix, picked anew for each attachment under its own random key, followed by the chunk's number and a last-chunk flag.

## 3. Key derivation

Every key that is not random is derived with one function:

> `derive(key, label, context)` = HKDF-SHA-256 with an empty salt, input key `key`, info `"cairndb/s1/" || label || 0x00 || context`, and 32 bytes of output.

The `s1` names suite 1, so another suite derives other keys from the same input. Each label is used for one purpose only, with one fixed length of context, so two uses can never give the same info.

| Label | Key | Context | Gives |
|---|---|---|---|
| `root-from-16` | a 16-byte recovery root | none | the 32-byte root (section 6) |
| `identity-ed25519` | the recovery root | none | the identity's Ed25519 private key (seed) |
| `identity-mldsa65` | the recovery root | none | the identity's ML-DSA-65 seed ξ |
| `identity-xwing` | the recovery root | none | the identity's X-Wing private key |
| `batch-key` | a database key | sync id `\|\|` epoch (`u32`) | the key of that epoch's batches (section 9) |
| `database-key-check` | a database key | sync id `\|\|` epoch (`u32`) | the epoch's key check value (section 8.1) |
| `backup-key` | a database key | sync id `\|\|` epoch (`u32`) | reserved for backups made by CairnDB; their format comes with them |
| `report-key` | a database key | sync id `\|\|` epoch (`u32`) | the key of that epoch's reports ([sync.md section 8.1](sync.md#81-reports)) |
| `snapshot-key` | a database key | sync id `\|\|` epoch (`u32`) `\|\|` snapshot id | the attachment key of a snapshot's content ([sync.md section 8.4](sync.md#84-snapshots)) |
| `pairing-mailbox` | a pairing secret (32 bytes scanned, 8 bytes typed) | none | the mailbox id, its first 16 bytes ([sync.md section 9](sync.md#9-pairing)) |
| `pairing-mac` | a pairing secret | none | the MAC key of a scanned code's slots (sync.md section 9.1) |
| `file-pages` | a file key | file id | the key that seals pages and WAL frames (section 5.3) |
| `file-key-check` | a file key | file id | the key file's key check value (section 5.1) |
| `key-file-mac` | a file key | file id | the key that MACs each copy of the key file |
| `slot-key` | what unlocks a key slot | file id `\|\|` slot id | the key that seals the file key in that slot |
| `seal-encrypt`, `seal-commit` | an object key | none | the two keys of the committed seal (section 4.2) |
| `stream-encrypt`, `stream-commit` | an attachment key | none | the two keys of an attachment's stream (section 10) |

Vector: `derive-001`; the pairing derivations are in the sync vectors `pairing-001` and `pairing-002`.

### 3.1 Labels of signatures and hashes

Signed messages and labelled hashes start with a label of their own too, so a signature or hash made for one purpose never stands for another:

| Label | Use | Section |
|---|---|---|
| `"cairndb/s1/batch"` | signs a batch | 9.1 |
| `"cairndb/s1/grant"` | signs a grant | 8.2 |
| `"cairndb/s1/device-list"` | signs a device list entry | [sync.md 6.1](sync.md#61-entries) |
| `"cairndb/s1/login"` | signs a login to a relay | [sync.md 7.1](sync.md#71-logging-in) |
| `"cairndb/s1/report"` | signs a report | [sync.md 8.1](sync.md#81-reports) |
| `"cairndb/s1/snapshot"` | signs a snapshot header | [sync.md 8.4](sync.md#84-snapshots) |
| `"cairndb/s1/key-fingerprint"` | hashes public keys into a fingerprint | 4.3 |
| `"cairndb/s1/slot-challenge"` | hashes a key slot's challenge | 5.1 |

Each signed message is the label, a zero byte and the signed fields; the ML-DSA signature uses the label as its context string (section 7).

The **labelled hash** `H(label, x)` = SHA-256(`"cairndb/s1/" || label || 0x00 || x`) has these labels, each with one use: `device-id` (a device's id from its fingerprint, [sync.md 6.1](sync.md#61-entries)), `pairing-commit` and `pairing-code` (typed pairing codes, [sync.md 9.2](sync.md#92-typed-codes)).

## 4. Building blocks

### 4.1 Keys are never used for two things

A key given to the committed seal (4.2) or to the attachment stream (section 10) is only ever an input to `derive`: the cipher and the MAC use the keys derived from it. The file key, the database key and the recovery root are likewise only inputs to `derive` (the database key is also the plaintext of grants).

### 4.2 The committed seal

Objects sealed under a key that more than one party could hold (batches, the database key in a grant, the file key in a key slot) use the **committed seal**. XChaCha20-Poly1305 alone does not commit to its key: someone holding two keys could make one ciphertext that opens under both, to different content. The seal adds an HMAC that only the right key gives.

To seal plaintext `P` under an object key `K` with associated data `A`:

1. pick a random 24-byte nonce `N`;
2. `Ke = derive(K, "seal-encrypt", "")`, `Kc = derive(K, "seal-commit", "")`;
3. `commitment = HMAC-SHA-256(Kc, N || A)`;
4. `C || T = XChaCha20-Poly1305-Encrypt(Ke, N, A, P)`, where `T` is the 16-byte tag;
5. the sealed bytes are `N || commitment || C || T`: 72 bytes more than `P`.

To open: compute the commitment from `K`, `N` and `A` and compare it with the stored one in constant time **before** decrypting. A different commitment means another key or other associated data; a matching commitment with a failing tag means the ciphertext was changed or damaged. Callers use this difference (section 5.2). Neither case returns any plaintext.

Vector: `seal-001` (a seal, and opening it with the right key, another key, other associated data and a changed byte).

### 4.3 Fingerprints

A device's or the identity's public keys are named by their **fingerprint**:

> `fingerprint = SHA-256("cairndb/s1/key-fingerprint" || 0x00 || ed25519 public key (32) || ML-DSA-65 public key (1,952) || X-Wing public key (1,216))`

Grants name their recipient and maker by fingerprint (section 8). The device list, logins, reports and pairing ([sync.md](sync.md)) use the same fingerprint.

### 4.4 Padding

Sealed batches and attachments are padded so that their size shows less ([ADR 0011 decision 1.4](../decisions/0011-encryption.md#1-what-is-encrypted-on-the-wire)). For a length `L` of 2 or more, the **Padmé** rule gives (for 0 and 1, `padme(L) = L`):

- `E = floor(log2(L))`, `S = floor(log2(E)) + 1`, `mask = 2^(E − S) − 1`;
- `padme(L) = (L + mask) & ~mask` (`L` rounded up to a multiple of `mask + 1`).

`padme(L)` is at most about 12 % above `L`. The padded length is `max(padme(L), minimum)`, where `minimum` is 4,096 bytes by default and an app MAY raise it (section 11). Padding bytes are zeros, and the real length is kept inside the sealed bytes, so padding is authenticated. A receiver MUST refuse an object whose padding is not all zeros or whose real length does not fit, and MUST NOT require a particular padded length, since the sender's minimum is its own option.

Vector: `padding-001`.

### 4.5 Kind bytes

Every sealed object, and the associated data of every page and WAL frame, starts with a **kind byte**, so that one kind can never be passed off as another ([ADR 0011](../decisions/0011-encryption.md) decision 4.2). A receiver MUST check the kind byte before anything else, and refuse an object whose kind byte is not the one it expects with `tampered`.

| Byte | Sealed object | Section |
|---|---|---|
| `0x01` | a sealed batch | 9.3 |
| `0x02` | a grant | 8.2 |
| `0x03` | an attachment's stream, and so a snapshot's content | 10; [sync.md 8.4](sync.md#84-snapshots) |
| `0x04` | a report | [sync.md 8.1](sync.md#81-reports) |
| `0x05` to `0xff` | not used yet; a later kind takes the next | |

| Byte | Associated data of | Section |
|---|---|---|
| `0x01` | a database page | 5.3 |
| `0x02` | a WAL frame | 5.4 |

Pages and frames are sealed with the file key, which no other object uses, so their bytes form a separate list.

### 4.6 Compression

The content of a sealed batch (9.2) and of a snapshot ([sync.md section 8.4](sync.md#84-snapshots)) MAY be compressed before it is padded and sealed. A one-byte **compression** number, always inside what is signed, says how:

| Number | Content |
|---|---|
| 0 | as it is |
| 1 | LZ4 blocks |

A receiver refuses any other number with `unsupportedSuite`, never `tampered`: a later version of CairnDB made it, and the app needs an update.

- **The sender chooses.** It compresses only while the option `compressBeforeEncryption` (section 11) is on, and it MUST use 0 when compressing does not make the padded length smaller. A receiver takes both, whatever its own option says, and does not check that the choice was a good one.
- **Attachments are never compressed.** Their exact size is in their metadata (section 10), and most files are compressed already.
- **Reports, grants and the device list are never compressed.** They hold keys, hashes and signatures, which do not get smaller.

**An LZ4 block** is a block of the [LZ4 block format](https://github.com/lz4/lz4/blob/dev/doc/lz4_Block_format.md), with no frame, no dictionary and no length of its own. It is a run of sequences. Each has a token; its literals; and, but for the last sequence, which ends after its literals, an offset (`u16`, little-endian) and a match. So that every implementation refuses the same blocks, a receiver MUST decode with exactly these rules:

- The bytes decoded MUST be exactly as many as the length given for the block, and the block's bytes MUST be used up.
- An offset is at least 1 and does not reach before the block's first decoded byte.
- The low four bits of the last sequence's token are ignored.
- The rules the format gives to compressors for the end of a block (the last 5 bytes are literals, the last match begins at least 12 bytes before the end) bind the sender only. A receiver MUST NOT refuse a block that breaks them. A decoder that does refuse them is not fit for this format.

**A receiver reserves no memory on the word of a length it has not checked.** The length comes from signed bytes, is checked against its limit (9.2; [sync.md section 8.4](sync.md#84-snapshots)) before memory is set aside for it, and a decoder MUST stop at it. One byte of a block never decodes to more than 255, so a length above 255 times the block's MAY be refused before anything is decoded.

**The compressed bytes are not fixed by the content.** Two versions of a compressor, or one on a 32-bit and a 64-bit processor, may give other bytes for the same content, and each is right. Nothing depends on it: a batch is compressed once, before it is signed, and is sent and kept as those bytes ever after (section 9).

What compression lets the relay learn from sizes, and which apps should turn it off, is in [threat-model.md section 5.15](threat-model.md#515-what-compression-shows).

## 5. Encryption at rest

An encrypted database is one SQLite database file, its WAL file and its key file. The **encrypting layer** is a SQLite VFS that sits over the platform's VFS: the operating system's files on native platforms, the OPFS pool on the web ([ADR 0011 decision 2.1](../decisions/0011-encryption.md#2-what-is-encrypted-at-rest)).

### 5.1 The key file

The key file is named like the database file with `-key` added (`notes.db` and `notes.db-key`). It holds no content. It is 8,192 bytes: **copy A** in bytes 0 to 4,095 and **copy B** in bytes 4,096 to 8,191. Each copy is:

| Bytes | Field |
|---|---|
| 8 | magic `"CAIRNKEY"` |
| 2 | version, `u16`: 1 |
| 2 | suite id, `u16` |
| 2 | body length `n`, `u16` |
| `n` | body (below) |
| 32 | MAC: HMAC-SHA-256 with `derive(file key, "key-file-mac", file id)` over every byte before it in this copy |
| rest | zeros up to 4,096; a copy with any other byte here is not readable |

The body:

| Bytes | Field |
|---|---|
| 8 | sequence number, `u64`: 1 for the first copy written, one more at each change |
| 16 | file id: random, made with the file key; it is in the associated data of every page and frame |
| 4 | page size, `u32`: a power of two from 512 to 65,536; a new key file is made only for 1,024 or more, since SQLite needs 480 bytes of each page besides the 40 reserved (a database of 512-byte pages is never encrypted: making or encrypting one fails with `invalidValue`) |
| 1 | reserved bytes per page: 40 in suite 1 |
| 32 | key check value: `derive(file key, "file-key-check", file id)` |
| 1 | number of slots, 0 to 16 |
| … | the slots, one after the other |

Each **key slot** is one way to unlock the file key:

| Bytes | Field |
|---|---|
| 1 | kind: 1 key, 2 passphrase, 3 challenge |
| 8 | slot id: random |
| 2 | length `p` of the parameters, `u16` |
| `p` | parameters (by kind, below) |
| 104 | the file key, sealed (4.2) with the slot key, associated data `"CAIRNKEY" \|\| suite id (u16) \|\| file id \|\| kind \|\| slot id \|\| p (u16) \|\| parameters` |

The **slot key** is `derive(S, "slot-key", file id || slot id)`, where `S` depends on the kind:

- **Kind 1, key.** `S` is a 32-byte wrapping key that is handed to CairnDB as bytes: one the app gives (the `appKey` way of section 11), or one kept as a secret item in the platform's key store (the Keychain, a secret protected by DPAPI, the Secret Service). Parameters: an identifier, at most 1,024 bytes and possibly empty, that the binding uses to find the item again (for example the key store item's name); CairnDB does not interpret it.
- **Kind 2, passphrase.** `S` is Argon2id (version 0x13, 32 bytes of output) of the passphrase, as UTF-8 after Unicode normalisation to NFC, with the slot's parameters: memory in KiB (`u32`), passes (`u32`), lanes (`u8`), salt (16 random bytes); 25 bytes. Memory MUST be from 65,536 (64 MiB) to 1,048,576 (1 GiB), passes from 3 to 64, lanes from 1 to 16; a new slot uses the `passphraseCost` option (section 11). A slot outside these limits is reported as damage (`storage`) and never run, so a changed key file can neither weaken the stretching nor make a device spend unbounded memory. A device that cannot give a slot's memory (a phone, a browser tab) fails with `storage` and a message that says so; an app that opens a database on small devices keeps the cost within their reach.
- **Kind 3, challenge.** `S` is the 32-byte answer of a key that the platform keeps and never hands out, to the challenge `SHA-256("cairndb/s1/slot-challenge" || 0x00 || file id || slot id)`. The answer is HMAC-SHA-256 with a non-extractable WebCrypto key (the web's `platform` way), with an HMAC key kept in the Android Keystore (Android's `platform` way), or a passkey's PRF output with the challenge as its salt (`passkey`). Parameters: an identifier of at most 1,024 bytes, possibly empty, that the binding uses to find the key again (a key alias, a passkey's credential id); CairnDB does not interpret it.

The `platform` way of section 11 is a kind 1 slot where the key store holds secret bytes, and a kind 3 slot where it holds only keys it will not hand out. The per-slot commitment tells a wrong key from a damaged slot: a slot whose commitment does not match was offered the wrong key; one whose commitment matches but whose tag fails is damaged.

**Writing the key file.**

- **Creating it**: write both copies (sequence 1; 2 for the key file of a copy, 5.8) to a file with another name, sync it, rename it to the key file's name, and sync the folder, all before the first byte of the database file is written.
- **Changing it** (adding or removing a slot, or raising its sequence number once its database is made, 5.7): read it (5.2) and note which copy was the newest whole copy. Build the new copy with the next sequence number, write it over the **other** copy, sync, then write it over the copy that was read, and sync. A stop at any point leaves at least one whole copy: the one not being written. (Writing A then B every time is not enough: if B was torn by an earlier stop, overwriting A leaves no whole copy.)
- A key file has at most 16 slots, and each copy, slots included, fits in its 4,096 bytes: 16 passphrase slots fit, but not 16 slots with identifiers of 1,024 bytes. Adding a slot that would pass either limit fails with `invalidValue`, and the key file is not changed. A key file has no slot only when the app opens the database by giving the file key itself (5.2) and asked for no slot; otherwise removing the last slot is refused with `invalidValue`.
- Changing a passphrase or removing a slot does not change the file key: whoever kept the old key file and the old secret can still open the file. Changing the file key means a new file (5.8).

Vectors: `keyfile-001` (a key file with one slot of each kind; copy B is older), `keyfile-002` (opening it after damage, a stop or a change).

### 5.2 Opening the key file

1. Read both copies. A copy is **readable** if its magic and version are right, its lengths fit inside its 4,096 bytes, its reserved-bytes field is 40, its page size is valid, its slot count is from 0 to 16, its slots fill its body exactly, and its slot parameters are no longer than 1,024 bytes. A copy whose version is higher than 1 is not readable; if no copy is readable and one has a higher version, opening fails with `formatTooNew`.
2. If no readable copy has a suite this device knows, and one has a suite it does not know, opening fails with `unsupportedSuite`. If no copy is readable at all, opening fails with `storage`.
3. Take the readable copies newest first, by sequence number, and find a candidate file key in each: the key the app gives, or the plaintext of a slot the person's or platform's secret opens. A slot's own failure counts as **damage** when its commitment matched (4.2), and so does a passphrase slot outside the limits of 5.1, or one whose parameters are not 25 bytes. The first candidate that makes its copy's MAC match is the file key, since every copy of one key file has the same file key; every readable copy is then checked with that one key.
4. A copy is **whole** when the MAC computed with the file key matches. If the MAC does not match but the key check value computed with the candidate key does, that copy is **damaged**; so is a copy whose slot opened when no copy is whole.
5. The newest whole copy, by sequence number, gives the file key, page size and file id. If both are whole with the same sequence number but are not equal, copy A is used and copy B is rewritten from it, as below. When a slot opened the file, the newest whole copy MUST still have that slot; if it does not, opening fails with `wrongKey`. So a slot that a change removed stays removed even when a stop left the older copy, which still has it, on the disk. Opening then goes on (5.6).
6. If no copy is whole: opening fails with `storage` if any copy or slot was damaged (the key is right, the file is not), and with `wrongKey` otherwise. If the platform's key store has no key for the slot, or the person cancels, opening fails with `keyUnavailable` before any of this. An app's own key file options are checked before the file is read: a `passphraseCost` outside the limits of 5.1 is `invalidValue`, the app's mistake, while the same cost read from a key file is damage (`storage`).

A challenge slot's challenge is computed from the file id of the copy that holds it, so the copies can ask different challenges if a file id was changed; the binding answers the newest copy's challenge first and the other's if that fails with `wrongKey`. An answer can take a prompt or a wait (a passkey), so the binding reads the challenges and has them answered before the open, then opens with the answers. For a database not made yet, it first fixes the new key file's file id and the challenge slot's id, both random, so that the new slot's challenge can be answered before the key file is written; the key file is then made with them. A binding tries the app's ways in the order the app gives them, as the open does. A way that needs the app (a challenge, a key store) is asked only when the ways before it did not open the key file, so no prompt shows when a key given before it opens the file; a challenge way asks its challenges one at a time and stops at the first answer that opens the file, so a key whose slots share an identifier prompts once when the first opens it. A binding MAY unlock the key file ahead of the open in this way, from its bytes, and then open with the file key it found, which the open checks against the key file again; it keeps that key only in memory, as an open database's own. An answer opens only the copies whose slot asks that challenge. Unlocking with a slot that no readable copy has, or with an answer to a challenge no copy asks, finds no slot: the key file's own code reports `invalidValue` (vector `keyfile-002`), and the binding goes on to its next way or challenge; if none opens the file, opening fails with `wrongKey`. Slots of a kind this version does not know are kept, byte for byte, when a copy is written again.

A copy found damaged, not readable, or whole but older or unequal, while the other is whole, is rewritten from the newest whole one by a change as in 5.1 (this also finishes a change that a stop interrupted), and logged as `keyFileRepaired` ([data-model.md section 13](data-model.md#13-logging)). If the copy cannot be written (a full disk, a file that may not be written), the open goes on with the whole copy, logs `keyFileNotRepaired`, and the next open tries again; until then a slot that a change removed may still be in the older copy. The repair, like every change of the key file, starts from a fresh read of the key file while the database's exclusive lock is held (5.6), so two changes never start from one read.

The key file belongs with the database file. A backup or copy of the database file without its key file cannot be opened; a copy of the key file alone holds no content.

### 5.3 Pages

Pages are sealed with the **page key** `derive(file key, "file-pages", file id)`. Every page has 40 reserved bytes at its end (SQLite's reserved-bytes setting): 24 for the nonce and 16 for the tag.

For page number `n` (SQLite's numbering, page 1 first) of a database with page size `P`:

- SQLite gives the layer the plain page, whose last 40 bytes are zeros. The layer MUST refuse a write whose reserved bytes are not zeros.
- The associated data is `0x01 || suite id (u16) || file id || n (u32)`.
- On disk the page is `C || N || T`: `C` is the first `P − 40` bytes encrypted with XChaCha20-Poly1305 under the page key, nonce `N` and that associated data; `T` is the tag.
- Every page, page 1 included, is sealed whole: nothing of the file is in the clear.
- On reading, the layer opens the page and gives SQLite the plaintext with the 40 reserved bytes as zeros. A page that does not open is never given to SQLite: the read fails, and the core reports `storage`, naming the page (except as 5.5 says).
- SQLite also reads parts of pages (100 bytes at offset 0, a few bytes of the header). Every read is served by reading the whole pages it touches, opening them, and copying out the bytes asked for. A read beyond the end of the file is a short read filled with zeros, as SQLite expects, and opens nothing. A database file whose length is not a multiple of the page size has a torn last page: that page counts as one that does not open.

Pages carry no key commitment: only one device holds the file key. The file id and page number in the associated data stop a page from being moved to another place or another file with the same key; one key per file stops it in any case. The layer MUST pick the file key for each file it opens from that file's own key file, never one key for every file it serves.

Vectors: `page-001` (page 1, page size 4,096), `page-002` (page 7, page size 8,192).

### 5.4 WAL frames

The WAL file starts with a 32-byte header, which the layer writes as SQLite gives it: it holds no content. Each WAL frame is a 24-byte frame header (which holds checksums SQLite computes over the plain page) followed by a page. The layer seals each frame as one unit, under the page key:

- The unit is the frame header followed by the page's first `P − 40` bytes; nonce and tag go in the page's reserved bytes. A frame on disk is the same length as SQLite's.
- The associated data is `0x02 || suite id (u16) || file id || i (u32) || salts`, where `i` is the frame's index in the file (the first frame after the header is 0) and `salts` are bytes 16 to 23 of the WAL header as it is on disk. The salts change each time SQLite starts the WAL again, so a frame of an earlier run of the WAL does not open in a later one.
- SQLite writes a frame in two writes (its header, then its page). The layer holds the header until its page comes and seals them together. When SQLite writes a page again in place, or a frame header alone, the layer opens the frame on disk, changes it, and seals it again with a new nonce. A frame that does not open at that point fails the write: it is never sealed again over unknown bytes.
- The bytes of a frame on disk are `C || N || T`: `C` the ciphertext of the frame header and the page's first `P − 40` bytes (`P − 16` bytes), then the nonce `N` and the tag `T`.
- When SQLite reads the WAL to rebuild its index (it reads whole frames, header and page, in order), a frame that does not open, or one cut short by the end of the file, is given to SQLite as zeros. SQLite treats it as the end of the log, as it does a frame with a bad checksum. After that, SQLite reads only the page part of frames it has indexed; if such a frame no longer opens, the read fails and the core reports `storage`: a zero page is never given to SQLite as data. This is right for a frame torn by a stop, which is the normal way a WAL ends after a crash. It also means that **a frame changed or removed in the middle of the log is not reported as an error: the database silently goes back to the last commit before that frame**. When a frame that does not open is followed by a frame that opens with the current salts, the layer tells the core, which logs `walFrameDropped`. It does not refuse to open the database, because the frames of an unfinished transaction can reach the disk out of order, and with `durability` `normal` ([storage.md section 3](storage.md#3-the-sqlite-database)) so can those of finished ones: after a power cut it is a normal event, not a sign that the files were changed.

Vector: `wal-001`.

### 5.5 A torn page 1

When SQLite opens a database, it reads the first 100 bytes of the main file directly, only to learn the page size and reserved bytes; it reads page 1 itself later, through the WAL if the WAL holds it. A stop in the middle of a checkpoint can tear page 1 in the main file while a good copy is still in the WAL. Sealed, a torn page 1 fails at that first read.

So when SQLite reads bytes within the first 100 of the main file and page 1 does not open, the layer answers with those bytes of a header made from the key file:

- bytes 0 to 15 `"SQLite format 3"` and a zero byte; bytes 16 and 17 the page size as `u16` (1 for 65,536); bytes 18 to 23 the values 2, 2, 40, 64, 32, 32 (WAL, WAL, reserved bytes, payload fractions); every other byte zero;
- **only if** the WAL holds a frame of page 1 in its valid part: the longest run of frames from the first that open with the current salts and whose SQLite checksums chain from the WAL header, up to the last commit frame in that run (a frame whose "database size" field is not zero). Otherwise the open fails with `storage`.

The real page 1 must still open whenever SQLite reads it as a page; this rule only lets the open reach the WAL. The core logs `pageOneHealed`; the next checkpoint writes page 1 again.

Vector: `header-001`.

### 5.6 Required settings and the files that reach the disk

The layer has no shared-memory and no memory-mapping methods. An encrypted database MUST be opened with:

- the page size and reserved bytes (40) from the key file, set before anything is read or written;
- `PRAGMA locking_mode = EXCLUSIVE`, so the WAL index is kept in memory and no `-shm` file is made;
- `PRAGMA journal_mode = WAL`, so there is no rollback journal;
- `PRAGMA temp_store = MEMORY`, so temporary tables, sorts and index builds stay in memory (large sorts then use memory, not disk);
- `PRAGMA mmap_size = 0`.

Exclusive locking means one process at a time opens an encrypted database (on the web, one Worker, as already for every database). SQLite's lock on the main file is held only once the database is open, so the files are also locked before that: the **lock file** `<name>-lock`, which the platform locks exclusively, is held from before the key file is read or created (5.2, 5.7) for as long as the database is open, by a delete from start to end, and by a copy and its swap (5.8) from start to end. On native platforms this holds for every database in a file, plain or encrypted, so every one has a lock file ([ADR 0013](../decisions/0013-locks-the-system-releases.md)). Creating, repairing and replacing the key file, discarding an unfinished creation, and finishing or cleaning up a change of the files happen only under it. If another connection holds it, the open, delete or copy fails with `databaseLocked`, as when SQLite's lock is held, without waiting for it to be let go (but for the short settling wait below). On native platforms the lock is SQLite's own: the empty lock file is opened as a SQLite database with no journal (a lock file that is not empty, or not a file, is refused with `storage` and left as it is), and an exclusive transaction (`BEGIN EXCLUSIVE`), never ended, holds SQLite's exclusive lock on it. It writes nothing, and the system releases it when the process ends, however it ends. Taking it may wait up to 50 milliseconds, so that of two connections that take it at the same moment one gets it; a lock held elsewhere fails the open after that moment. The lock file is never deleted, not even with the database: a new file at its name would let two connections each hold a lock. On the web, the tabs of a site share one database through the tab whose Worker holds its files. A tab that does not hold them still checks its own ways before its open succeeds: it asks the holding tab for the key file's bytes and unlocks them with its ways, as above, so a wrong secret fails that tab's open with `wrongKey` at once. A tab with no `encryption` on an encrypted database, or with `encryption` on a plain one, fails its open with `invalidValue`. A tab that takes over the files later opens with the file key its check found, and asks for nothing again; a tab that must ask (it never checked, or it is the first) asks a challenge only while its page is shown, unless the app says its challenge shows no prompt. The holding tab makes the key file of a database not made yet when it takes the files, before the database (as 5.7 orders them), so the other tabs can check against it from the start; it answers from its own options, so a key file beside a database it opened plain is not sent. Each tab that checked keeps the file key in its own memory until it closes, as the holding tab does. A tab in the background that takes over while it must still ask a challenge holds the files until it is shown, so the other tabs wait for it too. On the web, where one Worker at a time holds a database's files (and in Node, where one process at a time holds a database file through the package's own lock), the lock is held in that Worker or process, and no lock file is written. A native program and a Node program therefore do not exclude each other through this lock: the same database file must not be opened by both. Node programs take the native lock once Node's own SQLite module is stable in the oldest Node version the package supports ([ADR 0013](../decisions/0013-locks-the-system-releases.md)).

The layer MUST refuse to open, for an encrypted database, any file other than the database file and its WAL (a rollback or super-journal, a temporary or transient file), except the journal of a copy's target, which it keeps in memory (5.8). A setting changed by mistake then fails loudly instead of writing plain data. The layer MUST NOT report that its files have atomic or safe-append writes (SQLite's `ATOMIC`, `SAFE_APPEND` and `BATCH_ATOMIC` device characteristics), and MUST NOT hand out the underlying file to code outside it.

The files of an encrypted database that reach the disk are: the database file and its WAL (sealed), the key file (5.1), any key file kept aside as `<key file>.replaced-<n>` (5.7), the empty lock file (on native platforms), and the platform's record of the device id and highest write number ([storage.md section 4.5](storage.md#45-a-copied-or-restored-database)), which stays plain and holds no content. While a file is being written, it may be kept under a temporary name beside it (`<name>.tmp` in browsers and Node, `<name>.new-<process>-<number>` on native platforms); a stop can leave one, which is never the database's content in the clear (a key file or a swap marker). The next write of that file replaces it. In browsers and Node, the binding removes such files when it next opens or deletes the database, while it holds the database's files; on native platforms they stay until removed by hand. Section 5.9 lists what they still show.

### 5.7 Creating an encrypted database

1. Make the file key and file id (random) and write the key file (5.1).
2. Open the new database file through the layer with the page size and reserved bytes set, exclusive locking, `temp_store = MEMORY` and `mmap_size = 0`; then `PRAGMA journal_mode = MEMORY` and then `PRAGMA journal_mode = WAL`, before the core writes anything. Setting WAL mode writes page 1, sealed, with no journal file.
3. The core then creates its tables ([storage.md section 4](storage.md#4-metadata-and-schema)); they go to the WAL.
4. Once they are committed, raise the key file's sequence number from 1 to 2, by a change (5.1) that changes nothing else. It needs only the file key, so no secret is asked for again.

So a key file is **as created** (both copies readable, with sequence number 1) only while its database is being made. Every open of a database that finds its key file as created raises it, once the database is locked (5.6): after a stop between steps 3 and 4, for a database an earlier version made, and for a key file put back from a backup. If it cannot be written (a full disk, a file that may not be written), the open goes on without it, and the next open tries again. An earlier version opens a raised key file as any other.

A stop during step 2 can leave a database file of at most one page whose page 1 does not open. That is a creation that did not finish, and only then, when **all** of these hold: the file is at most one page long; no WAL frame opens under any salts; and the key file's newest whole copy has sequence number 1. (The platform's record of [storage.md section 4.5](storage.md#45-a-copied-or-restored-database) cannot be asked: it is kept by the database's device id, which is inside the page that does not open. It is not needed: the core's first transaction creates its tables in the WAL, so a database that ever held anything has a WAL frame that opens, or, after a checkpoint, more than one page. A database damaged to that same shape, one page that does not open and no WAL, is discarded the same way: nothing in it can be read.) The core then deletes that file and its WAL, logs `creationDiscarded`, and creates the database again with the same key file. Any other file whose page 1 does not open is damage (5.3, 5.5) and is never deleted by the core.

- A key file with no database file beside it is a creation that did not finish, if it is as created: the core uses it for the new database when one of the ways given unlocks it. Otherwise it replaces it: when the key file is not as created, for its database was made, and was moved away or lost, whichever way unlocks it; and when none of the ways unlocks it (`wrongKey`, as with a wrong passphrase, or `keyUnavailable`). It never overwrites it: it first renames it beside itself to `<key file>.replaced-<n>`, with the lowest `n` from 1 that names no file, then makes the new key file, and logs `keyFileReplaced` (level `warn`), naming the reason and the name it kept the old one under. A moved database file then still opens with its key file, renamed back beside it. A key file that cannot be read, or is damaged, fails the open with its error and is left as it is; so does one when every name up to `.replaced-1000` is taken (`storage`). On the web, a stop between the OPFS pool's import of the renamed copy and its removal of the old file (the pool has no rename) leaves both, so the next open keeps one more `.replaced-<n>` copy of the same key file. The name and the limit are fixed choices, not options: the limit bounds the files checked, and apps look for one name.
- These are all the paths that write, rename or remove a key file, and what each does with one that may be another database's:

  | Path | The key file at `<name>-key` |
  |---|---|
  | opening with encryption, or making the key file ahead of the open, with no database file there | used if it is as created and one of the ways unlocks it; otherwise kept aside, as above |
  | opening with encryption, with a database file there | its own: raised if it is as created (step 4), and a copy of it that is damaged or older written again (5.2), once it is unlocked and the database file is locked |
  | opening without encryption | not read or changed; the platform may make it its owner's only, as the database's files are |
  | turning encryption on (5.8) | not its own, since the database is plain: kept aside before the swap marker is written, and logged as `keyFileReplaced` |
  | turning encryption off, or changing the file key (5.8) | its own, since it unlocked the database file: deleted once the copy is in its place |
  | finishing a change that a stop interrupted (5.8) | as the change does: one that was not its own was kept aside before the marker was written |
  | deleting a database ([data-model.md section 2](data-model.md#2-database)) | deleted with an encrypted database; left beside a plain one; with no database file, deleted only if a swap marker says that a stopped delete left it, or a stopped change whose copy is still there |
  | deleting an encrypted database file put there from elsewhere, beside a key file that is not its own | deleted: without the key, the delete cannot tell |

  An import, a restored record and sync write no key file. Files kept aside are never opened, renamed or deleted by the core. In a browser each database has a folder of its own, which deleting the database removes with every file in it.
- A database file whose key file is missing cannot be told from another app's file that is not SQLite: opening it fails with `invalidValue`, with a message that says it may be an encrypted database whose key file is lost, and deleting it is refused the same way. The core never treats it as a plain file.

### 5.8 Turning encryption on or off, and changing the file key

Each is a copy into a new file with SQLite's `VACUUM INTO`, then a swap of the files. Below, `<name>` is the database file's name; `<name>-key` its key file.

1. Refuse the change with `invalidValue` if `<name>.old` or `<name>.old-key` exists (they are not CairnDB's: see below). Close every other connection to the database. Refuse the change with `storage`, leaving the files as they are, if the WAL is not the file's own ([storage.md section 4.5](storage.md#45-a-copied-or-restored-database)), and with `invalidValue`, before SQLite opens the file, if the file is empty and the WAL is not: SQLite deletes a WAL beside an empty file. Run `PRAGMA wal_checkpoint(TRUNCATE)`, so the old WAL holds nothing (when encryption is being turned on, it held plain content).
2. For an encrypted target: make a new file key and file id and write the new key file as `<name>.next-key`, as 5.1 writes a key file, with sequence number 2: its database is whole once the files are swapped.
3. Copy: on a connection of its own, opened with URI handling on after step 1 closed the others, whose main file the core also names by a URI it builds the same way (so the app's location never reaches SQLite as raw text), run `VACUUM INTO ?`, with the target given as a bound parameter, never written into the statement: the URI `file:` followed by the path of `<name>.next`, percent-encoded (at least `%`, `?` and `#`, as [RFC 3986](https://www.rfc-editor.org/rfc/rfc3986#section-2.1) says), then `?reserve=40` for an encrypted target or `?reserve=0` for a plain one. A URI names an absolute path (`file:///C:/…` on Windows), so a path that starts with `//` is never read as a host; in WebAssembly, where SQLite's file layer is the binding's and paths are its own names, a path that does not start with `/` is written as `file:` and the percent-encoded path (a Windows path in Node as `file:C:%5C…`), which also has no host. The layer's open of the target checks that the path it receives is `<name>.next`, and fails the copy otherwise. This URI is the core's own; the app's location is never read as a URI ([data-model.md section 2](data-model.md#2-database)). SQLite opens a rollback journal for the target; the layer keeps that journal file in memory, for this one target, which the core names to the layer. It never does so for a file named by a URI flag from elsewhere. If the copy fails, the target is thrown away.
4. Open the target as in 5.7 step 2 (`journal_mode = MEMORY`, then `WAL`), check it (`PRAGMA integrity_check`), and close it. Close the old database, so its WAL file is removed. Sync both new files.
5. When encryption is being turned on and there is a file `<name>-key`, it is not the plain database's: rename it to `<name>-key.replaced-<n>`, as 5.7 does, and log `keyFileReplaced`. A stop after this, or a failure, leaves the plain database as it was and the key file under its new name; the change made again finds no `<name>-key`. Then check that `<name>.next`, and for an encrypted target `<name>.next-key`, are still there, and that no `<name>-key` is there when encryption is being turned on, and fail the copy with `storage` otherwise. Write the **swap marker** `<name>.swap`, one byte, the kind of change: 1 encryption on, 2 encryption off, 3 a new file key (4 is a delete, below). Sync it and the folder. From here on the change is made.
6. Rename, each rename made durable (the folder synced, or the platform's equivalent): `<name>` to `<name>.old`; the old `<name>-key`, if any, to `<name>.old-key`; `<name>.next-key`, if any, to `<name>-key`; `<name>.next` to `<name>`.
7. Delete `<name>.old` and `<name>.old-key`, then the marker.

The copy holds the lock file (5.6) from step 1 to step 7, so no open finishes, cleans up or races a change while it is made.

When the core opens a database:

- If the marker exists, it finishes the change: it does whichever renames of step 6 are not done, then step 7. With the marker's kind, each state is plain: a `<name>-key` beside a remaining `<name>.next-key` is the old key file; with kind 1 there is no old key file (step 5); with kind 2 there is no new one.
- A marker of kind 4 is that of a delete of an encrypted database that a stop interrupted ([data-model.md section 2](data-model.md#2-database)). If `<name>` is gone, `<name>-key` is deleted; if `<name>` is still there, the database stays, with its key file. Then a copy left of an earlier change (`<name>.next` and its files) is deleted, and the marker.
- If there is no marker, any `<name>.next`, `<name>.next-key` and `<name>.next-journal` (the journal of a plain copy) are leftovers of a change that was not made, and are deleted. `<name>.old` and `<name>.old-key` are left alone: a change refuses to start, with `invalidValue`, while either exists, and deletes them before its marker, so without a marker they are not CairnDB's.
- Both happen under the lock file (5.6).

A binding whose storage has no rename (the web's OPFS pool) renames by copying: the bytes go into a new file that gets the new name only once they are all written and flushed, and then the old file is removed; a file at the new name is removed first. A stop leaves the old name, the new one, or both with the same bytes, and the rules above then do the rename again from the marker, so the result is the same as with an atomic rename. (Without a marker, such a rename only gives a new file its name: a key file, the copy's key file or the marker. A stop leaves it undone, as if that step had not started.) The old files' bytes may stay on the disk or in the file system's history after they are deleted ([threat-model.md section 5.10](threat-model.md#510-old-pages-and-old-files)).

### 5.9 What stays visible on disk

Encryption at rest hides the content and structure of the database. Someone who reads the files still sees:

- the size of the database file and of the WAL, and when they grow; which pages changed between two copies taken at different times;
- the WAL's 32-byte header (format, page size, checkpoint sequence, salts and a checksum of these);
- in the key file: the version, suite, sequence number, file id, page size, and the number, kinds, ids and parameters of the slots (a passphrase slot's Argon2id settings and salt);
- the platform's plain record of the device id and highest write number ([storage.md section 4.5](storage.md#45-a-copied-or-restored-database));
- a key file kept aside (5.7): what the key file shows, of the database it belonged to. It stays until the app or the person deletes it, also after its database or the new one is deleted (but in a browser, where deleting a database removes its whole folder), and it still opens that database with its ways; on the web it also takes a file of the OPFS pool;
- on the web, the file names that the OPFS pool keeps in clear in each file's own header, and the files' sizes.

Encryption at rest does not detect an older copy of a page, of the WAL or of the whole file put back by someone who can write to the disk, nor, as 5.4 says, a WAL frame changed or removed (the database rolls back). See [threat-model.md](threat-model.md).

## 6. The recovery root and the identity

The **recovery root** is 32 random bytes, made when a person first turns on sync, and returned once to the app as bytes. CairnDB never shows or stores it; the app decides whether to keep it, and whether and how to present it (as words, a QR code, a file, or not at all). An option for CairnDB to keep it (`keepRecoveryRoot`, section 11) is planned, not offered yet.

With the option of 12 words, the root is 16 random bytes, and the 32-byte root used everywhere below is `derive(16-byte root, "root-from-16", "")`.

### 6.1 Words

CairnDB gives two helpers: from root to words, and from words to root.

- **Root to words** is BIP-39's encoding of entropy: 32 bytes give 24 words, 16 bytes give 12, the last word holding the checksum. The English list is the only list.
- **Words to root** reads the words with ASCII capitals turned to lower case, separated by any white space; any character other than ASCII letters and white space fails. Each word is either a word of the list or its first four letters (which BIP-39 makes unique). There MUST be 12 or 24 words, each known, with a matching checksum; anything else fails with `invalidValue`, and the error's message says which rule failed.
- The words encode the root's bytes directly. BIP-39's further step, which stretches words and a passphrase into a seed with PBKDF2, is **not** used.

Vectors: `recovery-001` (24 words), `recovery-002` (12 words), `recovery-003` (reading words back).

### 6.2 The identity's keys

From the 32-byte root:

- the Ed25519 private key (seed) `derive(root, "identity-ed25519", "")`;
- the ML-DSA-65 seed ξ `derive(root, "identity-mldsa65", "")`, expanded by ML-DSA.KeyGen_internal (FIPS 204, algorithm 6);
- the X-Wing private key `derive(root, "identity-xwing", "")`, used as X-Wing's 32-byte private key and expanded as X-Wing's key generation says (HPKE's `DeriveKeyPair` is not used).

**Device keys** have the same three parts, made from 32 random bytes each on the device, and kept in the platform's key store. A device's or the identity's keys are named by their fingerprint (4.3).

## 7. Signatures

A **hybrid signature** is an Ed25519 signature (64 bytes) followed by an ML-DSA-65 signature (3,309 bytes), both over the same message.

- Each kind of signed object has a **label** (section 3.1). The message begins with the label and a zero byte, and the ML-DSA signature uses the label as its context string (pure ML-DSA, FIPS 204 algorithm 2), so a signature made for one kind of object never checks for another.
- ML-DSA signing SHOULD use the hedged variant (fresh randomness). The test vectors use the deterministic variant so that their bytes can be compared; either verifies the same way.
- A verifier MUST check both halves and accept only if both are valid.
- **Ed25519 is verified strictly**, the same way on every platform: the public key `A` and `R` MUST be canonical encodings (the `y` coordinate less than `p` = 2²⁵⁵ − 19, and not `x` = 0 with the sign bit set) of points that are not of small order; `S` MUST be less than the group order `L`; and the equation is checked without the cofactor (`[S]B = R + [k]A`). An implementation checks the encodings itself where its library does not. A device MUST also check `A` this way when the key enters the device list, so a key that could never verify is refused at once. These are the rules of `verify_strict` in the Rust crate ed25519-dalek (version 2 and later); libsodium's checks agree with them on every case of the vectors. A device that accepted signatures others refuse would keep writes that other devices quarantine.

Vector: `signature-001` (one valid signature; `S + L`; a small-order key; a changed ML-DSA half; another context string; another message).

## 8. Grants

A **grant** gives one epoch's database key to one device, or to the identity, through HPKE with X-Wing ([ADR 0011 decision 4.2](../decisions/0011-encryption.md#4-keys)).

### 8.1 Database keys and their check value

A database key is 32 random bytes per epoch (`u32`, from 1). Its **key check value** is `derive(database key, "database-key-check", sync id || epoch)`. The entry of the device list that starts an epoch carries it, and a device MUST compare every grant it opens with it, so that one device cannot give different devices different keys for one epoch.

### 8.2 Making a grant

1. The **header**, 87 bytes: `0x02 || suite id (u16) || sync id || epoch (u32) || recipient's fingerprint || maker's fingerprint`.
2. HPKE base mode, `SetupBaseS(recipient's X-Wing public key, info = header)`, gives the encapsulated key `enc` (1,120 bytes) and a context. Its exporter gives the grant key: `Export("cairndb/s1/grant-key", 32)`.
3. `sealed` = the database key sealed (4.2) with the grant key and associated data `header || enc` (104 bytes).
4. The maker signs (section 7) `"cairndb/s1/grant" || 0x00 || header || enc || sealed` with its device keys (or the identity's, when the identity makes the grant).
5. The grant is `header || enc || sealed || signature`: 4,684 bytes in suite 1.

### 8.3 Opening a grant

A device MUST check, in this order:

1. The kind byte is `0x02` (else `tampered`) and the suite is known (else `unsupportedSuite`).
2. The grant is exactly 4,684 bytes in suite 1 (else `tampered`).
3. The recipient's fingerprint is its own (or the identity's, when opening with the recovery root). A grant for another recipient is not for this device and is left alone.
4. The maker may give this key (else `badSignature`). The maker is the identity, or a device that was current in the device list ([sync.md section 6.4](sync.md#64-the-state-of-a-set-of-entries)) at one of these points: the entry that started the grant's epoch; the entry that added the recipient, for a grant of an earlier epoch; or the device's own state when it reads the maker's grant, for a grant that answers the recipient's `missing` ([sync.md section 6.5](sync.md#65-epochs)). A device removed since still made valid grants for its epochs. If the entry the check needs is not held yet, the grant waits, as a batch does (9.4 step 2), and counts with waiting batches against `catchUpMemory` ([sync.md section 7.6](sync.md#76-taking-in)); beyond that it is dropped and fetched again later.
5. The signature is valid (else `badSignature`).
6. Decapsulate and export the grant key, and open `sealed` (else `tampered`).
7. The key check value of the key it found equals the key check value of an entry that starts the grant's epoch, void or not (else `tampered`; the key of a void entry only opens, [sync.md section 6.5](sync.md#65-epochs)). Two such entries can start the same epoch number on two branches of a forked device list ([sync.md section 6.5](sync.md#65-epochs)); a grant is checked against either, and the device keeps the key with the key check value it matched.

A device keeps its own grants ([storage.md section 15.1](storage.md#151-tables-for-sync-and-encryption-phase-2)) and opens them with its X-Wing private key from the platform's key store when it opens the database. It does not keep the database keys themselves in the database file.

Vectors: `grant-001` (a grant), `grant-002` (opening it, and grants to refuse).

## 9. Sealed batches

A **batch** is a run of one or more consecutive transactions made under one device id ([ADR 0011 decision 1.2](../decisions/0011-encryption.md#1-what-is-encrypted-on-the-wire)). Batches of a device id are numbered 1, 2, 3, … (`u64`) with no holes; batch numbers are counted separately from write numbers.

### 9.1 The signed message and the batch hash

The **content** of a batch is, for each of its transactions in order, the length of its canonical encoding (`u32`) and the encoding ([storage.md section 5.6](storage.md#56-canonical-encoding-and-digest)). It is at most 5 MiB (5,242,880 bytes). The **payload** is the content as it travels: the content itself with compression 0, or one LZ4 block of it with compression 1 (4.6). For batch `b` of device id `D`:

> `M = "cairndb/s1/batch" || 0x00 || signature suite (u16) || sync id || D || b (u64) || previous (32) || compression (u8) || content length (u32) || SHA-256(payload)`

- `M` is 128 bytes long, however much the batch holds. The signature covers the payload, not the content, so that a receiver checks it **before** it decompresses anything: only a device of the list can hand it bytes to decompress, never the relay or anyone else who holds the epoch's key.
- `previous` is the hash of batch `b − 1` of the same device id; 32 zero bytes for batch 1.
- The batch's **hash** is `SHA-256(M)`. It names the batch's payload, and so its content, whoever seals or passes it on, so the batches of a device id form a chain. A device that passes a batch on MUST keep its payload as it is: the same content compressed again may be other bytes, with another hash.
- The device signs `M` with the device keys bound to `D` in the device list (section 7).

### 9.2 The payload

The **body** is `signature suite (u16) || previous (32) || signature (3,373) || compression (u8) || content length (u32) || payload`: 3,412 bytes and the payload. The **plaintext** is `length of the body (u32) || body`, padded with zeros (4.4) to `max(padme(4 + body length), minimum)`. So the padding hides the length of the compressed payload, not of the content.

### 9.3 The sealed object

- The **header**, 47 bytes: `0x01 || suite id (u16) || sync id || D || b (u64) || epoch (u32)`. The relay sees it.
- The **batch key** is `derive(epoch's database key, "batch-key", sync id || epoch)`.
- The sealed batch is `header || seal(batch key, associated data = header, plaintext)`: the header, then 72 bytes more than the padded plaintext.

Passing a batch on keeps its sealed bytes ([sync.md section 7.5](sync.md#75-sending)). `M`, the hash and the signature do not depend on the seal, so a batch sealed again under a later suite, when a suite is retired ([ADR 0011](../decisions/0011-encryption.md) decision 3, rule 5), keeps them; only the header's epoch and suite and the seal change. A batch is not sealed again after a rotation, with one exception: its own device makes a batch that the relay lost again, with the same `M` and so the same hash, a new signature, and a seal under the current epoch ([sync.md section 7.5](sync.md#75-sending), "Made again").

### 9.4 Taking in a batch

A device MUST check, before it takes in any transaction of a batch, in this order:

1. The kind byte is `0x01` (else `tampered`), and the suite is known (else `unsupportedSuite`) and not older than the suite the database had when the batch's epoch began (else `tampered`). A sealed batch longer than 5 MiB ([sync.md section 14](sync.md#14-limits)) is refused with `tooLarge`, and one of another sync id than the database's, or numbered 0, with `tampered`, before it is opened.
2. It holds a key of the batch's epoch; if not, it keeps the batch back until it has the grant, within the memory of [sync.md section 7.6](sync.md#76-taking-in). An epoch number may have two keys (8.3 step 7); the committed seal (4.2) tells which one opens the batch, so the device tries each. If none opens it and the device list starts that epoch with a key whose key check value matches no key the device holds (the other branch of a fork, or an entry that is void, [sync.md section 6.5](sync.md#65-epochs)), the batch is kept back until that grant arrives, as above; otherwise step 3 refuses it.
3. The seal opens (else `tampered`). The plaintext's length fits, its padding is zeros, and the body is at least 3,412 bytes long (else `tampered`); the body's signature suite is known (else `unsupportedSuite`). Nothing is decompressed yet.
4. `D` is bound to a device in the device list that is current, or that was removed with a cut-off for `D` (step 7). If the entry that binds it is not held yet, or every entry that adds the device is void ([sync.md section 6.4](sync.md#64-the-state-of-a-set)), the batch waits, as in step 2.
5. The signature over `M`, rebuilt from the header, the body and the payload's digest, is valid under that device's keys (else `badSignature`). Because `M` is rebuilt from the header, the signed sync id, device id and batch number always match what the relay saw. Nothing of a batch is stored or decompressed before this check passes. Then the content is read:
   1. The compression is known (else `unsupportedSuite`).
   2. The content length is at least 1 and at most 5 MiB (else `tampered`), checked before any memory is set aside for the content.
   3. With compression 0 the payload is exactly as long; with compression 1 it is an LZ4 block that decodes to exactly that many bytes (4.6; else `tampered`).
   4. The content is used up exactly by its transactions, each at least 40 bytes, the least a transaction's canonical encoding takes, and at most 4 MiB (else `tampered`).
6. Batch 1's `previous` is 32 zero bytes (else `tampered`). If it holds batch `b − 1` of `D`, its hash equals `previous`; if it holds batch `b + 1`, that batch's `previous` equals this batch's hash. If either check fails, the batch is refused with `tampered`; if both batches carry valid signatures, the device keeps the pair as proof that `D`'s keys signed two histories, and reports it. If it holds neither neighbour, this check passes for now and runs when a neighbour arrives. A device that already holds a batch `b` of `D` with another hash refuses this one the same way, and keeps the pair as proof; the same batch again is taken in again without change.
7. If `D`'s device was removed and the batch comes after the removal's cut-off, it is quarantined, as the device list's rules say. A batch below a cut-off at number `n` is accepted only once the accepted batch after it, which chains up to batch `n`, names it as `previous`; until then it is quarantined, and the device takes it in again when that batch arrives.
8. Every transaction was made under `D`, and the transactions are consecutive: each begins with the write number after the last write of the one before it, and the first begins at write 1 for batch 1 (else `tampered`). If the device holds batch `b − 1`, the first begins after its last write; if it holds batch `b + 1`, that batch begins after this batch's last write. If either fails, the batch is refused with `tampered` and the pair kept as proof, as in step 6. Then each goes through [storage.md section 5.5](storage.md#55-taking-in-a-transaction-from-another-device).

The local id of [storage.md section 4.7](storage.md#47-local-only-collections) is never in the device list, so a batch made under it is never taken in (step 4).

Vectors: `batch-001` (batch 1, two transactions), `batch-002` (batch 2, chained to batch 1), `batch-003` (taking in batch 2, and batches to refuse), `batch-004` (batch 2 with a compressed payload, and compressed batches to refuse). In these vectors the transactions are opaque bytes standing for canonical encodings: they test sections 9.1 to 9.3 and steps 1 to 6 of 9.4, not step 8.

## 10. Attachments

Each attachment's content has its own random 32-byte **attachment key**, kept with its content hash (SHA-256 of the plain content) and size in the attachment's metadata, which travels inside batches ([ADR 0011 decision 6](../decisions/0011-encryption.md#6-attachments)). The content is encrypted as a stream (the STREAM construction, with 32-bit big-endian chunk counters):

1. `Ke = derive(attachment key, "stream-encrypt", "")`, `Kc = derive(attachment key, "stream-commit", "")`.
2. Pick a random 19-byte nonce prefix. The **header**, 54 bytes, is `0x03 || suite id (u16) || prefix || HMAC-SHA-256(Kc, 0x03 || suite id || prefix)`.
3. The plaintext stream is `content length (u64) || content`, padded with zeros (4.4) to `max(padme(8 + length), minimum)`.
4. Cut the stream into chunks of 65,536 bytes; the last may be shorter. Chunk `i` (from 0) is encrypted with XChaCha20-Poly1305 under `Ke`, nonce `prefix || i (u32) || last`, where `last` is 1 for the last chunk and 0 otherwise, and the header as associated data. Each chunk is its ciphertext followed by its 16-byte tag.
5. The encrypted attachment is the header followed by the chunks. Its **address** in a store is the SHA-256 of these bytes.

To decrypt: check the header's commitment in constant time, open the chunks in order, and refuse a stream that ends without a chunk marked last or goes on after it (`tampered`). The content length MUST equal the size in the metadata and fit in the stream, and the padding MUST be zeros. A device MUST compare the SHA-256 of the content with the hash in the metadata, and refuse with `tampered` if they differ. A reader that streams content to the app holds back the last bytes of the content until every chunk up to the one marked last has opened, the padding is checked and the hash matches; only then does the stream end successfully. Bytes handed over before are authentic under the attachment key, which every holder of its epoch's key can read, so they do not show who made the stream: a device reads content to the app only from a stream it put itself or downloaded whole and checked against its address (below), never while it downloads.

The same file added twice gets two keys and two different ciphertexts. A resolve that keeps one of a conflict's versions names that version's key, stream and address again, in the same record.

**Where the stream is kept.** The device keeps the encrypted stream itself, the bytes it uploads, in its device store ([storage.md section 15.2](storage.md#152-attachments-phase-2)), and decrypts content only when the app reads it. The attachment key is in the log, inside the database file, and stays there for good: content on the device is as well protected as the file and no better (readable by anyone who can read an unencrypted file), and no plain copy of it is written. The padding minimum is the app's `paddingMinimum` (section 11): the larger of the one the prepare gives and, once the database syncs, the one its sync host was last made with, which the database file keeps (`cairn_meta` `syncPaddingMinimum`, [storage.md section 15.1](storage.md#151-tables-for-sync-and-encryption-phase-2), written once the database syncs; a value kept that is not an allowed minimum is refused with `storage`), so content prepared before a host is made in a later opening is padded as sync asks too.

**The stream's length.** The metadata gives the stream's length (`length`, [storage.md section 15.2](storage.md#152-attachments-phase-2)). For a content of `size` bytes it can only be `54 + P + 16 × ceil(P / 65,536)` with `P = max(padme(8 + size), m)`, for `m` one of the nine allowed padding minimums (4,096 to 1,048,576, section 11); a received attachment whose `length` is not one of these is refused (storage.md section 15.2), and a stream whose padded length gives another `length` is `tampered`. So a writer cannot pad a small file into a large stream.

**Checking a download**, in this order ([sync.md section 7.10](sync.md#710-attachment-content)):

1. The device stores no byte past `length`. A store that gives the stream another size `S` does not hold this attachment's stream: either the store is at fault, or another attachment names the address with the right length and this one's `length` is wrong. The device cannot tell which without the other attachment, so it downloads nothing, and the content counts as missing for this address and length only (`notFound`, [sync.md section 7.10](sync.md#710-attachment-content)); it is never `tampered` for it. A device store keeps, for each address, the length of the stream it holds and checked against the address, whatever length an attachment names; a download not yet checked keeps the length the attachment that asked for it gave, and an attachment's length is compared only with a checked stream's. A download begun for one length is dropped and begun again when an attachment that names the address with another length asks for it.
2. Once it holds `length` bytes, the SHA-256 of the whole stream MUST equal the address. If not, the stream is discarded and the download fails: a fault of the store, tried again later. The relay makes this check on upload, a store of the app's own does not.
3. Only then are the commitment, chunks, padding, content length and hash checked as above, as the app reads. A stream at its address that fails one of them was made that way by the device that put the attachment, since no one else can make other bytes with that hash. It is `tampered` for good: the device keeps the stream, which is the right one for the address (another attachment may name it with the right key), and every read of that attachment fails with `tampered`.

Vectors: `attachment-001` (100 bytes, one chunk), `attachment-002` (150,000 bytes, three chunks), `attachment-003` (decrypting it, and changed streams to refuse).

## 11. Options

CairnDB is a library: it returns keys, words, codes and lists, and the app decides what to show, when and how. Every choice below is an option of the database or of sync, with a default, except `keepRecoveryRoot`, which is not offered yet (section 13) ([ADR 0011 section 9](../decisions/0011-encryption.md#9-options-for-the-app)). The names are API-neutral; each binding spells them in its language's style.

| Option | Values | Default | Section |
|---|---|---|---|
| `encryptionAtRest` | `on`, `off`, `auto` | `auto`: off for a database that never syncs; a database that syncs must be on. Starting to sync (creating a sync database, or joining one) a database file that is not encrypted fails with `invalidValue`, unless the app chose `off`; the app turns encryption on first (5.8). A database in memory is never on disk, and syncs either way. Syncing, resuming included, a plain database file fails the same way. Rust spells `off` as the sync host's `allow_plain_on_disk`, checked when sync is created, joined or resumed; JavaScript as `encryption: false`, checked when a database is opened with `sync`. | 5 |
| `unlock` | one or more of `platform` (the platform's key store; on the web the non-extractable WebCrypto key), `passphrase`, `passkey`, `appKey` (a wrapping key the app gives); each is a key slot. Separately, an app MAY open a database by giving the file key itself, with no slot. Opening tries them in the order the app gives them (5.2). | `platform` | 5.1 |
| `passphraseCost` | Argon2id memory, passes and lanes for new passphrase slots, within 64 MiB to 1 GiB, 3 to 64 passes and 1 to 16 lanes; outside them, opening fails with `invalidValue` | 64 MiB, 3 passes, 1 lane | 5.1 |
| `recoveryWords` | `24` (32-byte root) or `12` (16-byte root) | `24` | 6 |
| `keepRecoveryRoot` (not offered yet) | `true`, `false` | `false` | 6 |
| `paddingMinimum` | a power of two from 4,096 to 1,048,576 bytes | 4,096 | 4.4 |
| `compressBeforeEncryption` | `on`, `off`: whether this device compresses the batches and snapshots it makes. It says nothing about what the device takes in. Off for an app whose synced records hold both secrets and text that someone else can choose ([threat-model.md section 5.15](threat-model.md#515-what-compression-shows)) | `on` | 4.6 |

Helpers, which decide nothing about presentation: the recovery root as bytes when it is made; root to words and words to root (6.1); the fingerprint of the identity and of each device (4.3).

**Safety floors, not options:** data sent through a relay is always sealed and signed (sections 7 and 9); the algorithms are those of the suite (2.2), with no weaker choice; the Argon2id limits of 5.1; padding never below the rule of 4.4; and when encryption at rest is on, it covers the whole database file and its WAL (section 5).

## 12. Errors

These errors are added to the table of [data-model.md section 10](data-model.md#10-errors):

| Error | When |
|---|---|
| `wrongKey` | The key the app gives, or the secret given for a key slot, does not open the key file (5.2). |
| `keyUnavailable` | The platform's key store has no key for this database, or the person cancelled the prompt (5.2). |
| `unsupportedSuite` | An object or the key file names a suite, or an object a compression, this version of CairnDB does not know (2.2, 4.6, 5.2, 9.4). |
| `badSignature` | A received batch or grant has a signature that is not valid, or one by keys that were not a current device's (or the identity's) when it was made (8.3, 9.4). |
| `tampered` | A received batch, grant or attachment fails its seal, its padding, its length, its decompression, its chain, its write numbers or its hash (8.3, 9.4, section 10). |

A key file in a newer version than this CairnDB knows is `formatTooNew` (5.2). An encrypted page that does not open on the device's own disk is reported as `storage`, naming the page (5.3), because damage and tampering cannot be told apart there. A key file whose key is right but whose copies are damaged is `storage` too (5.2). Words that are not a valid encoding are `invalidValue` (6.1).

## 13. Left to other specs

- **The wire format, the device list, reports, snapshots and pairing** are in [sync.md](sync.md): how sealed batches, grants and reports are framed and exchanged, how the relay authenticates devices, the entries of the device list and how concurrent entries merge, a reset by the identity after a theft, and the pairing codes, with their commitment and comparison code ([ADR 0011 decision 4.5](../decisions/0011-encryption.md#4-keys)).
- **Backups** made by CairnDB, under the `backup-key` label, come with backups (phase 2).
- **`keepRecoveryRoot`** (section 11) is not offered yet: CairnDB never keeps the recovery root, and an app that wants it again later keeps it itself ([ADR 0011, amendment of 2026-12-22](../decisions/0011-encryption.md#2026-12-22-cairndb-does-not-keep-the-recovery-root-yet)).

## 14. Test vectors

The vectors are in [`vectors/encryption/`](vectors/encryption/), valid against [`encryption.schema.json`](vectors/encryption.schema.json); [vectors/README.md](vectors/README.md#encryption-vectors) describes them. Each gives every input, including the random ones (keys, nonces, seeds, X-Wing's encapsulation randomness), and every output. They were made with the Rust crates of [ADR 0011 section 7](../decisions/0011-encryption.md#7-libraries) and checked by a second implementation built on other libraries (libsodium, OpenSSL, reference Argon2id, separate ML-KEM and ML-DSA code), with HPKE and X-Wing written from their documents.

## 15. Checklist for implementations

- Every label of section 3 is used once, with its fixed context; keys given to the seal or the stream are only inputs to `derive` (4.1).
- Each sealed object starts with its own kind byte, checked first (4.5).
- The commitment is checked in constant time before decrypting; a wrong key and a damaged slot are told apart by it (4.2, 5.2).
- Padding is zeros, checked on receipt; no padded length is required of the sender (4.4).
- The key file is written to a temporary name first; a change writes the copy that was not read, syncs, then the other (5.1).
- One file key per file, picked from that file's own key file; pages and frames are bound to the file id, page or frame number and WAL salts (5.3, 5.4).
- A frame that does not open ends the log during WAL recovery; one followed by an authentic frame is logged; a later page read of a frame that does not open fails; a rewrite never seals over a frame that does not open (5.4).
- The 100-byte header read is answered from the key file only when page 1 fails and the WAL holds page 1 (5.5).
- Exclusive locking, WAL, `temp_store = MEMORY`, `mmap_size = 0`; no other file kind; no atomic-write characteristics (5.6).
- New files: `journal_mode = MEMORY` then WAL before any write; a creation is discarded only under all the conditions of 5.7; copies with `reserve=40` or `reserve=0`, the target's journal in memory, and the swap marker (5.7, 5.8).
- Words: 12 or 24, four-letter prefixes accepted, checksum required, no PBKDF2 (6.1).
- Hybrid signatures: both halves; strict Ed25519; ML-DSA context = label (section 7).
- Grants: the checks of 8.3 in order, the maker current at one of the points it names, the key check value of either epoch entry of one number (section 8). Batches: the checks of 9.4 in order, nothing stored or decompressed before the signature checks; the content length checked before memory is set aside for it (4.6).
- Attachments: commitment, chunk order and last flag, zero padding, length and content hash before the stream ends successfully (section 10).
