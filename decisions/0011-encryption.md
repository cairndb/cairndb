# 0011. Encryption: on the wire, at rest, keys and algorithms

- **Status:** accepted
- **Date:** 2026-12-10
- **Decided by:** maintainers

## Context

Phase 2 adds sync through a relay that sees only encrypted bytes, encryption on disk and attachments ([ROADMAP.md](../ROADMAP.md)). Phase 4 adds shared spaces with members who can be removed. Before any of this is built, one decision must fix what is encrypted, with what, under which keys, and what the encryption does not protect. The threat model that goes with this decision is [spec/threat-model.md](../spec/threat-model.md).

What the earlier decisions give:

- **One SQLite database per CairnDB database** holds a change log and derived tables ([ADR 0006](0006-records-and-queries-foundation.md), [spec/storage.md](../spec/storage.md)). Sync sends transactions from the log. Each has a **canonical encoding** and a SHA-256 **digest** ([storage.md section 5.6](../spec/storage.md#56-canonical-encoding-and-digest)).
- **Format 1 keeps the whole log** ([ADR 0009](0009-format-1-keeps-the-whole-log.md)): a transaction, once written, stays and is passed on to devices that join later. Whatever protects a transaction must still work years later.
- **Each device numbers its own writes 1, 2, 3, ... with no holes**, and a copied database takes a new device id ([storage.md section 4.5](../spec/storage.md#45-a-copied-or-restored-database)).
- **The web build is SQLite compiled to WebAssembly**, storing its file in the browser's private file system (OPFS) through a SQLite VFS, inside a Worker ([ADR 0006](0006-records-and-queries-foundation.md) decision 5).
- **Attachments** are files that belong to records, kept in pluggable stores; how they are encrypted was left to phase 2 ([ADR 0008](0008-attachments.md)).

Forces from outside:

- **Data recorded today can be decrypted later.** An attacker can store encrypted traffic now and decrypt it once a large quantum computer exists ("harvest now, decrypt later"). The relay keeps every transaction for as long as the database lives, so key exchange must resist this already.
- **Public-key algorithms on elliptic curves are being phased out.** NIST's final transition report ([NIST IR 8547](https://nvlpubs.nist.gov/nistpubs/ir/2026/NIST.IR.8547.pdf), October 2026) deprecates quantum-vulnerable public-key algorithms after 2030 and disallows them after 2035. NIST staff have said, in the public comment period, that hybrid modes, which pair such an algorithm with a post-quantum one, are not the target of the disallowance. As reported on 2026-12-02, the US NSA asked operators of national-security systems to speed up the move to post-quantum cryptography (advisory PP-26-4956); the advisory names no broken algorithm. The NSA's own profile for those systems (CNSA 2.0) asks for ML-KEM-1024 and ML-DSA-87 without hybrids; it does not speak to designs like this one. This decision rests on neither: the log keeps sealed and signed data for years, so a design whose safety rests on elliptic curves alone is a poor bet, whatever the timetable.
- **Post-quantum standards are new.** ML-KEM ([FIPS 203](https://csrc.nist.gov/pubs/fips/203/final)) and ML-DSA ([FIPS 204](https://csrc.nist.gov/pubs/fips/204/final)) are final. Their Rust implementations are young, and none we found has an independent audit.
- **On the web there is no operating-system keychain.** Any key that the page can use, any script running in the page's origin can use too.

Terms used below:

- **Identity:** one person's long-term keys. All of them are derived from the **recovery root**, 32 random bytes, which CairnDB gives to the app (as bytes, and as 24 words through a helper).
- **Device keys:** each device's own signing and key-exchange key pairs, made on the device.
- **Database key:** the random key that encrypts a database's transactions for sync, shared by the devices that sync it. Later, each shared space has its own. A database key has **epochs**: rotating it makes a new key with the next epoch number.
- **File key:** the random key that encrypts one device's copy of a database on disk. It never leaves the device.
- **Grant:** a key encrypted to one device's or identity's public key, so that only that device or identity can open it.
- **Suite:** a fixed set of algorithms, named by a number, the **suite id**.
- **AEAD:** authenticated encryption with associated data: it encrypts, detects any change, and binds extra data that is sent in the clear.
- **KEM:** key encapsulation mechanism: a way to send a fresh secret to the holder of a public key.

## Decision

### 1. What is encrypted on the wire

**1.1 The relay sees only ciphertext of content.** Every transaction a device sends is sealed before it leaves the device. The relay, the network and any server or storage the developer runs instead of the relay see the same sealed bytes. Nothing CairnDB sends lets them read collection names, field names, values, record keys, schema versions, clock readings, what a write saw, or attachment content.

**1.2 The unit sent is a signed batch.** A **batch** is a run of one or more consecutive transactions made under one device id. Batch numbers are counted per device id, 1, 2, 3, ... with no holes, apart from write numbers. Before a batch is sent for the first time, the device:

1. signs it (decision 4.3). The signature covers a fixed domain label, the signature's own suite id, the database's sync id (1.3), the device id, the batch number, the hash of the same device id's previous batch, and the digests of the batch's transactions in order. ML-DSA's context string carries the same label;
2. stores the batch (its bounds, its digests, the previous batch's hash and the signature) in the database, in one SQLite transaction, and records the batch number with the write number in the record kept outside the file ([storage.md section 4.5](../spec/storage.md#45-a-copied-or-restored-database)), with the same compare-and-set. A record that does not match means a copy or a restore: the device takes a new device id, as storage.md says, so a batch number is never used for two different batches;
3. puts the transactions' canonical encodings and the signature in one payload, with the payload's real length inside it, pads it (1.4) and seals it with the database key of the current epoch (decision 4.2). The associated data of the seal holds the sync id, the device id, the batch number, the key epoch and the seal's suite id, all of which the relay sees.

The signature covers plaintext digests, not ciphertext, so a device can pass on another device's batch, and a batch sealed again under a later suite, when a suite is retired (decision 3, rule 5), keeps its signature. A batch is not sealed again after a rotation: it is always sent as the same bytes ([ADR 0012](0012-sync-protocol.md) decision 4). Each batch names the previous one by its hash, so the batches of one device id form a chain: a device that holds batch *n* can tell whether a batch offered as *n* − 1 is the real one. Two different signed batches with the same device id and number are proof that the device's keys were misused; a device keeps both and reports it to the app.

A receiving device MUST check, before it takes in any transaction of a batch ([spec/encryption.md section 9.4](../spec/encryption.md#94-taking-in-a-batch) gives the exact order):

1. the seal opens;
2. the associated data matches the signed sync id, device id and batch number;
3. the signature is valid under fixed verification rules, the same in every build (strict Ed25519 verification, [spec/encryption.md section 7](../spec/encryption.md#7-signatures));
4. the signer's keys are bound to that device id in the device list (decision 5.3);
5. the previous batch's hash matches the batch it holds, if any;
6. every transaction in the batch was made under that device id and is listed by digest.

The local id of [storage.md section 4.7](../spec/storage.md#47-local-only-collections) is never put in the device list, so a batch made under it always fails these checks.

A device takes in transactions one by one, across all the batches it fetched, each once it holds what it saw ([storage.md section 5.5](../spec/storage.md#55-taking-in-a-transaction-from-another-device), [ADR 0012](0012-sync-protocol.md) decision 4); a batch it cannot finish yet is fetched again later, and the transactions it holds are skipped, matched by digest. A device passes on another device's batch only whole, and only if it holds every transaction of it; a batch with a quarantined transaction ([storage.md section 5.7](../spec/storage.md#57-quarantine)) is not passed on by that device.

The signature covers a batch of digests, not each transaction's canonical encoding, and a device that removes log entries later keeps each batch's bounds, digests, previous hash and signature ([storage.md section 15](../spec/storage.md#15-left-to-later-phases)).

**1.3 What the relay must see.** The relay stores and forwards batches, refuses unknown devices, finds missing batches and counts usage. It sees:

| The relay sees | Why |
|---|---|
| The database's **sync id**: 16 random bytes, not its name | To keep a database's batches together |
| Each device's id and public keys, and the signed list of devices (decision 5.3) | To let only current devices upload and download |
| For each batch: the device id, the batch number, the key epoch, the suite id, its padded size and when it arrived | To store batches in order, find gaps and repeats, and pass them on |
| Which device holds a grant for which epoch, and each grant's size | To give each device its grants |
| For each report: its device, epoch and sequence ([ADR 0012](0012-sync-protocol.md) decision 7) | To keep the latest per device |
| For each attachment: its address (a hash of its ciphertext), padded size and times | To store and serve it |
| IP addresses, times of connection, how often each device syncs | Unavoidable for any server |

It does not see write numbers, how many writes or transactions a batch holds, or which records, collections or fields a batch touches. Batch numbers replace write numbers on the wire for this reason.

**1.4 Sizes are padded.** A sealed payload is padded to the size given by the Padmé rule ([Nikitin et al., "Reducing metadata leakage from encrypted files and communication with PURBs", PETS 2019](https://arxiv.org/abs/1806.03160)): at most 12 % larger, and a size reveals far fewer bits. The real length is kept inside the sealed bytes, so padding is authenticated and can be removed without doubt. Attachments are padded the same way, inside their encrypted stream (decision 6). Padding hides small differences, not large ones: a 10 MB photo still looks larger than a short note.

### 2. What is encrypted at rest

**2.1 The whole database file and its write-ahead log** are encrypted, on every platform, by the same code: an **encrypting VFS layer** written in Rust, which sits between SQLite and the platform's own VFS (the operating system's files on native, OPFS on the web). This applies to a database the app opens with encryption on; whether it is on is the app's choice, with a default (section 9).

- **Pages.** Each page of the database file is sealed with the file key using the suite's AEAD (decision 3) and a new random nonce at each write. The nonce and the authentication tag are kept in space SQLite reserves at the end of each page (its "reserved bytes" setting), 40 bytes per page in suite 1. Every page, page 1 included, is encrypted whole; the file holds nothing in the clear. The associated data binds the suite id, the kind of file, a random **file id** kept in the key file, and the page number.
- **The write-ahead log.** Each WAL frame (its 24-byte header, which holds checksums SQLite computes over the plain page, and its page) is sealed as one unit, with its nonce and tag in the page's reserved bytes. The associated data binds the file id, the frame's position and the salts of the WAL header, which change each time SQLite starts the WAL again, so a frame of another file or of an earlier run of the WAL does not open. The WAL file's own 32-byte header holds no content and stays as SQLite writes it.
- **One key per file.** The layer MUST take the file key of each file it opens from that file's own key file, never one key for every file. SQLite does not check which database a WAL belongs to: with one key shared by two databases, the WAL of one put beside the other would be replayed into it. The file id in the associated data is a second guard.
- **Only these files reach the disk.** An encrypted database MUST use WAL mode, so there is no rollback journal; MUST keep temporary tables and files in memory (`temp_store = MEMORY`); MUST turn off memory-mapped reads (`mmap_size = 0`), which would bypass the layer; and MUST use exclusive locking, which keeps the WAL index in memory instead of a `-shm` file (the layer has no shared-memory methods). The layer MUST refuse to open, for an encrypted database, any other kind of file SQLite asks for (a rollback or super-journal, a temporary or transient file), so a setting changed by mistake fails loudly instead of writing plain data. Two cases need a journal and keep it in memory: a **new file** is created in `journal_mode = MEMORY` and switched to WAL before anything else is written (a stop during creation leaves a new, empty file, which is discarded); and the target of a copy (2.5) keeps its rollback journal in memory, for the one target the core names, because a failed copy is thrown away. The core sets WAL mode, the page size and the reserved bytes before it writes anything, unlike the open path of phase 1. The files that reach the disk are the database file and its WAL (sealed), the key file (no content), and the platform's plain record of the device id and highest write number ([storage.md section 4.5](../spec/storage.md#45-a-copied-or-restored-database)).
- **The key file.** The keys and settings needed to open the file are kept beside it, in a small **key file** that holds no content: a magic number, its version, the suite id, the file id, the page size and reserved-byte count, a **key check value** derived from the file key (so a wrong key is told from a damaged file and reported as `wrongKey`, also for a key the app gives), and one or more **key slots**, each the file key sealed to one way of unlocking it (2.3). Each slot's seal carries a key commitment, which tells a damaged slot from a wrong key. The key file holds two copies of this, each with a sequence number and a MAC under a key derived from the file key. A change writes first the copy that was **not** the newest whole copy, syncs, then writes the other. Writing the same copy first every time can lose both: if a stop tore copy B during one change, a stop during the next change, which overwrites copy A first, leaves no whole copy. A key file whose MAC fails after unlocking is refused, so its suite and slots cannot be changed unnoticed. The key file belongs with the database file: a backup or copy of one without the other cannot be opened. (It is not the record of [storage.md section 4.5](../spec/storage.md#45-a-copied-or-restored-database), which MUST NOT be copied.)
- The key file is beside the database file, not inside it, because a header in front of the file would shift every page away from where SQLite expects it, including the byte range it uses for locks on Windows. The page size is in the key file because page 1 is sealed: the layer needs it before it can read anything.
- **A torn page 1 must not stop the open.** SQLite reads the first 100 bytes of the main file at open, only to learn the page size; page 1 itself it then reads through the WAL. A stop in the middle of a checkpoint can tear page 1 while the WAL still holds a good copy. When page 1 does not authenticate at that first read, and the WAL holds page 1, the layer answers the read from the key file's settings. The real page 1 must still authenticate whenever it is read as a page.

The exact layout, with test vectors, is in [spec/encryption.md](../spec/encryption.md) section 5.

**2.2 What on-disk encryption does not do.** Someone who can write to the file can put back an older version of a page or of the whole file, and the layer cannot tell. Detecting that needs a tree of hashes over all pages, which costs a write to the top of the tree on every commit; we do not do it. **A WAL frame changed or removed is not reported either: the database silently goes back to the last commit before it**, because a frame that fails to authenticate is read as the end of the log, as a frame torn by a crash must be (the frames of an unfinished transaction can reach the disk out of order, so a torn frame cannot be told from a changed one in general; the layer logs the case where an authentic frame follows a failed one). An attacker who reads the file while the database is open, on a running device, is not stopped either (see the threat model).

What stays visible to someone who reads the files: the sizes of the database file and the WAL and when they grow, which pages changed between two copies, the WAL's 32-byte header, the key file's fields outside the slots' sealed keys (version, suite, sequence, file id, page size, the number, kinds and parameters of the slots), the platform's plain record of the device id and highest write number, and on the web the file names that the OPFS pool keeps in clear in each file's header.

**2.3 Where the file key is kept, per platform.** The core asks the binding for the file key through one interface; each binding says what it offers:

| Platform | Where the file key is kept | What it protects against |
|---|---|---|
| macOS, iOS | The Keychain, as an item that stays on this device and is readable after the first unlock since start-up (so sync can run in the background) | A copied file, a backup, a device stolen while switched off or not yet unlocked since start-up; not a device stolen later while merely locked |
| Android | Encrypted with a key in the Android Keystore (hardware-backed where the phone has it) | The same as macOS and iOS |
| Windows | Encrypted with DPAPI for the current user (Credential Manager) | A copied file or disk; not other programs running as the same user |
| Linux desktop | The Secret Service (a desktop keyring) where one runs | The same as Windows; where none runs, the app must give the key |
| Node, servers | The app gives the key (for example from its key management service) | Whatever the app's key store protects |
| Web browsers | See 2.4 | Little, by default |

On every platform the app can instead give the file key itself, or ask CairnDB to unlock it with a **passphrase** (stretched with Argon2id, decision 3). Each way of unlocking is one key slot in the key file, so a database can have several, and adding one does not encrypt the file again. Each passphrase slot stores its own Argon2id settings. Two limits of passphrase slots are documented: anyone with a copy of the key file can try passphrases offline, at Argon2id's cost per guess; and changing the passphrase does not change the file key, so whoever had the old key file and the old passphrase can still open the file. Changing the file key itself means copying the database into a new file (2.5).

**2.4 On the web, said honestly.** A browser offers no keychain. CairnDB on the web:

- encrypts the OPFS file like any other, so the format is the same everywhere and a copied file alone cannot be read;
- by default keeps the file key encrypted by a **non-extractable** WebCrypto key stored in the same origin's IndexedDB. Script cannot read that key's bytes, but any script running in the origin can ask the browser to use it, and the browser keeps it in the same profile folder as the file. So the default protects against a copy of the OPFS file taken alone, **not** against someone with the whole browser profile or the device's disk, and **not** against script in the page;
- lets the app unlock with something the browser does not keep: a passphrase, a key from the app's own server after login, or a passkey's PRF output where the browser supports the WebAuthn PRF extension. Only these protect the data on a stolen or copied device.

No setting protects data from script running in the app's own origin (a cross-site scripting flaw, a hostile third-party script, a hostile browser extension): such script can ask the Worker for the data as the app does.

**2.5 Turning encryption on or off**, or changing the file key, copies the database into a new file through the other VFS (SQLite's `VACUUM INTO`, with `reserve=40` in the target's URI to turn encryption on and `reserve=0` to turn it off), then replaces the old file and its key file, in an order that a stop can always finish or undo. The old file is deleted, but its bytes may stay on the disk or in the file system's history; the documentation says so. Exports ([data-model.md section 12](../spec/data-model.md#12-export-and-import)) stay plain JSON Lines: what the app does with an export is the app's choice. Backups that CairnDB makes (phase 2) are sealed with the database key, like batches; a database that does not sync has no database key, so its backups are sealed with a key the app gives or one derived from a passphrase.

### 3. Algorithms and suite 1

Every sealed or signed object carries the suite id that made it: sync batches, grants, the key file, attachments, device list entries and backups. Suite 1 is:

| Purpose | Algorithm | Standard |
|---|---|---|
| Encrypting data (batches, pages, attachments, grants' payloads) | XChaCha20-Poly1305, 24-byte random nonces | [draft-irtf-cfrg-xchacha](https://datatracker.ietf.org/doc/draft-irtf-cfrg-xchacha/) (an expired research-group draft, not an RFC, but widely implemented), over [RFC 8439](https://www.rfc-editor.org/rfc/rfc8439) |
| Key commitment, so a ciphertext opens under one key only | HMAC-SHA-256 over the nonce and associated data, stored with the ciphertext and checked in constant time before decrypting. The encryption key and the commitment key are both derived from the object's key with HKDF; the object's key is never used directly. Carried by every object sealed under a key that more than one device holds, or that more than one secret unlocks: batches, grants' payloads, attachments, backups, key slots. Database pages do not carry it: each file has its own key, held by one device | [RFC 2104](https://www.rfc-editor.org/rfc/rfc2104) |
| Hashing | SHA-256 (as the log's digests already are) | FIPS 180-4 |
| Deriving keys | HKDF-SHA-256, with labels that name CairnDB, the purpose and the suite | [RFC 5869](https://www.rfc-editor.org/rfc/rfc5869) |
| Sending a key to a public key (grants) | HPKE in base mode with the X-Wing KEM: X25519 and ML-KEM-768 together | [RFC 9180](https://www.rfc-editor.org/rfc/rfc9180), [draft-connolly-cfrg-xwing-kem](https://datatracker.ietf.org/doc/draft-connolly-cfrg-xwing-kem/) and draft-ietf-hpke-pq, both Internet-Drafts whose details have changed between versions: the spec pins one version of each (X-Wing -11 at this date) and its test vectors; FIPS 203 |
| Signatures | Ed25519 and ML-DSA-65 together: both signatures, and a verifier requires both | [RFC 8032](https://www.rfc-editor.org/rfc/rfc8032), FIPS 204 |
| Stretching a passphrase | Argon2id, at least 64 MiB of memory and 3 passes | [RFC 9106](https://www.rfc-editor.org/rfc/rfc9106) |
| Recovery words | The BIP-39 English word list: 24 words for 32 bytes, with its checksum | BIP-39 |
| Randomness | The operating system's generator; `crypto.getRandomValues` on the web | |

Why these:

- **XChaCha20-Poly1305** is fast in software, also in WebAssembly, where AES has no hardware help. Its 24-byte nonce is long enough to pick at random for every message, so no counter has to be kept in step between devices, tabs or copies of a file. It does not commit to its key, so a commitment tag is added: without it, a member who holds two keys could make one ciphertext that opens to different content under each.
- **Hybrid key exchange (X-Wing).** Grants are stored on the relay for years, so they must resist "harvest now, decrypt later": ML-KEM-768 gives that. X25519 stays in, so a flaw in the young ML-KEM or its implementation does not on its own expose keys. X-Wing fixes one way to combine the two, with a security proof, rather than one of our own. Its public key is 1,216 bytes and its ciphertext 1,120 bytes; a grant is sent once per device and epoch, so the size does not matter.
- **Hybrid signatures (Ed25519 and ML-DSA-65).** Forging a signature needs the attacker's computer at the time of the forgery, not later, so signatures are less urgent than key exchange. We still take the hybrid now, for two reasons: the log keeps signed batches for years and passes them to devices that join later, so a signature made today must still be trusted long after; and changing a signature scheme later means signing old history again, on every device that holds it. An ML-DSA-65 signature is 3,309 bytes, which is why one signature covers a batch, not each transaction (decision 1.2).
- **Ed25519 and X25519, not NIST P-curves.** Both kinds are quantum-vulnerable and both are covered by the hybrids. The 25519 curves have simpler, constant-time implementations and audited Rust crates that build for WebAssembly.
- **ML-KEM-768, not 1024**, and **ML-DSA-65, not 87.** Both are NIST's middle security category, the common choice outside national-security systems, with smaller keys and signatures. A later suite can raise them.

**Rules for suites (crypto agility):**

1. A device MUST refuse an object whose suite id it does not know, with `unsupportedSuite`. It never falls back to another suite and never negotiates one with the relay.
2. Each database records its current suite in its signed device list (decision 5.3). A device MUST refuse a batch sealed under a suite older than the one the database had when the batch's epoch began, so a relay cannot make devices use an older suite.
3. A new suite comes with a new release of CairnDB. A database moves to it by rotating its key (decision 4.4) under the new suite; old batches keep their old suite and stay readable.
4. Key derivations name the suite in their labels, so the same recovery root gives new keys under a new suite. When a database moves the identity to a new suite, one device list entry signed by both the old and the new identity keys binds the new public keys to the old ones.
5. A suite is removed from the code only after a release that re-seals what it protects; this is a later decision, made when it is needed.

### 4. Keys

**4.1 The recovery root and the identity.** When a person first turns on sync, CairnDB makes a recovery root: 32 random bytes, returned to the app once. CairnDB gives helpers to turn the root into words and back; how the app presents it to the person (words, a QR code, a file, or not at all) is the app's choice. From the root, with HKDF-SHA-256 and a label per key, the device derives the identity's key pairs: a signing pair (Ed25519 and ML-DSA-65 seeds) and a KEM pair (an X-Wing seed). The root is the only secret needed to get back everything after losing every device. The relay never holds it.

- 32 bytes, not 16, because the root also protects keys meant to last for years. A 16-byte root is enough today against classical attacks, but leaves less margin against a quantum search for it.
- **Devices do not keep the root or the identity's private keys** after setup, unless the app turns that option on (section 9). The words are needed only to recover, to add a device when no other device is at hand, and to reset the device list ([ADR 0012](0012-sync-protocol.md) decision 5.5). A stolen device then does not carry the identity with it.

**4.2 The database key.** Each database that syncs has a random 32-byte database key per epoch, made by the device that turns on sync (epoch 1) or rotates it. It reaches devices only as grants:

- one grant per current device, sealed to that device's KEM public key;
- one grant sealed to the identity's KEM public key, so the recovery words can open every epoch.

Grants are signed by the device that made them and stored on the relay. A grant binds, in HPKE's `info` input and in what its signature covers, the sync id, the epoch, the suite and the id of the device or identity it is for, and the signature covers the grant's encapsulated key and ciphertext, so the relay cannot pass a grant off as one for another epoch or recipient. The device list entry that starts each epoch (5.3) carries a **key check value** derived from the new key with HKDF, and a device MUST check every grant it opens against it, so a device cannot give different devices different keys for one epoch. That entry also carries the identity's grant, and a device MUST refuse an entry that starts an epoch without it, so a thief who rotates the key cannot lock the recovery words out ([spec/sync.md section 6.3](../spec/sync.md#63-authorised-entries)). The grants to devices travel beside the entry and are not part of its authorisation: a device that lacks the current key rotates again ([ADR 0012](0012-sync-protocol.md) decision 5.2). Logging in to a relay is signed with the device's own signing keys ([ADR 0012](0012-sync-protocol.md) decision 3), never with a key that protects content. Each kind of object has its own key: batches use a key derived from the database key with their own HKDF label, grants a key from HPKE, attachments a random key per file carried inside batches, and the kind byte and labels of each object differ, so one kind of object can never be passed off as another ([spec/encryption.md sections 3 and 4.5](../spec/encryption.md#45-kind-bytes)).

In phase 4 each shared space gets its own key in the same way, granted to each member's devices. The database key then protects what is not in any shared space.

**4.3 Device keys.** Each device makes its own signing pair (Ed25519 and ML-DSA-65) and KEM pair (X-Wing) for each database it syncs, when it first syncs that database, and keeps the private keys in the platform's key store (decision 2.3). Keys per database stop a relay from linking two databases by a device's keys ([ADR 0012](0012-sync-protocol.md) decision 3). The same signing keys sign the device's batches, grants, device list entries, reports and logins to the relay. Every device id the device writes under is bound to its device keys by an entry in the device list before any of its batches is sent: the first device's ids by the list's first entry, and every later device's one id, derived from its keys, by the entry that adds it. A copied or restored database, which must take a new device id ([storage.md section 4.5](../spec/storage.md#45-a-copied-or-restored-database)), makes new keys and adds itself ([spec/sync.md section 7.9](../spec/sync.md#79-a-copied-or-restored-database)).

**4.4 Rotation.** Rotating the database key makes a new epoch: a new random key, granted to every current device and to the identity. New batches use the current epoch; old batches keep the epoch they were sealed under, and devices keep old epochs' keys to read them. Rotation happens when a device is removed (decision 5.2), when a database moves to a new suite, when the app asks, and when the device list needs it: after a device leaves by itself, or when a current device still lacks the current key ([ADR 0012](0012-sync-protocol.md) decision 5.2). It does not encrypt old batches again: anyone who had an old key keeps what it opens.

**4.5 A new device gets keys** in one of three ways:

1. **Pairing with a device the person already has.** The existing device makes a pairing code holding a one-time secret and, for a code to scan, the database's sync id and the identity's fingerprint, so the new device knows which device list it is joining. The app carries the code to the new device (for example as a QR code to scan, or text to type; CairnDB does not draw it). A device's public keys, about 3.2 KB, do not fit in a QR code, so the new device sends them back through a short-lived mailbox on the relay, under a mailbox id and a MAC key derived from the secret: the relay cannot compute the MAC key, so it cannot swap the keys. The existing device adds the new device to the device list and sends it grants through the relay; the grants need no tag of their own, because the new device checks the signed entry that adds its keys. A code short enough to type is too weak for a MAC against a relay that tries every value. For a typed code, each device commits to its facts and a random value before it sees the other's, and reveals them after. CairnDB then gives both apps a short code computed from both, for the person to compare before the new device is added. Committing first stops the relay from trying many keys until the codes match. [spec/sync.md section 9](../spec/sync.md#9-pairing) gives the exact steps.
2. **The recovery words.** The device derives the identity, proves it to the relay by signing a challenge with the identity's keys, opens the identity's grant in each entry that starts an epoch, and adds itself to the device list with an entry signed by the identity.
3. **A key the app manages itself.** The app can give CairnDB the database key directly, for example from its own server. CairnDB then does no key distribution, and the app takes on everything this decision says about grants and removal.

### 5. Devices: lost, removed, and the device list

**5.1 Phase 2 covers one person's own devices.** It lets the person see their devices and remove one. Members, roles and removing a member are phase 4.

**5.2 What a removal does.** Removing a device:

- adds a signed entry to the device list that names the device and, **for each device id bound to it** (decision 4.3), the last batch of that id that is still accepted, by number and hash. The removing device names the last batch of each id that it holds. Each batch names the previous one by hash (decision 1.2), so the hash pins the content of every accepted batch, and a batch signed later with a number at or below the cut-off, but other content, is refused;
- rotates the database key (decision 4.4) in the same entry, granting the new epoch only to the remaining devices and the identity. A device that leaves by itself cannot give the others a key it holds itself, so its entry starts no epoch, and the next current device to sync rotates;
- makes the relay refuse the removed device's later uploads and connections.

**After the cut-off.** Another device may already hold batches of the removed device beyond the cut-off, received before the removal reached it, and may have written transactions that saw them. When a device takes in the removal entry, it quarantines those batches' transactions and everything that depends on them, exactly as [storage.md section 5.7](../spec/storage.md#57-quarantine) does for a bad transaction, taking a new device id if any of its own transactions is among them. So every device that holds the removal ends with the same writes, whatever order things arrived in. The app is given the list of writes that were set aside.

**What a removal does not do.** A removed device keeps everything it had already read and the keys of earlier epochs; removal protects only what is written after it, and only by devices that have learned of it:

- a device that is offline goes on sealing under the old epoch until it learns of the removal, and what it writes meanwhile can be read with the old key;
- a relay that works with the removed device can hold back the removal and the rotation from other devices, which then keep sealing under the old epoch; a device notices only when it compares its device list with another device's;
- a thief with an unlocked device can add a device of their own before the person removes the stolen one. So removing a device returns every device the removed one added, for the app to offer removing them too.

A lost device that is still unlocked when the thief gets it can read everything up to the removal.

**5.3 The device list** is a set of signed entries per database. Each entry names, by hash, the entries its signer held (its parents), and carries a number one higher than its highest parent's. Entries create the list (with the identity's keys, the first device and the device ids its log already uses), add a device (with its public keys; its one device id is derived from them), remove one (with its cut-offs and, in the same entry, a new epoch), rotate the key, or reset the list with the recovery words; kinds to change the suite, and phase 4's kinds, are reserved. Each entry is signed by a current device or by the identity. The first entry is signed by the identity, so the identity's fingerprint (4.5) anchors the list. The relay stores the entries and can read them, so that it knows which devices to accept; it cannot forge or change entries, and devices detect a dropped entry from the hashes. Two devices can add entries at the same time while offline, so the list forks. There is no merge entry: the state of the list is a function of the set of entries a device holds, the same on every device whatever the order of arrival. [ADR 0012](0012-sync-protocol.md) decision 5 decides how concurrent entries combine (two devices removing each other, two rotations of the same epoch, a reset that restates the list and may keep devices removed before), and how devices tell a fork from a relay that shows different devices different entries. [spec/sync.md section 6](../spec/sync.md#6-the-device-list) gives the rules, with test vectors. Device names are not in the list: they are kept, encrypted, in the database's own data.

**5.4 Phase 2 must already allow for phase 4.** The phase 2 formats MUST carry, from the first release that syncs: the suite id and key epoch on every sealed object; grants per device, not one shared secret; a device list whose entries name their signer; chained batch numbers that let a removal name its last accepted batch by hash; and room in the device list for entries of kinds phase 4 adds (members, roles). How an entry signed by the identity resets the list after a theft is decided by [ADR 0012](0012-sync-protocol.md) decision 5.5, with test vectors in [spec/vectors/sync/](../spec/vectors/sync/).

### 6. Attachments

- Each attachment's content has its own random 32-byte key. The key, the content's hash and size are kept in the attachment's metadata, which is part of the record and so travels inside batches, encrypted with the database key. The database key therefore protects every attachment, and rotating it does not encrypt files again.
- Content is encrypted in chunks of 64 KiB with the STREAM construction over XChaCha20-Poly1305 ([Hoang, Reyhanitabar, Rogaway and Vizár, "Online authenticated-encryption and its nonce-reuse misuse-resistance", CRYPTO 2015](https://eprint.iacr.org/2015/189)), so files of any size are encrypted and decrypted as streams, a missing, extra or reordered chunk is detected, and a file is never held whole in memory. The total length is padded with the Padmé rule (decision 1.4).
- Every store (the device, the relay, one the app runs) holds only ciphertext. On the device, content is sealed when it is added, not later. An attachment's address in a store is the SHA-256 of its ciphertext, which the relay can check on upload.
- A device MUST check the decrypted content against the hash in the attachment's metadata before it hands the content to the app, and refuse it with `tampered` if it differs.
- The same file added twice gives different ciphertext, so a store cannot tell that two people hold the same file.

### 7. Libraries

CairnDB writes no cryptographic primitive of its own. All of them come from published Rust crates that build for native targets and for `wasm32-unknown-unknown`, behind one internal crate whose public API never shows the crates' types, so one can be replaced without touching the rest. Candidates, with their audit status as found on 2026-12-10:

| Purpose | Crate | Audit status |
|---|---|---|
| XChaCha20-Poly1305 | `chacha20poly1305` (RustCrypto) | An earlier version audited by NCC Group, 2020 |
| X25519, Ed25519 | `x25519-dalek`, `ed25519-dalek` 2.x, over `curve25519-dalek` | An earlier version of `curve25519-dalek` audited by Quarkslab, 2019; versions of `ed25519-dalek` before 2.0 have a known flaw (RUSTSEC-2022-0093), so 2.x only |
| SHA-256, HKDF, HMAC | `sha2`, `hkdf`, `hmac` (RustCrypto) | No separate audit found; very widely used |
| HPKE with X-Wing | `hpke` (its documentation lists RFC 9180 and the post-quantum KEMs of draft-ietf-hpke-pq, X-Wing included; the pull request that adds it confirms this is in a released version) | No independent audit found |
| ML-KEM-768 | the ML-KEM inside `hpke` (RustCrypto `ml-kem`), checked against `libcrux-ml-kem` | Neither audited. `libcrux-ml-kem` is formally verified for correctness and freedom from panics; its authors claim secret independence for parts of it, but not for the compiled program |
| ML-DSA-65 | `libcrux-ml-dsa` or RustCrypto `ml-dsa`, chosen when signatures are built | Neither audited |
| STREAM | `aead-stream` (RustCrypto) | No audit found |
| Argon2id | `argon2` (RustCrypto) | No audit found |
| Recovery words | a BIP-39 word list crate, or the list itself (it is a data file) | Not cryptographic |
| OS key stores | `keyring` on desktop; Keychain and Keystore through the Swift and Kotlin bindings (phase 5) | Not cryptographic |

Because the post-quantum crates have no audit, every hybrid keeps its classical half, so a flaw in the logic or mathematics of the post-quantum half alone does not break confidentiality or authenticity. (A flaw that crashes the program can still stop a device from syncing.) The code that builds this layer MUST come with the standards' known-answer tests for every primitive, run in native and WebAssembly builds, and differential tests between two ML-KEM implementations. Each new dependency is added on purpose, with a reason in its pull request, as [CONTRIBUTING.md](../CONTRIBUTING.md#5-code) asks. An independent review of the encryption layer before 1.0 is planned (it is a cost the maintainers decide on).

### 8. Where it is specified, and what comes next

- [spec/encryption.md](../spec/encryption.md): the key file, the page and WAL frame layout, the sealed batch, grants, key derivations and their labels, the kind bytes, the commitment tag, attachments and padding, with test vectors that every binding runs.
- [spec/sync.md](../spec/sync.md), with [ADR 0012](0012-sync-protocol.md): the wire format, the relay protocol, the device list, reports, snapshots and pairing, which use decisions 1, 4 and 5.
- [storage.md section 15.1](../spec/storage.md#151-tables-for-sync-and-encryption-phase-2): the tables for batch signatures, grants and the device list.
- The errors `wrongKey`, `keyUnavailable` (the key store has no key, or the person cancelled), `unsupportedSuite`, and `badSignature` and `tampered` for received data that fails its checks, in the error table of [data-model.md section 10](../spec/data-model.md#10-errors).
- To come with the code: each binding names the options of section 9 in its API; bindings for Node and servers document that device keys and the storage.md 4.5 record must not come back from a virtual machine snapshot, which would reuse write and batch numbers; and the claims and limits in [spec/threat-model.md](../spec/threat-model.md) go into the documentation's Security section before the first release that syncs, as [SECURITY.md](../SECURITY.md) promises.

### 9. Options for the app

CairnDB is a library with no user interface: it returns data (keys, words, codes, lists of devices) and the app decides what to show, when, and how. The developer of the app also chooses how CairnDB protects the app's data: every choice below is an option of the database or of sync, with a default that suits most apps. Options change how keys are kept and what the person must do; none of them weakens what the relay or the network can see.

| Option | Choices | Default | What it trades |
|---|---|---|---|
| Encryption on disk | on, off, or automatic | automatic: on when the database syncs, off when it never syncs | On protects a lost or copied device; but if the app loses the key and the data is not synced, the data is gone for good. |
| How the file key is kept (2.3, 2.4) | the platform's key store, a passphrase (Argon2id), a passkey, a key the app gives (for example from its own server); several at once, each a key slot | the platform's key store (on the web, the WebCrypto key of 2.4) | Stronger ways ask more of the person (typing a passphrase, a passkey prompt) or of the app (a server). |
| Recovery words (4.1) | 24 words (a 32-byte root) or 12 words (a 16-byte root, stretched to 32 bytes by HKDF) | 24 | 12 words are easier to write down; 24 keep a full security margin against quantum search. |
| Devices keep the recovery root (4.1) | yes or no | no | Yes lets the app get the root again later and add devices without it; a stolen device then carries the identity. |
| Padding of sealed batches (1.4) | the Padmé rule with a minimum of 4,096 bytes, or a larger minimum | 4,096 bytes | More padding hides sizes better and costs bandwidth. It cannot be turned off, nor set below the Padmé rule. |

Not options, so that every database keeps the same floor:

- Data sent through a relay is always sealed and signed (sections 1 and 3).
- The algorithms are those of the suite (section 3); an app cannot pick weaker ones. A new suite comes with a new CairnDB version.
- When encryption on disk is on, it covers the whole file and its write-ahead log (2.1): there is no per-field choice.

## Consequences

- The relay and any server a developer runs can store and forward data without being trusted with its content. What they still learn is listed (decision 1.3) and repeated in the threat model.
- Data recorded today stays confidential even against a future quantum computer, as long as ML-KEM or X25519 holds; signatures hold as long as Ed25519 or ML-DSA does.
- Every platform encrypts its database file with the same Rust code and format, the web included, but on the web the default protection is weak, and the documentation must say so.
- Costs: each page loses 40 bytes to the nonce and tag (about 1 % of a 4 KiB page) and every page read and write is encrypted, which phase 2's benchmarks measure against an unencrypted file; each batch carries about 3.4 KB of signatures, so devices should batch writes made close together before sending; grants are about 4.6 KB each with their signatures, once per device and epoch.
- Losing every device and the recovery words loses the data: no one, not the relay, the developer or the maintainers, can recover it. For a database that does not sync, losing the file key loses the data unless the app kept another key slot.
- We maintain an encrypting VFS layer: new, security-critical code. It needs its own crash tests, tests that every byte written to disk is encrypted, and tests against tampered pages, in native and WebAssembly builds.
- Removing a device protects data written after the other devices learn of it, because devices do not keep the identity's keys; the price is that adding a device needs another device or the recovery words.
- Phase 2's formats carry suite ids, epochs, per-device grants and a signed device list from the start, so phase 4 adds members without changing them.

## Options considered

### On the wire

- **Send write numbers in the clear, as the log stores them.** The relay could answer "what is newer than this version vector" itself. Rejected: it shows the relay how many writes each device makes. Batch numbers give the relay what it needs for ordering and gaps.
- **One signature per transaction.** Simpler to pass on, but with hybrid signatures it adds 3.4 KB to every transaction, often more than the transaction itself. Rejected in favour of batches.
- **No padding.** Simpler, but sizes then show exactly how long each value is. Padmé costs at most 12 %.

### At rest

- **A widely used encrypted fork of SQLite** (AES-256-CBC with HMAC-SHA512 per page). Mature. Rejected: it is a separate build of SQLite with its own C cryptography, it has no supported WebAssembly build for our Rust-owned SQLite, so the web would need something else, and it would bring a second set of algorithms.
- **SQLite's own paid encryption extension.** Official, but needs a paid licence per product and access to closed source, which an open-source library cannot pass on to its users. Rejected.
- **An MIT-licensed encrypting VFS layer in C**, with a ChaCha20-Poly1305 mode. The closest to our design and the fallback if our own layer fails its tests. Not first choice: its cryptography is C code outside the audited Rust crates, and its WebAssembly use over our Rust OPFS VFS is not established.
- **Encrypting values only**, field by field. Rejected: queries, sorting and indexes run on values in SQLite, so they would either stop working or need the values in the clear somewhere.
- **No encryption at rest; rely on the operating system's disk encryption.** That protects a powered-off device with full-disk encryption on, but not a copied file, a backup, a synced app folder or the browser's storage. Kept as what the app gets if it does not turn encryption on.
- **A tree of hashes over all pages**, to detect an old page put back. Rejected for now: a write to the root on every commit, for an attack that needs write access to the device.
- **The same key for the file and for sync.** Rejected: the file key would then leave the device in grants, and rotating the sync key would mean encrypting the whole file again.

### Algorithms

- **AES-256-GCM.** Fast with hardware support, slow and harder to make constant-time in WebAssembly, and its 12-byte nonce is too short to pick at random for the number of pages and messages a database sees over years. Rejected for suite 1; a later suite may add it, for example for regulated users.
- **X25519 and Ed25519 alone.** Smaller and older, but key exchange would not resist "harvest now, decrypt later", and signatures would rest on curves alone. Rejected.
- **ML-KEM and ML-DSA alone.** Rejected while their implementations are young and unaudited: a hybrid keeps the classical half as a floor.
- **Our own way of combining X25519 and ML-KEM.** Rejected: X-Wing is published, analysed and has test vectors.
- **Hybrid key exchange now, Ed25519 alone until later.** Smaller batches. Rejected: signed history is kept for years, and changing signatures later means signing it all again.
- **NIST P-256 or P-384 instead of the 25519 curves.** Covered by the same hybrids, harder to implement safely, and no better audited Rust crates for WebAssembly.

### Keys and devices

- **A 16-byte root (12 words).** Shorter to write down, and enough today. Rejected as the default, for less margin on keys meant to last for years; offered as an option (section 9).
- **Every device keeps the identity's private keys.** Any device could then add others, and the words could be shown again later. Rejected as the default: a stolen device would carry the identity, and removing it would protect nothing.
- **Derive the database key from the root**, with no grants. Simpler, but the key could never be rotated without a new identity, and a removed device would keep reading. Rejected.
- **Group key agreement with forward secrecy** (for example MLS). Protects past and future messages after a key leaks, but needs a strict order of key changes, which conflicts with devices writing offline, and has no audited implementation for our targets. Rejected for phase 2 and 4; a later suite or decision may revisit it.

## Amendments

### 2026-12-10: no paid outside review planned for now

Section 7 said an independent review of the encryption layer before 1.0 was planned, as a cost the maintainers would decide on. They decided: no paid outside review is planned for now. The specs, their test vectors and the code are public, so anyone may review them, and the vectors were checked by a second implementation built on other libraries ([encryption.md section 14](../spec/encryption.md#14-test-vectors)). This may change before 1.0; if it does, a later amendment says so. The rest of the decision stands.

### 2026-12-10: the crates for signatures, grants, passphrases and words

Section 7 left the ML-DSA-65 crate to the code that builds signatures, and listed `ed25519-dalek` 2.x. The cryptography crate (`crates/cairndb-crypto`) now uses:

- **ML-DSA-65: RustCrypto `ml-dsa`.** It is pure Rust and builds for WebAssembly with no special flags; it is the same generation of RustCrypto crates as the ML-KEM inside `hpke` and the symmetric crates already used (one `sha3`, one `digest`); it makes keys from the 32-byte seed ξ, so the identity's keys come from the recovery root; and it gives FIPS 204's internal signing function, to which CairnDB hands fresh randomness, so signing is hedged. It passes samples of NIST's ACVP tests for key generation, signing and verification, and the spec's vectors, which a second implementation checked.
- **Ed25519: `ed25519-dalek` 3.0.** Section 7's rule is that versions before 2.0 are not used (RUSTSEC-2022-0093); 3.0 keeps 2.x's strict verification and shares `curve25519-dalek` 5 with the X25519 inside X-Wing, where 2.x would bring a second copy of the curve and of SHA-2. The crate also checks itself that the public key and `R` are canonical encodings, as [encryption.md section 7](../spec/encryption.md#7-signatures) asks.
- **X-Wing:** the X-Wing inside `hpke` (the `x-wing` crate) gives draft -11's test vectors byte for byte. Its ML-KEM-768 is checked against `libcrux-ml-kem` in the tests.
- **Recovery words:** the BIP-39 English list as a data file in the crate, checked by a test against the SHA-256 of `bip-0039/english.txt` in the BIP's repository, rather than a crate: the encoding is a few lines, and the `bip39` crate also brings its own hashing for BIP-39's PBKDF2 step, which CairnDB does not use.
- **Passphrases:** `argon2` (RustCrypto) and `unicode-normalization` for the NFC the spec asks for.
- **Constant-time comparison** of key check values: `subtle`.

Audit status, as found on 2026-12-10: none of `ml-dsa`, `hpke`, `x-wing`, `argon2`, `unicode-normalization` or `subtle` has an independent audit we found; the `curve25519-dalek` audit of section 7 covered an earlier version than 5.1, and `ed25519-dalek` 3.0 has none of its own. The hybrids of section 3 still keep a classical half beside each post-quantum one.

The rest of the decision stands.

### 2026-12-10: encryption at rest on the web

Decision 2.1 put the encrypting layer over the platform's VFS, on native platforms and the web. How it reaches the web:

- **One layer, in the facade.** The encrypting layer and the key file handling stay the facade's `encryption` module (cargo feature `encryption`), built for native targets and for WebAssembly alike; the core stays free of cryptography. A separate add-on crate would hold the same code behind one more boundary, for no user of it but the facade.
- **The base VFS** is SQLite's default when the layer is first used: in a browser the OPFS pool of sync access handles the package already uses, in Node the package's `node:fs` file system. The pool needs no asynchronous call once installed, which a SQLite VFS cannot make, and one Worker at a time holds a database's files, so the files lock is held in that Worker. The pool has no rename: it renames by copying into a file that gets its name only when whole ([encryption.md section 5.8](../spec/encryption.md#58-turning-encryption-on-or-off-and-changing-the-file-key)).
- **Challenge slots are answered before the open.** A passkey or a browser key answers asynchronously, often after a prompt, and only on the page's thread, while SQLite opens synchronously in the Worker. The Worker reads the challenges, the page answers them with the app's function, and the Worker opens with the answers; a new database's file id and slot id are fixed first so its challenge can be answered.
- **Two prebuilt builds** (section 5 of [ARCHITECTURE.md](../ARCHITECTURE.md#5-add-ons-switch-on-the-same-way-everywhere)): the default build holds no cryptography; the encryption build adds the layer, the key file and its three kinds of slot. An app opts in by importing `cairndb/encryption`, whose `encryption` function makes the `encryption` option of `createDatabase`; only then is the encryption build's address in the app, and only then is it downloaded. Without the import, `encryption` fails with `invalidValue` and names it. Measured on 2026-12-10 (`wasm` profile): the default build is 2,165,026 bytes (823,602 gzipped), the encryption build 2,416,561 bytes (934,126 gzipped), about 110 KB more gzipped. Passphrase slots (Argon2id and Unicode normalisation) stay in the encryption build rather than a third build: an app that encrypts already opted into the larger download, and a third build doubles the builds to make and test for every later add-on.

The rest of the decision stands.

### 2026-12-18: sync joins the encryption build

The two prebuilt builds of the 2026-12-10 amendment stay two. Sync needs the same cryptography as encryption at rest (seals, signatures, the random source), so it goes into the encryption build rather than a third build: the build holds the facade's `sync` module and its state machine besides the encrypting layer. An app opts into it by importing `cairndb/encryption` or `cairndb/sync`; either import puts the build's address in the app, and an app with neither still downloads the default build only. Measured on 2026-12-18 (`wasm` profile): the default build is 2,264,764 bytes (852,888 gzipped), the encryption build 3,878,426 bytes (1,358,870 gzipped), about 506 KB more gzipped. An app that encrypts but never syncs downloads the sync code too; a third build would double the builds to make and test, as that amendment said. In the build, the device keys' seeds are kept in the write-number record outside the database file ([storage.md section 15.1](../spec/storage.md#151-tables-for-sync-and-encryption-phase-2)), each value marked plain or sealed: in a browser sealed under a key the Worker derives from a non-extractable WebCrypto key and hands to WebAssembly as a handle; in Node plain unless the app gives a key.

The rest of the decision stands.

### 2026-12-18: the record outside the file, claimed at sealing

Decision 1.2 records the batch number used last with the write number in the record kept outside the file. It stands, made exact. A first version of this amendment dropped that record, on the grounds that sealing a batch moves the device's write number, so the write-number record alone finds a copied or restored file ([storage.md section 4.5](../spec/storage.md#45-a-copied-or-restored-database)). Sealing does not move the write number: two copies on one machine that share the record and both open before either writes, and a backup taken after writes but before they were sealed, both find the record as they expect, and would seal the same writes under the same id and number. A second version kept the batch number beside the write number, checked together at each claim; but a write checked only the write number, so a copy that wrote after the other claimed was found only at its own next claim, with its writes already under the shared id. So the record holds one value per id, the write number plus the batches claimed, moved by one compare-and-set for each write and each claim: the file that falls behind is found at its first step that differs, and a restored file when it opens. The writes it held under the id before then are the other holder's to send; it never seals or moves them, and what its later writes saw of them is capped at what it knows was sealed, so no device waits for writes a restored file alone holds ([storage.md sections 4.5 and 15.1](../spec/storage.md#151-tables-for-sync-and-encryption-phase-2)). A claim is kept in the file, marked pending, before the record moves, so a process that stops between the two resumes. When the claim fails, the core moves to a new device id at once and the device makes new keys ([sync.md section 7.9](../spec/sync.md#79-a-copied-or-restored-database)). The report sequence is kept in the record too, so it still grows after a restore ([sync.md section 8.1](../spec/sync.md#81-reports)).

The rest of the decision stands.

### 2026-12-18: a database file that syncs is encrypted, or plain on purpose

Section 9 gave encryption on disk an automatic default: on when the database syncs. That was never built, and building it would need a key that CairnDB makes and keeps itself, which Node has nowhere safe to keep, and a copy of the file when sync starts. The default is now: off for a database that never syncs; a database file that syncs must be encrypted, and syncing a plain one (starting, joining or resuming) fails with `invalidValue` unless the app chose off. The app gives the key or the secret, as for any encrypted database; CairnDB does not make one up. A database in memory is never on disk, and syncs either way. [encryption.md section 11](../spec/encryption.md#11-options) says how each binding spells off and when it checks. The rest of the decision stands.

### 2026-12-22: CairnDB does not keep the recovery root yet

Section 9 lists "Devices keep the recovery root" as an option, and decision 4.1 refers to it. It is not offered yet: CairnDB never stores the root, and an app that wants it again later keeps it itself ([encryption.md section 13](../spec/encryption.md#13-left-to-other-specs)). Keeping it would make a stolen device carry the identity, and no app needs it for the alpha; adding the option later changes nothing for apps that do not turn it on. The rest of the decision stands.

### 2026-12-23: batches and snapshots are compressed before they are sealed

- **Status of this amendment:** accepted 2026-12-23. It adds a step before the padding of 1.4, and changes what the signature of 1.2 covers. The rest of this decision stands. Nothing was released before it, so the formats change in place, with no new suite.

**Why.** The canonical encodings repeat ids, field names and version vectors in every transaction, and people's text compresses well. In large transfers real text takes about a third to a half fewer bytes; a single small edit takes the same, since padding fills it up. Once an object is sealed, nothing can make it smaller.

**What.** The content of a batch, and of a snapshot, is compressed with LZ4 when that makes the padded size smaller ([encryption.md section 4.6](../spec/encryption.md#46-compression)). A number inside what is signed says which form it is; an unknown one means that the app needs an update. Attachments are not compressed: their size is in their metadata, and most files are compressed already.

**The signature covers the bytes that travel.** Before, it covered the digests of the transactions, so a device would have had to decompress a batch to check who made it. Now it covers the digest of the payload, compressed or not, and the length of the content. So nothing is decompressed before a device of the list signed for it: not for the relay, and not for someone who only holds an epoch's key. The payload is still plaintext, so a batch sealed again under a later suite keeps its signature, as 1.2 asks. The price is that a batch cannot be built again from the log: a device that passes batches on keeps the bytes it received.

**LZ4, with the crate `lz4_flex`** (MIT, pinned to an exact version, without its default features). Its compressor and decoder are built in the variant without `unsafe` code. The block format has no tables to read and no length of its own to trust, so the decoder is a few hundred lines, and its output is bounded by the buffer it is given. It adds a few kilobytes to the WebAssembly file.

**What sizes show.** Compression makes a size depend a little on content. [threat-model.md section 5.15](../spec/threat-model.md#515-what-compression-shows) says who could use that, and how. For a database of one person's devices it takes an app that keeps writing the same secret beside text from others, and a relay that works with whoever writes that text. So compression is on by default, and the option `compressBeforeEncryption` turns it off for such an app.

**Considered and not chosen.**

- Off by default. Every app would pay twice the bytes for an attack that few can meet, and the apps that can meet it have to know about it either way.
- Compressing each transaction, or each record, by itself. It would close the attack across records, but most of the gain is in what transactions repeat among themselves.
- Deflate. It saves more (an import of our generated test records: 0.8 to 1.0 MB, against 1.2 MB), but compressing and decompressing take three times as much code in the WebAssembly file, and its decoder builds tables from the input.
- Keeping the signature over the transactions' digests, and checking it after decompressing. A stranger's bytes would then reach the decoder.
- Compressing the WebSocket messages. They are encrypted, so nothing is left to compress.

### 2026-12-28: a device makes its own lost batches again

- **Status of this amendment:** accepted 2026-12-28. It adds one exception to 1.2 and to "the signature covers the bytes that travel" above. No format changes.

**Why.** An operator can put back an older backup of the relay's store. The relay then lacks batches that it had acknowledged, and devices no longer have their sealed bytes. Without them the relay takes nothing more from their device, for good.

**What.** The device that made a batch packs its transactions from the log again. If the signed message has exactly the hash that it kept, it signs the message again and seals it under the current epoch ([sync.md section 7.5](../spec/sync.md#75-sending), "Made again"). If not, as with another version of the compressor, the batch stays away. So a device never signs a second message under a number that its file holds. This holds for each device file, not for a copied machine: two copies share the keys and do not know of each other, and after the loss both can use the same number. That is found when one meets the other's batch, and leads to new keys, as in 1.2. A removed device has no key of the current epoch, so it gains nothing. Whoever gets only the current epoch's key later can read the batches sealed again, though they were first sealed under older ones.

**Considered:** keeping every batch's sealed bytes, which about doubles the storage; and keeping every batch's signature, about 3.4 KB each, with which a device could also bring back other devices' batches. The second needs a new stored format and may come later.
