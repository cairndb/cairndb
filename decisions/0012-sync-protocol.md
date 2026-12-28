# 0012. Sync protocol: sealed batches through a relay or the developer's own storage

- **Status:** accepted
- **Date:** 2026-12-10
- **Decided by:** maintainers

## Context

Phase 2 syncs a database between one person's devices through a relay that sees only sealed bytes, or through the developer's own server or storage ([ROADMAP.md](../ROADMAP.md)). [ADR 0011](0011-encryption.md) fixed what is sealed and signed: transactions travel in **batches**, numbered per device id without holes and chained by hash, sealed with the database key of an epoch and signed by the device; a signed **device list** says which devices may write and which epoch is current. This decision fixes how devices and the relay exchange those objects. The rules in detail, with message encodings and test vectors, are in [spec/sync.md](../spec/sync.md).

What the earlier decisions give:

- **The log is the source of truth.** Each transaction has a canonical encoding and a digest; a device takes in a transaction only without gaps and only when it holds everything the transaction saw; held-back transactions are dropped and fetched again later ([storage.md section 5.5](../spec/storage.md#55-taking-in-a-transaction-from-another-device)).
- **Each device numbers its writes without holes** and keeps the highest number outside the database file, so a copy takes a new device id ([storage.md section 4.5](../spec/storage.md#45-a-copied-or-restored-database)). Batch numbers are recorded the same way, claimed with a compare-and-set before each batch is sent, and the report sequence with them ([ADR 0011](0011-encryption.md) decision 1.2 and its amendment of 2026-12-18).
- **Nothing is removed from the log until the sync protocol says when it is safe** ([ADR 0009](0009-format-1-keeps-the-whole-log.md)).
- **CairnDB is a library.** It returns data and helpers; the app decides what to show and when. Trade-offs are options of the app, with defaults; only safety floors are fixed.
- **The relay is open-source software that anyone can run.** The project's own public relay serves demos only; real apps run the relay themselves or have someone run it for them.

ADR 0011 left four questions to this decision: how forked device lists merge (two devices removing each other included); how the identity resets the list after a theft; what happens when the relay lies about which batches it held at a removal; and how long a device waits to gather transactions into one signed batch.

## Decision

### 1. The relay stores and forwards; devices decide

The relay keeps, per database (named by its random sync id):

| The relay keeps | Why |
|---|---|
| The device list: every signed entry, readable | To let only current devices log in and upload |
| Grants to devices, each addressed to the device's fingerprint (the identity's grants are inside the entries, decision 5.2) | To hand each device its keys |
| Sealed batches, by device id and batch number, with their epoch and suite | To store them in order, refuse gaps and repeats, and serve them |
| The latest sealed **report** of each device (section 7) | So devices learn what the others hold |
| The current sealed **snapshot** and blobs (snapshot content, attachments) | So a joining device can catch up after old batches are gone |
| Per database: creation time, storage used | Quotas |

The relay reads only what ADR 0011 decision 1.3 lets it see. It never merges, never orders writes across devices and never decides which device list is right: every device checks every object itself, and computes the same state from the same objects. A relay that lies can withhold, delay or delete; it cannot forge, change or reorder without being noticed (threat model, section 5.2).

### 2. Transport

- **One message format, carried three ways.** Messages are deterministic CBOR arrays ([RFC 8949](https://www.rfc-editor.org/rfc/rfc8949) section 4.2.1, as the log uses), so one strict codec serves the relay, the developer's own server and, in phase 3, direct connections between devices.
- **WebSocket** (`wss://…/v1/sync`) is the normal way: requests, replies and pushes from the relay share one connection per relay.
- **Plain HTTPS requests** (`POST …/v1/sync`, one message per request) carry the same requests where a WebSocket is not possible, for example a server function that cannot hold connections. There are no pushes; the device asks for news on a timer.
- **HTTPS with ranges** carries large bodies: snapshot content and attachments, addressed by the SHA-256 of their ciphertext.
- The protocol version is in the path (`/v1/`). Suites are never negotiated (ADR 0011 decision 3).

### 3. Authentication

- **Device keys are per database.** A device makes a new key set for each database it syncs, so the relay cannot link two databases by a device's keys, as [ADR 0011](0011-encryption.md) decision 4.3 says. The relay can still link databases of one identity, whose keys are in each device list's first entry, and databases that share a connection.
- **Login** signs, with the device's hybrid signature, a fixed label, the relay's origin, a nonce from the relay, a nonce from the device, the device's fingerprint and the sync id it opens. The origin stops a hostile relay from replaying the answer to another relay. The relay checks that the key is a current device of the database. Since a device's keys belong to one database, a device logs in once per database; several logins can share one connection.
- **The identity logs in the same way**, signing with keys derived from the recovery words, to find its databases and to recover or reset (section 5.5).
- **Creating a database** needs no login: its first device list entry is signed by the identity. Who may create databases on a relay is the operator's choice (open, a token from the app's own server, or closed); the protocol carries an opaque admission value for it.

### 4. Learning what is new, and uploading

- **A device asks by batch vector.** For each device id, the device knows the highest batch number it holds without a gap. It sends that map, and the relay returns the batches above it, oldest first per device id, up to a byte budget the device sets. The relay sees batch numbers anyway (ADR 0011 decision 1.3); write numbers and version vectors stay inside the seal.
- **The relay pushes heads, not data.** When batches or entries arrive, it tells connected devices the new highest numbers; each device then fetches at its own pace. This is the back-pressure: the device asks for what it can take.
- **A batch is sealed once and always sent as the same bytes.** The device stores the sealed object until the relay acknowledges it, and a resend after a lost reply is then recognised as the same. The relay keeps the first bytes stored for a device id and number and refuses others with `conflict`; it refuses a number that leaves a gap.
- **Order of upload:** device list entries and grants first, then batches, each device id in order. A device passes on, whole, batches of other devices that it holds and the relay lacks (after a relay loses data, or in phase 3), so every batch that a transaction depends on reaches the relay before or with it.
- **Taking in** is per transaction across all fetched batches: a transaction whose dependencies are in another device's batch waits until that batch's earlier transactions are in, then goes in, so batches that depend on each other never block. The batch vector advances only when a whole batch is in.

### 5. The device list

**5.1 A set of signed entries, not a single chain.** Entries name the entries their signer held (their parents) by hash, and carry a number one higher than their highest parent's. Devices offline at the same time can add entries from the same parents, so the list forks. There is no merge entry: the state is a function of the set of entries a device holds, computed in the same way by every device and by the relay. Entries are added, never removed.

**5.2 Kinds.** `create` (identity: the suite, the identity's public keys, the first device and the device ids its log already uses, epoch 1), `addDevice` (a device added later has one device id, derived from its keys, so no device can claim another's id), `removeDevice` (with the cut-off for each of its device ids and a new epoch), `rotate`, `reset` (identity only), and numbers kept for a suite change and phase 4 kinds. Every entry that starts an epoch carries that epoch's key granted to the identity, and is refused without it, so the recovery words always reach every epoch's key ([ADR 0011](0011-encryption.md) decision 4.2). Grants to devices travel beside the entry and are not part of its authorisation: a device that withholds them cannot block an entry, and a current device that still lacks the current key rotates. A device that meets a kind it does not know stops syncing that database and reports `unsupportedVersion`.

**5.3 Authority is judged at creation.** An entry counts only if its signer was the identity or a device that was current in the state of the entry's own ancestors. A device and the relay refuse an entry that fails this, and anything built on it.

**5.4 Concurrent entries.** Five rules make the result the same in every order, without a tie-break that an attacker could influence by choosing an entry's bytes:

1. **Removals add up.** A device is removed if any counted removal names it. Two devices that remove each other at the same time are both removed. A tie-break that kept one of them would let whoever wins it, possibly a thief, keep their device; removing both costs the person a reset with the words, and the thief keeps nothing.
2. **What a removed device did unseen is void.** An entry of a removed device, other than a removal, that none of its removals saw has no effect. A device that a removed device added in such an entry is removed too, and so on down the line, unless a device that stands added it as well. Devices it added in entries that its removal saw stay, and are returned to the app (ADR 0011 decision 5.2).
3. **Only trusted removals set cut-offs, and the lowest counts.** A removal signed by a device that is itself removed, and that none of its own removals saw, still removes, but its cut-offs are ignored: a removed device cannot get more of its late work, or anyone's, accepted. Among trusted removals, the lowest cut-off counts, so a cut-off only shrinks as entries arrive. When removals disagree in this way, or name two different batches under one number, CairnDB advises a reset.
4. **A reset restates the list.** It wins over everything it did not see from devices it does not keep: those entries are void, removals included. The removals it saw count only through it: it keeps the devices it names, even ones removed before, removes every other device it knows, and sets their cut-offs.
5. **An epoch must have seen every removal.** The current epoch is the highest-numbered rotation (by `create`, `rotate`, `removeDevice` or `reset`) that has every removal of the list among its ancestors; between several with the same number, the one with the lowest hash. If no rotation at the highest number qualifies, the database **needs a rotation**: no device seals a new batch until a current device has added one, which it does on its own. Batches sealed under a rotation that lost are still read: every device holds its key, and the key commitment tells which key of an epoch number opens a batch.

**5.5 Identity reset after theft.** With the recovery words, the person signs a `reset` that names the devices to keep (possibly none but a new one, possibly devices a thief removed), the cut-off of every other device, and a new epoch granted to the kept devices and the identity. It is the remedy whenever devices cannot settle the list among themselves: after mutual removals, after a thief removed the person's devices (their writes come back with them), or when a removed device keeps disrupting the list through a relay or storage that does not refuse it. Snapshots signed by devices the reset does not keep stop counting (section 7), so a thief's snapshot cannot keep the person's writes set aside either.

**5.6 Forks shown by a lying relay** are found by comparing: every device's report (section 7) names the heads of the list it holds. A device that sees a head it does not hold asks the relay for it; if the relay cannot produce it, the device reports `forkSuspected` to the app. Withholding everything, reports included, stays possible and stays a stated limit.

**5.7 Joining and pairing.** A device joins a database that already syncs only with an empty local database. Writes it made before joining saw none of the synced writes, and once other devices have compacted (section 7) they could no longer be merged as they would have been. An app that wants to keep such data reads it and writes it again after joining. A device joins by pairing with a current device or by recovery with the words, catches up, and only then opens the database for writing.

As [ADR 0011](0011-encryption.md) decision 4.5 says, the current device makes the code, because a new device's public keys (about 3.2 KB) do not fit in a QR code. The code holds a secret and the database's facts; the new device sends its keys back through a short-lived mailbox on the relay, under a mailbox id and a MAC key that only holders of the code can compute. A code short enough to type (60 bits) is too weak for a MAC against a relay that tries every value, so for a typed code both sides commit to their facts before revealing them, and the person compares a six-digit code shown on both devices.

### 6. Removal and the relay

- **The cut-off is what the removing device holds.** Before removing a device, a device fetches every batch of the removed device's ids that the relay offers, then names, per id, the last batch it holds, by number and hash. A relay that under-reports only makes more of the removed device's late work set aside; one that claims batches it cannot produce is waited for and then ignored. Neither changes what is accepted, which is pinned by hash.
- **After it stores the removal,** the relay refuses the removed device's logins and its batches above the cut-off. It keeps those it holds for a while, since a reset may restate the cut-off.
- **A race window at the relay.** The relay refuses entries from devices it has removed, so that a removed device gets nothing more in. But a removal that the removed device signed before it learned of its own removal, arriving within a short window (10 minutes by default), is still accepted, so that two devices removing each other are both removed whichever reached the relay first.
- **Two removals that name different cut-offs** for one device id are both kept; the lower one counts (rule 3 of 5.4). If they name different batches under one number, the removed device signed two histories; devices keep the pair as proof, accept only what both chains share, and report `equivocation`.
- **Batches above the cut-off,** taken in before the removal arrived, are quarantined with every transaction that depends on them, as ADR 0011 decision 5.2 says.

### 7. Reports, stability and compaction

- **Each device publishes a report**: a small object, signed by the device and sealed under the current epoch, holding the batch vector it holds, the batches it has sealed, its device list heads, its schema version, its quarantine counts, the device ids it has refused and the epoch keys it lacks (so others can grant them). It writes one after it has flushed its own transactions and taken in new batches, at most once per report interval. (2026-12-22: the interval is an hour by default, was a minute, since each report costs every other device about 4 KB; one that another device waits for goes after a minute: [sync.md section 8.1](../spec/sync.md#81-reports), "When".) The relay keeps the latest per device.
- **A batch is stable** when every current device has a report saying it holds it in which everything that device had sealed when it reported is, by the other devices' reports, held by every current device; and, for removed devices, everything up to their cut-offs is held by all. A device counts only reports whose device list heads it holds. Every transaction still to arrive from a current device then saw the stable batch. This is the causal stability that ADR 0009 decision 3 asks for.
- **Removing log entries** is allowed only for entries replaced by stable writes; storage.md defines exactly which, with whole lives and folded counters, with the code that builds it. (2026-12-17: [storage.md section 5.8](../spec/storage.md#58-compaction) defines the first part, replaced updates; whole lives and folded counters come later.) A current device that never reports stops compaction; CairnDB returns which device blocks it and since when, and the app decides whether to offer removing it.
- **Snapshots, and compaction only behind one.** A device uploads a sealed, signed snapshot of its compacted log at a frontier of stable batches that also reaches each current device's last settled report (so every later write saw it), with a compare-and-set on the previous snapshot, and compacts only up to the frontier of a snapshot that counts. Every device, compacting or not, then refuses as **late** a transaction that did not see the frontier of a snapshot that counts; only writes of devices that were removed and brought back, or a snapshot published too early, can be late. So devices that compact and devices that do not keep the same records. A device joining later starts from the snapshot. The relay deletes batches that the current snapshot covers only after a grace period, and answers `snapshotRequired` to a device that asks for a deleted batch.
- **A snapshot counts only while its signer is current** in the checking device's own state of the list. The heads the signer names decide nothing. So a removed device, or a thief who kept its keys, cannot make a snapshot that sets others' writes aside. A removal or a reset that takes the signer away also takes away its snapshot's effect. The writes it alone set aside as late come back. A device that compacted behind such a snapshot publishes one of its own, at its own compacted frontier or a stable frontier it holds that covers it (never taking a number from the removed signer's snapshot that is not stable by its own reports), so what it removed stays behind a snapshot that counts; it takes back the late writes only then.
- **Other uses of reports:** a device that sees its own device id among another device's refused ids makes new keys and adds itself (as storage.md section 5.5 says; a detected copy does the same, so two copies never share keys), and the app gets each device's last report time and schema version as data.

### 8. The developer's own server or storage

- **Own server:** it runs the open-source relay, embeds it, or speaks the same protocol.
- **Own storage:** the app gives CairnDB an object store with four operations: put bytes at a key, get, list keys after a key, and delete. The keys follow a fixed layout (sync id, kind, device id, batch number in fixed-width hexadecimal, hash of the object), so listing gives order, and a key never names two different objects, so nothing can be overwritten or squatted. The store also reports when each object was written, for the time limits. Devices check everything as with a relay. What the storage cannot do, the documentation says: it refuses no one (so a removed device that still has the app's storage credentials can write entries until the app takes them away, or until a reset), it pushes nothing (devices ask on a timer or when the app says so), and it keeps no quota.

### 9. Sync status for the app

CairnDB returns status as data and events, never as screens: the connection state, transactions waiting to go up, batches known but not yet taken in, transactions waiting for others, the last successful exchange, the last error with its retry time, and every device with its fingerprint, device ids, who added it, whether it is current or removed, when it last reported and whether it holds back compaction. Notices (`equivocation`, `forkSuspected`, `relayFault`, `invalidEntry`, `quarantined`, `deviceRemoved`, `reinstated`, `needsReset`, `resetAdvised`, `batchConflict`, `unsupportedVersion`) come with the data the app needs to explain them.

### 10. Options for the app

| Option | Choices | Default | What it trades |
|---|---|---|---|
| Sync for a database | on or off; start, pause, stop at any time | off until the app turns it on | Off keeps everything local |
| Sync per collection | a local-only collection never syncs ([data-model.md section 3.1](../spec/data-model.md#31-local-only-collections)) | synced | Local-only data is not on other devices |
| Where | a relay address, or an object store the app gives | none: the app must give one | A relay pushes news and refuses removed devices; a plain store does neither |
| When | live (connected, with pushes), on a timer, or only when the app asks | live | Live costs a connection and battery; manual leaves data waiting |
| Timer for a store or HTTPS mode | any interval | 30 seconds | Shorter shows news sooner and costs more requests |
| Batching window | milliseconds to gather transactions into one signed batch; the first after a quiet window goes at once | 2,000 ms | Each batch carries about 3.4 KB of signatures, kept for good; a longer window saves bytes and delays others |
| Largest batch | bytes of transactions per batch | 1 MiB | Larger batches save signatures and cost more to resend |
| Memory for catch-up | bytes of fetched batches kept while waiting | 64 MiB | More memory, fewer fetches again |
| Report interval | minimum time between reports | 60 seconds | Shorter makes compaction and status fresher |
| Compaction | on or off | on | Off keeps the whole log and history on every device and the relay |
| Share one connection per relay | yes, or one per database | yes | One per database stops the relay linking databases by connection, at the cost of more connections |

Not options: sealing and signing (ADR 0011); every check on receipt; the order and no-gap rules; the device list rules of section 5; a batch sent as the same bytes; the relay's refusals.

### 11. The four questions of ADR 0011

| Question | Answer |
|---|---|
| Merging forked device lists, two devices removing each other | Section 5.4: one deterministic state from the set of entries; mutual removals remove both, and a reset is advised |
| Identity reset after theft | Section 5.5: a `reset` entry, signed with the recovery words, that restates the list and can bring back devices a thief removed |
| A relay lying about the batches it held at a removal | Section 6: the cut-off is what the removing device holds, pinned by hash; lies change only how much late work is set aside, and a removed device cannot raise it |
| The signature batching window | Section 10: an option, 2,000 ms by default, first transaction at once. (2026-12-22: 10,000 ms, a second option, after 5 batches in a row, and nothing is sealed before it can be sent, since each batch keeps about 3.4 KB of signatures for good: [sync.md section 7.5](../spec/sync.md#75-sending).) |

## Consequences

- The relay is small: it checks logins, device list entries, numbers and sizes, and stores and serves bytes. It needs the hybrid signature check (for logins and entries) but no content key.
- Every check that matters is on the devices, so the developer's own storage works with the same safety for content; it loses only refusals, pushes and quotas, which the documentation states.
- Moving a database to another relay or store needs no re-numbering: a device uploads what it holds, with the same bytes.
- A thief with an unlocked device can remove the person's devices and set their writes aside until the person resets with the words; the reset brings them back and removes the thief's devices, and nothing the thief does afterwards counts: no device, removal or snapshot of its own survives the reset. With an honest relay, a thief cannot win a removal race outright either: both sides are removed. The documentation explains when an app should prompt for the words, from the `needsReset`, `resetAdvised` and `deviceRemoved` notices.
- A device joins only with an empty database (writes to local-only collections aside, which never leave it): data made on a device before it is linked is not merged automatically. The app can copy it in after joining.
- Compaction is now possible, at the cost of every device sending reports, and of snapshots that are as large as the compacted log.
- The relay can link the databases of one identity, and those that share a connection. The threat model says so.
- Storage, encryption, data model and threat model carry the additions sync needs; [spec/sync.md section 17](../spec/sync.md#17-where-the-other-specs-cover-sync) says where.

## Options considered

- **A sequence number given by the relay to every stored batch,** with one cursor per database. Simpler to ask "what is new", but it needs a server to hand out numbers, so a plain object store cannot do it, and moving to another relay would reset every cursor. Rejected for the batch vector, whose numbers the relay sees anyway.
- **Version vectors of write numbers on the wire.** Rejected by ADR 0011: they show the relay how many writes each device makes.
- **A hand-made binary layout, Protocol Buffers or JSON** for messages. CBOR is already the log's encoding and has a deterministic form; one codec is enough.
- **Pushing whole batches to connected devices.** Faster for small batches, but a slow device would be sent more than it can take. Heads plus fetch keeps the device in control; a later version may push small batches inline.
- **Device list as one chain, with conflicting entries refused by the relay.** Simple while the relay is honest and online, but devices offline at the same time could not both add entries, and a relay could pick the winner. Rejected for the set of entries with deterministic rules.
- **Linear replay of entries in hash order,** where a removed device's later entries are skipped. Deterministic, but the outcome of a race depends on the entries' hashes, which an attacker can choose by trying; a thief could keep their device and remove the person's. Rejected.
- **Voiding both of two mutual removals,** so that both devices stay. A thief could then block every removal by racing it. Rejected.
- **Device keys shared by all databases on a device.** Fewer keys, but the relay could link every database of a device by its keys. Rejected.
- **Re-sealing waiting batches under a new epoch after a rotation.** It would shorten the time a removed device can read an offline device's writes, but a resend could then carry other bytes than a stored batch, and the relay could not tell a lost reply from a conflict. Rejected; the limit is stated in the threat model.
- **Reports sealed but not signed.** Only holders of an epoch key could make one, which saves 3.4 KB per report. But a removed device still holds old keys, and with the developer's storage it could forge other devices' reports and make devices compact too early. Rejected; reports are signed.
- **The highest cut-off counting** between two removals. It keeps more of the removed device's work, but a removed device could then sign a removal of itself naming later batches and get them accepted, and a cut-off that rises after others compacted breaks agreement. Rejected for the lowest.
- **A device id that a device chooses and binds later** (for a copy). Two branches of the list could then bind one id to two devices. Rejected: ids are derived from keys, and a copy makes new keys.
- **No snapshots: keep every batch on the relay.** Simpler, but the relay and every joining device would carry the whole history for ever, which ADR 0009 meant to end. Rejected.

## Amendments

### 2026-12-19: what a removed device's entries count for, and a device a later reset keeps

- **Status of this amendment:** accepted 2026-12-19. It changes rules 5.4.2, 5.4.3 and 5.4.4. The rest of this decision stands.

**Why.** A security review found cases where rules 5.4.2 to 5.4.4, as first written, harm an honest person. A device dropped by one reset and kept by a later one could never act again. A removed device could sign, on parents from before its removal, a removal of itself naming no batch, and set its whole history aside unflagged. It could add a helper device there, and the helper's removals were trusted. Fixes made one at a time added exceptions to the trust of removals, and each exception opened another case. [sync.md section 6.4](../spec/sync.md#64-the-state-of-a-set-of-entries) now gives one definition instead.

**Rule 5.4.4: a device that a later reset keeps acts again.** A reset that did not see an entry of a device it does not keep still voids that entry. But if a later reset that saw the first one keeps the device, an entry that saw the later reset, or that it saw, counts. A reset that drops the device again, and that the entry did not see, voids it again. A device known only through adds that a reset voids acts in nothing.

**Rules 5.4.2 and 5.4.3: an entry counts if it stands.**

- An entry of the identity stands.
- An entry of a device stands if an add of that device that stands, or a reset that keeps it, is among its ancestors, and every removal of the device saw the entry, or a removal of it that stands did.
- An entry that does not stand is void, except a removal. A removal still removes the device it names (removals add up), but it is untrusted.
- A device whose adds do not stand, and that no reset keeps, is removed. This replaces the chain of removals in 5.4.2: a device that a removed device added unseen is removed with it.
- A cut-off is the lowest number that any removal of the device names. Only resets and removals that stand say which batch that is. If none does at that number, the cut-off is `[0, null]`.
- An untrusted removal, or two hashes at one number, advises a reset, as before.

**What this gives.** However a removed device signs, it gets no batch accepted above what a removal of it names, until a reset (see the trade-off below). It makes no device current, unless a removal of it that stands saw the add: that removal's signer vouches for the device. A removal vouches only for entries of the device it removes. Two removed devices cannot vouch for each other. Every history the checker enumerates keeps these promises (`crates/cairndb-sync/src/device_list/exhaustive.rs`): up to 6 entries in each run, and up to 8 on demand, over the identity, two honest devices, a stolen device and two helpers it adds. That is not every history of that size. In it, the first three entries are fixed (the identity creates one honest device, which adds the stolen one and the other honest one); honest devices only remove and leave (they never add or rotate), on what they last knew or on everything, so the stale honest removal in the limits below never comes up; the stolen device and its helpers act only on one entry and its ancestors, and name only cut-offs 0 or 9; each number has one batch hash; resets name batch 3; and no helper is added on two forks. The property test and the vectors cover other shapes, without the checker's ground truth.

The state costs O(d n ⌈x / 64⌉) to compute, for n entries and d devices, where x is, for one device, the fewer of its entries and its removal points (or the entries that add it or resets that keep it). So each device removed or added at most 64 times adds O(n), and d such devices O(d n). Add O(r² n) for r resets, which only the identity signs. A relay computes the state again for each entry that drops the state it had moved on, such as a removal on a fork or an entry on parents far back, up to three times for one entry (before it, after it, and when asked). So taking in n such entries one at a time costs up to about 3n times that. Where one device is removed many times, that is quadratic: a test takes in, one entry at a time with the state after each, a stolen device that removes another on a fork after each rotation, and removals on many forks merged and then built on from far back; at 10,000 entries the first takes about 13 s in a release build. Where a device that can add devices adds many and removes each on a fork, it is cubic, as it was before this amendment: about n/4 devices make each computation O(n²). The relay does not yet bound this; a cap on devices per database, or a state kept across forks, would.

**What it does not give.** These are stated limits in sync.md section 6.4 and the threat model, section 5.7.

- A race advises a reset. Two devices that remove each other, or a device that leaves while another removes it, make a removal untrusted, even when both are honest.
- A removed device can set work aside until a reset. By removing the device that removed it, or a device that left, it makes both removals untrusted. Their cut-offs fall to `[0, null]`. A reset with the recovery words restores them: it counts the removals signed by the devices it keeps.
- A removal on early parents removes what its target did later. If it did not see a device's add, that device is removed too, though no removal names it, and its removals become untrusted. If that removal stands, as an honest stale one does, nothing is flagged. A reset that keeps the device restores it.
- A reset that does not keep the remover of a device, where that removal is untrusted, names what the resetting device holds of it. It may accept batches the removal cut, if it took them in before it learned of the removal.
- A cut-off can rise from `[0, null]` when an entry arrives that makes a removal stand. Before, rule 5.4.3 said a cut-off only shrinks. The objection to a rising cut-off still holds where a device compacted: those writes stay pinned (sync.md section 8.3), and a reset is advised, since the removal was untrusted until then.
- For the same reason, a device removed only because no add of it stood can become current again without a reset.

**Considered and not chosen.**

- Keeping 5.4.4 as written, and asking the person to add the device again. It needs a new pairing for a device the person already chose to keep.
- Trust in passes, with exceptions for a device's removal of itself. Each exception left a case open, and one way of computing it cost the square of the removal points.
- The lowest cut-off among trusted removals only, ignoring the others. An honest removal that lost its trust in a race could then be overruled by a higher one. The lowest number any removal names is the one every honest device accepts.
- Trusting a device's own leaving when the only removal it missed is untrusted. Entries cannot tell an honest leaving from one a stolen device signs on old parents. A device that did not leave meets the same race, and a reset settles both.
- Voiding an entry of a removed device unless every removal of it saw the entry, with no removal that stands to vouch for it. A device that the stolen device added before its removal, and that the person kept, would then be void whenever another removal missed its add.

### 2026-12-22: the WebSocket in Node is the package `ws`

- **Status of this amendment:** accepted 2026-12-22. It adds how the npm package opens the WebSocket of section 2 in Node. The rest of this decision stands. Browsers use their own WebSocket.

**Why.** A relay is not trusted, and a message is at most 6 MiB ([sync.md section 14](../spec/sync.md#14-limits)). Node's own WebSocket reads any message whole before the program sees it, and unpacks a compressed one of any size. It has no option for either, so a hostile relay could fill the memory of the process. `ws` ends the connection at the header of a message that is too large. It is widely used, has no dependencies of its own, and comes with Node's own HTTP client, which also lets the app's sign-in token go as a header.

**The options** (`bindings/js/src/node-socket.ts`):

- `maxPayload` is the 6 MiB of a message, counted over all its parts, and `maxFragments` bounds the parts.
- `perMessageDeflate` is off: the messages are encrypted, so compression gains nothing, and an unpacked message could be of any size.
- `followRedirects` is off: the request carries the app's token, which goes to the relay alone.
- `handshakeTimeout` is the longest `replyTimeout`. Sync gives up a connection that does not open after `replyTimeout` itself, in browsers too; this is a second guard.
- `closeTimeout` is short, since sync waits for nothing from a socket it has let go.

**The exact version is pinned** in `bindings/js/package.json`. The package reads what a hostile relay sends, so a new version is taken only with a look at what changed and with the tests of `bindings/js/test/node-socket.test.ts`, which play a hostile relay. The price is that apps do not get a security fix of `ws` until CairnDB releases one. So the maintainers of CairnDB answer for it: CI runs `pnpm audit --prod` for the published packages on every pull request and push to `main`, and a maintainer runs it before each release ([CONTRIBUTING.md section 8](../CONTRIBUTING.md#8-changelog-and-releases)). A fault that a relay can use is a security fix of CairnDB, released as one. An app can take a newer `ws` before that with its package manager's overrides.

**Considered and not chosen.**

- Node's own WebSocket with a check of each message's size. The check comes after the message is in memory.
- A WebSocket of our own on Node's sockets. It would be new code that reads hostile input, for no gain.
- A range of versions, so that apps get fixes at once. An app would then run a version that the tests of the hostile relay never saw. This can change if a fix ever has to reach apps faster than a release does.

### 2026-12-23: the relay orders removals, and a removed device does not come back

- **Status of this amendment:** accepted 2026-12-23. It replaces the race window (section 6), rule 5.4.1 where the relay makes the checks below, the resets of removed devices in section 5.5, the part of rule 5.4.4 and of its amendment of 2026-12-19 that lets a reset keep a removed device, and the time at which a device makes a removal. The rest of this decision stands.

**Why.** Random histories of honest devices ended with different records on different devices, and with devices that waited for good. Each time, one of these was behind it: two removals that did not see each other, a removed device that a reset brought back after its batches were gone, a cut-off below what a snapshot covers, or a removal signed long before the relay got it. Fixing each case made the rules longer. It is simpler to keep them from arising.

**What changes.**

1. **A removal or a reset goes on the relay's newest list only**, with cut-offs no lower than what the relay deleted and what the current snapshot covers ([sync.md section 6.7](../spec/sync.md#67-what-the-relay-stores)). So removals come one after the other, each is trusted, and no cut-off changes. The race window is gone. The relay checks a new snapshot in the same way.
2. **A removal, a leave or a reset is kept as asked, and signed only when it can go** ([sync.md section 7.7](../spec/sync.md#77-removing-a-device-and-leaving)): on an open connection, after the relay answered, with the last batches of the devices that go, or without them after a bounded wait. A device that has not loaded the database waits until it has, since the devices that go may be the last that can give it the records. The app sees what it waits for, can go on `anyway`, or can give it up.
3. **A leave waits for another device's report** that covers everything the leaver holds. Otherwise a device that had not loaded yet could find neither the batches nor a snapshot.
4. **A reset keeps only devices that are current, and only a current device or a new one that the identity adds makes it.** A removed device is paired again as a new one. What only it held must be exported from it first.

The rules of 5.4 for sets with untrusted removals stay. A relay that does not check, or storage of the developer's own, can still bring such sets about.

**What this costs.**

- Of two devices that remove each other, the one the relay hears first stays. Before, both were removed, so a thief could not win. Now a thief who removes the person's devices first keeps the database, and the person cannot reset from a device that was removed. The remedy is recovery on a new device with the recovery words, then a reset from it (amendment of 2026-12-24). Before, a thief could remove the person's devices too, but a reset brought them back.
- A removal needs a connection. Before, it was signed at once, also offline, on a list that could be old.
- A relay can hold up a removal by refusing it. It could hold it back before; now the status shows it.

**Considered and not chosen.**

- Asking for the newest batch of the removed device in the cut-off. A thief who writes without pause could hold off the removal for good.
- Never taking a cut-off below the current snapshot. A thief can cover a batch that no device can read with a snapshot of another device of the thief's, and could not be removed then. So the relay takes such a cut-off after 10 minutes of trying.
- A replacement snapshot from a device that leaves. It would need the grants and reports of the devices that stay, and waiting for one report does the same.

### 2026-12-24: writes stay as they were made, and no compaction

- **Status of this amendment:** accepted 2026-12-24. It replaces, in section 7, the parts on removing log entries, on compaction and on late transactions, with the option `compaction`. The rest of this decision stands.

**Why.** A snapshot made every transaction late that had not seen its frontier. A device behind it made its own unsent writes again on top, with new clock readings. So an old edit won over a newer one that its author had never seen, with no conflict. Sent writes came back beside those made from them when the snapshot's signer was removed, and counted twice.

**What changes.**

1. **No snapshot makes a transaction late.** Each transaction is judged by its own `saw` and clock readings, whoever holds which snapshot.
2. **A device that starts again from a snapshot takes in what it lacks and leaves its own transactions as they are.** It keeps its device id and its keys.
3. **When unsent transactions must change their device id** (new keys, a cut-off), the id, the write numbers and the names of moved writes in `saw` change, and `saw` gains what the moved transactions before it saw. The clock readings stay. The move is one SQLite transaction ([storage.md section 15.1](../spec/storage.md#151-tables-for-sync-and-encryption-phase-2), "Taking a device id").
4. **Nothing is removed from a log** ([ADR 0009](0009-format-1-keeps-the-whole-log.md), amendment of the same day). Device list kind 31 is reserved for a later change of the log's rules.
5. **A snapshot frontier needs only stable batches.** It no longer has to reach what each device's settled report names as its own: that served the rule on late transactions.

**What this costs.**

- The log grows with every write, and so does a snapshot.
- A phone that comes back after months can show conflicts, where before its old edits won.
- Unsent writes that move under one new id see those numbered before them. So a person's newer unsent edit replaces their own older one without a conflict, and their unsent removal of a set value also removes what an older moved write of theirs added. Such an edit can also replace another device's older edit that only the older moved write had seen.

**Considered and not chosen.** Cutting the old id off at the frontier when a device makes its writes again: it ends the double counting, but the old edits still win.

### 2026-12-24: the recovery words bring a database back, and a reset undoes a theft

- **Status of this amendment:** accepted 2026-12-24. It builds the second way to join of [ADR 0011](0011-encryption.md) section 5, and replaces what a reset names in section 5.5 and in point 4 of the amendment of 2026-12-23. The rest stands.

**What changes.**

1. **A new device recovers with the words alone** ([sync.md section 7.3](../spec/sync.md#73-joining)). It logs in as the identity, finds the database, adds itself with an entry the identity signs, and opens each epoch's key from the identity's grant. Then it loads the database as any new device does. The lost devices stay in the list until the person removes them, so one that turns up again just goes on.
2. **A reset takes no cut-off from a device that it drops** ([sync.md section 7.8](../spec/sync.md#78-a-reset-with-the-recovery-words) step 4). It names what the device that makes it holds and the relay has. So it can raise a cut-off, and what a thief cut off comes back.
3. **A snapshot above a cut-off does not count** ([sync.md section 8.4](../spec/sync.md#84-snapshots)), on devices as at the relay. Its frontier names batches that the others then set aside, so it is not what they hold.
4. **The relay keeps the last snapshot when its signer is removed**, until another is put, and gives it to a device that recovers. Else a thief who removes the signer takes away the only copy of the batches that the relay deleted.
5. **A reset proves everything before it is signed.** A device sets only a fixed amount of cut-off work aside. The reset waits until the device has checked the rest too, without keeping it. If it cannot, the person decides. What the device holds and the relay deleted is named too, and a snapshot brings it to the others.
6. **A reset that keeps no other device lowers a cut-off whose batch nobody has**, once the person says so. Else a number that a thief's device made up, and an earlier reset named again, would keep the removed device's work from every device added later, for good. The device cannot tell such a number from a real one whose batches the relay holds back, so it does not lower it by itself.

**What this costs.**

- The reset cannot tell a thief's removal from an honest one of a device it drops. Its own earlier keys are such a device too. The app is told which removals it undid. So batches that the relay took before an honest removal, and that the removal cut, count again too.
- A recovery may start from a snapshot that a thief's device made. Every device that joins trusts a current device's snapshot in the same way. A removed device whose relay helps it can even make that snapshot after its removal. The app is told when a recovery used one.
- The relay stores one snapshot longer.
- What a reset proves beyond the fixed amount is downloaded twice.

**Considered and not chosen.**

- Removing the lost devices as part of the recovery. A device that was only mislaid would then lose what it had not sent. The app offers it at once instead.
- A new entry kind that raises cut-offs. It would change the format, and a reset does the same.

### 2026-12-24: a person can start over with the records of one device

- **Status of this amendment:** accepted 2026-12-24. It adds a flow ([sync.md section 7.11](../spec/sync.md#711-starting-over)) and a limit on the device ids a `create` names. The messages and the rest stand.

**Why.** A reset needs the recovery words, words that only the person has, and a relay that works. Without one of these, the only way was an export into a new database. That loses the history and the open conflicts.

**What changes.**

1. **One device makes its records the start of a new database**, with a new identity, sync id, keys and words, in one transaction of its file.
2. **Every device id in the log gets a new one, in the same order**, and the first device's `create` names them all. Each batch goes out under its own id, so conflicts stay open and no other implementation needs anything new.
3. **The person sees what comes back and what stays out before it happens**, and can choose for each removed device.
4. **A `create` names at most 512 device ids**, since a removal of that device names a cut-off for each in one entry of 64 KiB.

**What this costs.**

- No other device follows. Each is paired again with an empty database.
- If someone puts other bytes where the first upload goes on, no later keys own the ids, so the device stops, and the person starts over once more.
- Attachments keep their addresses, so one relay can link the two databases.

**Considered and not chosen.**

- Moving everything under one device id. It is simpler, but each write would count as having seen those before it, which closes open conflicts without the person.
- A first snapshot with the old content. The ids would stay as they are, but a new database would then depend on a snapshot from its first moment, and the log's ids would link it to the old one.
- Keeping the old ids. A backup or another device's file could still write under them.
- Keeping the old words. They are lost or stolen in most cases, and one identity would then have two databases with the same records.

### 2026-12-28: a relay that lost data gets it again

- **Status of this amendment:** accepted 2026-12-28. It adds one exception to decision 4, "A batch is sealed once and always sent as the same bytes".

A relay whose operator put back an older backup gets the device list's entries from any device that holds them, and lost batches from the device that made them, as the same signed message under a new seal ([ADR 0011](0011-encryption.md), amendment of the same day). It gets them after growing waits, so a relay that says again and again that it lost them causes no endless traffic.
