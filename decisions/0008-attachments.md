# 0008. Attachments: files belong to records, in an optional add-on

- **Status:** accepted
- **Date:** 2026-12-09
- **Decided by:** maintainers

## Context

Apps need to keep files with their data: photos, receipts, documents. [ADR 0001](0001-scope.md) lists "files" as an optional add-on, and [ADR 0002](0002-repository-layout.md) names a `File` entity. The draft data model gave fields a `fileRef` type, a reference holding a file's id, size, media type and hash.

Three things were open:

- **The name** developers see.
- **Where a file belongs:** in a field of the record, or beside the record.
- **Where the content is kept.** Different apps want file content on the device only, on the relay, or in storage they already run.

## Decision

**1. The name is attachment.** The entity is `Attachment`, the add-on is the attachments add-on (Rust feature `attachments`, JavaScript subpath `cairndb/attachments`), and the commit area is `attachments`. This replaces "files" in [ADR 0001](0001-scope.md) and the `File` entity in [ADR 0002](0002-repository-layout.md).

**2. An attachment belongs to a record, not to a field.**

- A record has zero or more attachments, each with an id unique in the record, a media type, a size and a content hash.
- The app adds, reads and removes them through the record (for example `record.putAttachment(...)`, `record.getAttachment(id)`).
- There is no field type for files. `fileRef` is removed from the data model and the query format.
- A collection turns attachments on in its schema. Without the add-on, a schema that turns them on is refused.

**3. Attachments are an optional add-on, and where the content is kept is pluggable.** The add-on defines an interface for an attachment store; CairnDB ships stores for the device and for the relay, and an app can provide its own.

**4. Left to phase 2,** with sync and encryption: how attachment changes merge, how content is encrypted, chunked, synced and downloaded, size limits, and the store interface itself.

## Consequences

- The core data model and query format no longer deal with files, so phase 1 has nothing to build for attachments.
- Apps that do not use attachments do not carry their code.
- Attachments are not queried by field. Whether a record has attachments, or which, may be added to queries later.
- Merging attachments needs its own rules in the spec, because they are not fields with a merge rule.

## Options considered

- **A `fileRef` field type.** Files could be queried and merged like other fields, but every app pays for it in the core, and a record with many files needs a field per file or an array of references.
- **The name "file".** Plain, but collides with files on disk in documentation and APIs. "Attachment" says that it belongs to a record.
- **One fixed store** (the relay only). Simpler, but apps that must keep files in their own storage could not use the add-on.

## Amendments

### 2026-12-18: what decision 4 left to phase 2

- **Status of this amendment:** accepted 2026-12-18. It also changes decision 3 (CairnDB's device store is fixed: content is kept in the database file; the remote store is the pluggable part) and the relay's `DELETE` rule. The rest of this decision stands.

Decision 4 left the merging, encryption, sync, limits and store interface of attachments to phase 2. They are now specified: [data-model.md section 4.1](../spec/data-model.md#41-attachments), [merge-rules.md section 5.7](../spec/merge-rules.md#57-attachments), [storage.md section 15.2](../spec/storage.md#152-attachments-phase-2), [sync.md section 7.10](../spec/sync.md#710-attachment-content) and [encryption.md section 10](../spec/encryption.md#10-attachments). The choices:

1. **Each attachment id of a record merges as a field does**, under a rule of the collection's, `keepBoth` (the default) or `lastWins`, recorded with each put and removal. Concurrent changes to one id give a conflict that the app reads and resolves as a field's; changes to different ids never compete. Two puts of the same file (same media type, size and hash) are equal, so the same photo added on two devices gives no conflict. A put or removal is an edit of the record, and a new life starts with no attachments. No new merge machinery: the field rules, applied per id.
2. **Puts and removals are part of the write, in the log.** A write that has them gets an eighth part in its canonical encoding, and writes without them keep their encoding and digest. The core keeps and merges them whether or not the add-on is used; the add-on handles content and the API.
3. **Content is encrypted once, as a stream with its own key** (encryption.md section 10), and that stream is what the device keeps and what it uploads. The key travels inside the sealed batch with the metadata. The device keeps content in the database file, in parts, not in files beside it: one file to open, copy, encrypt at rest and delete, with no file-system interface to add on any platform.
4. **Content uploads beside batches, never ahead of them.** Records sync at once; a large file does not hold back the writes after it. A device that takes in an attachment before its content arrives sees it as missing and tries again.
5. **Downloads happen when the app reads content**, unless the app chooses to download all, or all up to a size. A download is held whole and checked against its address before any of it is read, and its content against the hash in the record; the metadata gives the stream's length, which must be one the size allows, so neither a store nor a writer can make a device keep more than the attachment needs. A mismatch at the address is the store's fault and is tried again; content that does not fit its record at the right address was made so by its writer, and is refused for good.
6. **The remote store is pluggable and small**: `put(key, stream)`, `get(key, offset)` and `delete(key)`, by address. The default is where the database syncs (the relay's blob endpoints or the developer's storage); an app may give its own store, or keep content on each device only. Every device of a database uses the same one.
7. **Content is deleted when no record can show it again**: on the device, once it is out of use and the remote store holds it (or nothing else can bring it back); on the remote store, once it is out of use and every write of the record that names it (not only the writes that name it) is in a stable batch. The relay now lets any current device ask to delete attachment content, and deletes it only after a grace period (30 days by default, at least 7), unless the asking device is removed first or a current device uploads it again; snapshot content keeps its own rule.
8. **The API**, named as in the spec (decision 2's `getAttachment` was an example): `prepareAttachment`, `discardAttachment`, `putAttachment`, `removeAttachment`, `attachments`, `readAttachment`, `releaseAttachment`, `resolveAttachment`. Content is prepared outside the app's transaction, with its size given first; the put inside it names the prepared content.
9. **Limits:** per collection, a largest size (64 MiB by default, at most 4 GiB); an attachment id of 1 to 255 bytes; a media type of 3 to 255 printable characters. The metadata counts toward the 4 MiB transaction limit, the content does not.

6. **Downloads from the storage have places of their own**, a quarter of the memory for transfers, and after one that got no answer all are refused for 10 seconds. A slow or silent storage so holds up no upload, no snapshot and no content the relay still has.
7. **One rare case leaves an unused object:** the storage carries out a request to store it only after the relay gave the move up and deleted the object. No content is lost by it, and finding such objects would need a listing of the bucket, so the relay does not look for them.

Considered and not chosen: a prefix for the objects' names (changing it after content moved would lose track of it; a bucket of its own does the same); deleting attachment content at the relay as soon as a current device asks (simpler, but a thief or a device about to be removed could destroy every attachment before its removal lands, with no signed trace); uploading content before the batch that names it (simpler for receivers, but one large file would hold back every later write of its device); content in files beside the database (better for very large files, but a second place to keep consistent, copy, encrypt and delete, and a new file interface on the web); a fixed `lastWins` rule (no conflicts to show, but a photo replaced on two devices would silently lose one); deleting remote content by its uploader only (an uploader that is gone would leave content for ever).

The rest of the decision stands.

### 2026-12-18: the add-on is a module of the facade

- **Status of this amendment:** accepted 2026-12-18. It changes where the add-on's code lives, not what it does.

The attachments add-on is the facade's `attachments` module, behind its `attachments` feature, as encryption at rest is ([ADR 0011](0011-encryption.md)), not a crate of its own. It needs only the core's device store and the cryptography crate's stream cipher; a crate of its own would hold the same code behind one more boundary, and the facade, which apps depend on, would re-export it whole. The core keeps the device store and what is in use, never decrypting content; the module seals and opens it, and its calls take and give only what the app may see.

### 2026-12-19: attachment transfers in the sync host

Attachment content moves between devices through the relay's blob requests, which the sync host sends through its `Transport`. The rules of those transfers (`HEAD` before an upload, a blob of other bytes deleted once and sent again, what each relay error means, when a transfer waits `retryLater`, one part of at most 1 MiB per request) are in the host's `attachments` module, not in the sync crate's state machine. Every step reads or writes the device store, which only the host reaches, and none changes the protocol's state: batches never wait for transfers, nor transfers for batches. The machine still owns the session whose token the requests carry. Moving them into the machine would need new actions for each step, for no change in behaviour. A later change may do so if a binding needs them without the facade. The app's own remote store (decision 3, amended) is not built yet: until it is, the relay is the only remote store, and these rules are written for its blob requests.

- **Status of this amendment:** accepted 2026-12-19. It changes where the transfer rules live, not what they do.

### 2026-12-27: a relay may keep content in object storage

- **Status of this amendment:** accepted 2026-12-27. It adds a setting of the relay's program; devices, the protocol and the remote store of decision 6 stay as they are.

A relay's operator can have attachment content kept in an S3-compatible object storage instead of the relay's own disk ([sync.md section 10.1](../spec/sync.md#101-what-it-stores)). It is off by default. The choices:

1. **Devices go on using the relay's blob requests**, for uploads and downloads. So logins, the access hook, the address check, quotas, accounts and the grace period hold without a second set of rules, and no device needs a key or an address of the storage. The price is that the traffic passes the relay. Links with which a device reaches the storage directly could come later.
2. **An upload lands in the relay's store first.** The device has its answer once the relay has the bytes; a thread of the program then makes the object, asks the storage for its length, and names the object in the blob's row in one transaction. From then on the relay's copy is not used, and it leaves the store in small steps: a gigabyte in one transaction held every other request up for 1.7 seconds on a developer's PC. The storage can be down without an upload failing.
3. **Each move makes an object with a name of its own:** the sync id, the address and 8 random bytes. The name is in the store's list of objects to delete before the first byte is sent, leaves it in the transaction that makes the blob's row name it, and is listed again by a trigger when the row goes. So a crash leaves no object unknown, and a late deletion never meets a later upload of the same address, as it could if the address alone were the name.
4. **Attachment content only.** Snapshots and unfinished uploads stay in the store: they are few, or short-lived, and read as a whole.
5. **There is no way back** once content has moved, and a relay with moved content does not start without the settings, since it would report attachments that exist as failing.

Considered and not chosen: passing an upload straight on to the storage (it ties each upload to the storage being up, and the relay would answer for bytes it does not hold); moving snapshots too (two more rules, for content that is replaced and small beside attachments).
