# Threat model

- **Status:** draft (phase 2)
- **Covers:** what CairnDB's encryption protects, from whom, and what it does not protect: the assets, the attackers, and the claims made for each.
- **Related:** [ADR 0011](../decisions/0011-encryption.md), [ADR 0012](../decisions/0012-sync-protocol.md), [encryption.md](encryption.md), [sync.md](sync.md), [storage.md](storage.md), [SECURITY.md](../SECURITY.md).

This document states claims, not mechanisms. How each claim is met is in [ADR 0011](../decisions/0011-encryption.md), [ADR 0012](../decisions/0012-sync-protocol.md), [encryption.md](encryption.md) and [sync.md](sync.md). The documentation's page of claims and limits ([site/docs/security/claims.md](../site/docs/security/claims.md)) repeats these claims and limits, in the same words where it can; a change here changes it too.

The key words MUST, MUST NOT, SHOULD, SHOULD NOT and MAY are used as described in [RFC 2119](https://www.rfc-editor.org/rfc/rfc2119).

## 1. Terms

Terms from [ADR 0011](../decisions/0011-encryption.md) (identity, recovery root, device keys, database key, file key, grant, epoch, suite, batch) mean the same here. In addition:

- **The person:** the user of an app built on CairnDB, who owns the data on their devices.
- **The app:** the program a developer builds with CairnDB. It runs on the person's devices and sees all their data in plain form.
- **The relay:** the server that stores and forwards sealed batches and attachments: CairnDB's open-source relay, run by the developer or by anyone they choose, or the developer's own server or storage used in its place.
- **Unlocked device:** a device on which the database is open, or can be opened without anything the person has to type or present.
- **Locked device:** a device that is switched off, or that has not been unlocked since it was started, so its key store is still closed. A phone that was unlocked once since start-up and then locked again counts as unlocked for the claims below, because the key store stays open so that sync can run in the background.

## 2. Assets

1. **Content:** the values of records, attachments, history, and conflicts.
2. **Structure:** collection and field names, the schema and its versions, record keys, which records a write touches, and what each write saw.
3. **Keys:** the recovery root, the identity's private keys, device private keys, database keys of every epoch, file keys and attachment keys.
4. **Integrity of the log:** that every transaction a device takes in was made by a current device of the database, unchanged, and that a device notices when transactions are missing or replayed.
5. **Metadata:** which devices exist, when they sync, how much they write, sizes and timing.
6. **Availability:** that the person can read and write their data, and get it back after losing a device.

## 3. Attackers

| # | Attacker | What they can do |
|---|---|---|
| A1 | **The relay operator**, or anyone who takes over the relay | Read, keep, drop, delay, reorder, replay and change everything the relay holds or passes; lie about which devices and keys exist; serve different data to different devices |
| A2 | **The network** between devices and the relay | Watch, block and change traffic; the connection to the relay is also protected by TLS, but CairnDB's claims do not rely on it |
| A3 | **A thief with a locked device** | Copy the disk and the app's files; try to unlock the device |
| A4 | **A thief with an unlocked device**, or malware running as the person | Everything the app can do on that device |
| A5 | **Another program** on the same computer, under another user or the same user | Read files the operating system lets it read |
| A6 | **Script in the app's web origin**: a cross-site scripting flaw, a hostile third-party script, a hostile browser extension | Everything the app's own page script can do |
| A7 | **Someone with a copy of the files**: a backup, a synced app folder, a disk image, a copied browser profile | Read every byte of the copied files, at leisure |
| A8 | **A removed device** (phase 2) or **a removed member** (phase 4) | Keep what they had; go on talking to the relay; work with the relay operator |
| A9 | **A future attacker with a large quantum computer**, using data recorded today | Break X25519 and Ed25519, and any secret that rests on them alone |
| A10 | **A supply-chain attacker**: a hostile release of CairnDB, of one of its dependencies, or of the web app's code | Run code inside the app |

## 4. What CairnDB protects

Each claim names the attackers it holds against. Every claim assumes that the code on the device is genuine (see 5.6) and that the primitives of the suite in use are not broken.

1. **Content and structure on the relay and the network stay secret** (A1, A2). The relay and the network see sealed batches, grants and attachments only. They learn the metadata listed in 5.1, not content or structure.
2. **The relay cannot forge or change data** (A1, A2). Every batch is signed by a device of the database's device list and sealed with an authenticated cipher. A device MUST refuse a batch whose seal or signature fails, or whose signer the device list does not bind to its device id, and report it to the app; it sets aside a removed device's batches beyond the removal's cut-off (5.7).
3. **Missing, replayed and swapped batches are noticed** (A1, A2). Batches are numbered without holes per device id, and each names the one before it by hash; each device list entry names, by hash, the entries its signer held. A device notices a gap, a repeat, a batch whose content differs from the one its successor names, and a device list from which an entry it has already seen is missing. It does not notice the newest batches or entries being held back (see 5.2). A relay that shows different devices different device lists is noticed when a device reads, in another device's report, a head of the list it does not hold and the relay cannot produce it.
4. **Data recorded today stays secret against a future quantum computer** (A9), as long as ML-KEM or X25519 holds for key exchange, and XChaCha20-Poly1305 holds. Signatures hold as long as Ed25519 or ML-DSA does.
5. **A copied database file cannot be read without its key** (A3, A7): a copy taken from a locked device, on platforms whose key store is then closed (Keychain, Android Keystore), or a copy taken anywhere when the app unlocks with something the device does not keep (a passphrase, a passkey, a key from its own server). A copy of the file alone, without its key file, cannot be read on any platform. A page changed in the database file is detected; a frame changed or removed in the write-ahead log is not (see 5.10). What the files still show is listed in 5.13. A passphrase can be guessed offline by anyone with the key file, at Argon2id's cost per guess.
6. **A removed device cannot read what other devices write after they have learned of its removal** (A8), because the database key is rotated and granted only to the devices that remain, and devices do not keep the identity's private keys. Its batches after the last one the removal accepts are set aside by every device that holds the removal, with the writes that depend on them. One exception: a reset with the recovery words that does not keep the device's remover, where that removal is untrusted, names what the resetting device holds, so it may accept batches the removal cut that this device took in before it learned of the removal (sync.md section 7.8 step 3). A relay can make a remover's own removal not happen on the remover's side: it refuses the `removeDevice` for good, and the entry leaves the remover's list. The remover then seals nothing until that device is removed again in its list ([sync.md section 7.9](sync.md#79-a-copied-or-restored-database)), so the removed device reads none of its writes, but they wait to be sent until the app removes the device again or resets. The limits are in 5.7.
7. **A ciphertext opens under one key only.** Each object sealed under a shared key carries a key commitment, so a holder of several keys cannot make one object that shows different content to different devices. A device that signs two different batches under the same number is not stopped by this; it is caught when the two meet, and the pair is kept as proof (5.9).
8. **Losing devices need not lose data** (against A1 and A2). With the recovery words, a new device gets back every epoch's key and, from the relay, the current snapshot and every batch after it. **CairnDB does not build this recovery yet**: today the words only reset the device list, on a device that still holds the database ([sync.md section 7.8](sync.md#78-a-reset-with-the-recovery-words)), so losing every device loses the data. The exceptions are a current device that sealed a wrong key in the identity's grant, or published a snapshot that is premature or false (5.3). Every entry that starts an epoch carries that epoch's key for the identity, or no device accepts it, so a thief cannot lock the words out of a new epoch by leaving that grant out (but see 5.3).
9. **The relay cannot make devices use an older or weaker suite.** Suites are never negotiated; the database's suite is in its signed device list.

## 5. What CairnDB does not protect

These limits MUST be stated wherever an encryption claim is made.

### 5.1 Metadata the relay sees

The relay sees: each database's random sync id; each device's id, its public keys and the device list; for each batch its device, number, key epoch, suite, padded size and time; which devices hold grants for which epochs; for each report its device, epoch, sequence and time; for each snapshot its signer, frontier (batch numbers per device id), size and time; for each attachment its address, padded size and times, which device uploads it and which devices download it and when (an on-demand download shows when an attachment is opened, two devices fetching one address that they read the same item, and an upload just after a batch that this batch names it; `attachmentDownload` `all` hides when items are opened); an object store the app gives for attachments, and its provider's logs, see the same; pairing mailboxes and their sizes; IP addresses and when each device connects. From these it can tell how many devices a database has, when each is used, and roughly how much each writes. Padding hides small size differences, not large ones.

Device keys are made per database, so the relay cannot link two databases by a device's keys. It can still link the databases of one identity, because each device list's first entry names the identity's keys, and the databases that one device syncs over one connection (an app can ask for a connection per database).

### 5.2 Things the relay can still do

- **Withhold or delay** data: a device cannot know about batches it was never told of. It notices only when it compares state with another device of the database.
- **Show different devices different histories** (a fork): noticed only when the devices compare state.
- **Refuse service**, delete data or lose it. Each device keeps its own full copy of the records, so the relay losing data does not lose the person's records while a device holds them. Attachment content is the exception (next point).
- **Withhold or lose attachment content.** Devices download content on demand ([sync.md section 7.10](sync.md#710-attachment-content)), so content that no device holds is lost with the remote store, and content the store loses stays `unavailable` on other devices even while one device still holds it: devices do not put content back yet. A store cannot substitute bytes: a download is checked against its address before any content is read, and the content is checked against its hash by the end of the read, so content a writer made wrong fails the read before it ends. An object store the app gives for attachments refuses no one, as in the next point, whatever the database syncs through.
- **Hand out the wrong public keys** when a device is added by a typed code instead of a scanned one, if the person does not compare the short code both devices show. If the comparison is skipped on the new device, the relay can also take the other device's place and make the new device join a database the relay made, whose keys it holds: it then reads what the new device writes there.
- **Hold back a removal or a key rotation** from other devices, working with a removed device (A1 with A8), so that they keep sealing under the old epoch, which the removed device can read. This is noticed only when devices compare their device lists.
- **Make devices change keys**, working with a removed device that kept an epoch's key (A1 with A8): sealed bytes under an honest device's batch number that open under a real epoch key make that device report `batchConflict` and make new keys. Each round leaves a fingerprint that stays current and holds back compaction until the app removes it.
- **Hold back reports.** Devices find forks of the device list by reading each other's reports, so a relay that hides reports too hides a fork. While a current device's reports are hidden, nothing new becomes stable, so compaction stops and the log keeps growing. There is one exception (sync.md section 8.4, "When"): when the relay says it has no snapshot, a device from which nothing came, no report and no batch, does not hold back the next one. So a relay that hides everything of one device can make the others publish a snapshot without it. What that device then sends without having seen the snapshot's batches is late: every device sets it aside, and nothing is deleted, but it is not in the records until that snapshot stops counting.
- **Let a removed device or a thief go on** when the relay does not refuse them: a relay working with them (A1 with A8), the developer's own storage, which refuses no one, or direct sync. An honest relay also takes removals from a device it removed less than the race window ago (sync.md section 6.7). A thief with a device of the person's, or a removed device that kept its keys, can then sign removals of the person's devices as if it had not learned of its own removal. Removals add up, so the person's devices are removed too. All their writes are set aside (cut-off `[0, null]`), unless a removal that stands names a batch for them; then the writes above that batch are. Devices that one of the person's devices added after the parents of the thief's removal of it are removed with it (sync.md section 6.4, stated limits). This lasts until the person resets the device list with the recovery words. The reset restores those devices and their writes, and nothing the thief signed afterwards counts: no device, removal or snapshot of its own survives the reset. Attachment content deleted in the meantime is not restored.
- **Delete objects, with the developer's own storage.** A removed device that still has the app's credentials for the store can delete what it finds there. Devices put back the entries and batches they hold, but what only the removed device held is lost, and attachment content is not put back. The app should take the credentials of a removed device away.

### 5.3 An unlocked device

On an unlocked device (A4), CairnDB protects nothing that the app can see. Malware running as the person, or a thief who gets the device while it is unlocked, can read all data and use every key the device holds, including the database keys of every epoch it has. Removing the device later protects only what is written after the removal. Once it is removed, nothing it still signs on older parents gets a batch accepted or makes a device current, even if it first removes the device that removed it, unless a removal of it that stands saw the entry; it can only set writes aside until a reset (section 5.7). One exception: if it removes the device that removed it, and the person then resets without keeping that device, the reset names what the resetting device holds of it, which may include batches the removal cut that the resetting device took in before it learned of the removal (guarantee 6, sync.md section 7.8 step 3).

While the device is current, such an attacker can also:

- **publish a snapshot beyond what is stable**, which sets aside, as late, writes that other devices made at the same time. They come back when the device is removed, since a snapshot counts only while its signer is current, once every device that compacted behind it has published its own (sync.md section 8.3). With the `compaction` option on, a device that joins or starts again from such a snapshot takes the header's `compacted` as its own (storage.md section 5.9), so a raised one makes the writes it set aside late for good on that device, even after the removal; this is one reason the option stays off until it is settled. With it off, which is the default, a joining device refuses a compacted snapshot. A snapshot naming batches that do not exist never makes writes late, since a device counts it only once it holds every batch the frontier names; a device that starts from it finds the mismatch when the following batches arrive. While such a snapshot is current, the relay may delete the batches it covers after the grace period; a device that had not fetched them by then gets them only from a device that still holds them;
- **put off the next snapshot**, by claiming in the header of its own that it is larger than it is, if the relay works with it (an honest relay refuses such a header). The others then make the next one only once as many writes came as that snapshot covers (sync.md section 8.4, "When"), and until then the relay keeps the batches it could have deleted. Nothing is lost;
- **give joining devices, and devices that start again, false history**: a device that joins takes a snapshot's content as its starting log, and one that is behind deleted batches starts again from it (sync.md section 8.4). Neither checks that content against the signatures of the batches it covers, whether the relay still has them or not: **who signed the snapshot is trusted for all history before its frontier**, so a current device can give it writes in other devices' names, or leave some out. Every batch after the frontier is checked as always, under its author's keys. The relay cannot do this: it has no current device's keys, so it cannot make or change a snapshot; an older one of a current device that it shows costs only a longer download, since the batches after it follow. A device that starts again keeps a quarantined transaction only if the content gives the same one at its write ids, and refuses the start otherwise, keeping the quarantined one as evidence. A false frontier hash in that snapshot is carried into later removals and resets made by devices that started from it, and into the cut-offs they accept (sync.md sections 6.6, 7.7 and 7.8), including after the signer is removed, until a reset made by another device corrects it. The false history itself also stays with a device that took it in after the signer is removed: only pairing that device again, from an honest one, replaces it. And a relay that hides the removal from a joining device can still serve it the removed signer's last snapshot, since the device then holds a list in which the signer is current; it learns of the removal from the reports of other devices (sync.md section 6.8), after it took the content in;
- **make writes count twice through a start**: a device that starts again from a snapshot makes its own writes above the frontier again on top of the content, under a new id and keys when it had sealed some, since the others hold those sealed originals set aside as late. Once the snapshot stops counting, the originals come back beside the writes made again from them, and their effects (a counter addition, an insert, a set addition) count twice on every device. This needs no attacker: removing the device that signed the snapshot a device started again from is enough, and so is publishing a snapshot beyond what is stable and then being removed. Until the old id is cut off at the frontier (planned after the alpha), apps that use counters should expect this after a device that was behind deleted batches starts again;
- **push every device's clock to the ceiling** ([merge-rules.md section 3.2](merge-rules.md#32-hybrid-logical-clock)), by writing with a clock reading near it: devices that take the write in move their clocks there, so time no longer orders concurrent writes, and removing the device does not undo this;
- **fill another device's grants on the relay**: the relay keeps at most 64 grants to one device of one epoch's key, and 16,384 to it in all, and does not open them (sync.md sections 10.3 and 14), so a current device can send 64 made-up grants of an epoch to one device. The relay then refuses the other grants of that epoch's key to it, and that device cannot read that epoch's batches; the other devices' grants to it show `quotaExceeded`. An app is not told which device this is. Unless the attacker also reaches the limit of 16,384, its removal ends this: it starts a new epoch, whose grants have room again, so the device reads the epochs from then on. (Within the race window of sync.md section 6.7, a removed device can still fill that new epoch with grants it sends beside a removal of its own; one more rotation starts an epoch with room.) The made-up grants stay stored and count against the quota. A current device can also start epochs itself, by `rotate`, and so fill 256 epochs, within its entry limits and the quota: the 16,384 are then reached, and this outlasts its removal, since the relay refuses every later grant to the device it filled. The way out is to remove that device and pair it again, under new keys;
- **hold up the other devices' sending** by starting epochs without granting their keys: a device without the current epoch's key cannot seal what it writes. After three exchanges, about three minutes, it starts an epoch of its own, whose key it grants to every device (sync.md section 6.5). It does this at most once an hour, so an attacker that keeps starting epochs delays each device's writes by up to an hour at a time, within the limit of 100 entries a day, until it is removed. Nothing is lost, and the sync status shows `waiting`;
- **give the identity a key that is not the epoch's**, in an entry that starts an epoch. No other device can check that key, so the recovery words would not open that epoch. While a device that holds the right key stays current, it can grant the key to a device recovered with the words; if none does, the batches of that epoch are lost to recovery.

If the app keeps the recovery root on the device (CairnDB never does; encryption.md section 6), a thief who takes the device holds the identity: it can reset the device list whenever it likes, as the person can. Nothing in phase 2 takes an identity back; the person's way out is to sync a new database under new words.

### 5.4 Other programs and the operating system

On Linux and macOS, where the file system has owner, group and other permissions and the files are the user's own, CairnDB makes the database's files and the device folder readable by their owner only ([`storage.md`](storage.md) section 3). The folder that holds the database is left as the app made it. On Windows, and on a file system without such permissions, the files keep the permissions of the folder they are in.

On Windows and Linux desktops, the key store protects the file key from other users of the computer, not from other programs run by the same user (A5). On macOS and iOS, the Keychain limits an item to the app that made it. CairnDB does not protect against an operating system, or an administrator, that is hostile.

In Node, the device's sync keys are kept in the device folder, unsealed unless the app gives a key to seal them (`deviceKeysKey`). Whoever can read that folder, another program run by the same user included, can then read and change the database's synced data from anywhere, as that device.

### 5.5 The web

- **Script in the origin (A6) can read everything.** It can ask CairnDB's Worker for data just as the app does. No CairnDB setting prevents this; the app's own defences against cross-site scripting, and what scripts it loads, decide it.
- **By default, encryption on disk protects little.** The file key, and the sync device keys unless the app gives `deviceKeysKey`, are kept by a WebCrypto key in the same browser profile, so someone with the whole profile or the disk (A3, A7) can open the database and use those keys. Only an unlock the browser does not keep (a passphrase, a passkey's PRF output, a key from the app's server) protects the database file, and only a `deviceKeysKey` the browser does not keep protects the device keys.
- **The web app's code comes from a server each time it loads** (A10). A hostile or taken-over server can serve code that reads the data or takes the keys. Installed apps that check signatures on their updates do not have this weakness in the same form.
- **The browser can delete the data.** Browsers may clear a site's storage under storage pressure or after a period without a visit, unless the site has persistent storage. With sync, a person gets it back by pairing the browser again from another device that still syncs, except changes that had not been sent yet. If this was the only device, or without sync, it is lost: the browser also deletes the device's sync keys, and the recovery words cannot bring a database back yet.

### 5.6 The app, its developer, and the supply chain

The app sees all data in plain form; CairnDB cannot protect data from the app that uses it, or from the developer who controls the app's code or its releases (A10). Nor does it protect against a hostile release of CairnDB or of its dependencies. Signed releases and reproducible builds reduce this risk; they are decided separately. Attachment keys are kept from the app's calls (data-model.md section 4.1), but not from the app itself: they are in the database file, as protected as the file (encryption.md section 10), and a native build with sync has the raw change log, which holds them, among the sync host's unstable calls on the database. An app that calls those could send its keys anywhere; moving them off the app's database object is an open item.

### 5.7 What a removed device or member keeps

A removed device or member (A8) keeps everything it read before the removal and the keys of every epoch before it. With the relay's help it can still get old batches, and read them. Removal does not take back what was already shared. In addition:

- a device that is offline when the removal is made goes on sealing under the old epoch until it learns of it, and what it writes meanwhile can be read by the removed device;
- a thief with an unlocked device can add a device of their own before the stolen one is removed; that device stays until the person removes it too (removing a device returns the devices the removed one added, so the app can offer to remove them);
- writes that other devices made after seeing the removed device's late batches are set aside with them, and the app is given the list;
- a removed device can go on signing entries on parents from before its removal, and a relay or store that does not refuse it passes them on. Such an entry counts only if a removal of the device vouches for it (sync.md section 6.4 step 4): every removal of it saw the entry, or one that stands did. The devices it adds there are removed with it, and nothing they sign counts either, unless a removal of it that stands saw the add (that removal's signer vouches for them, as it could have added them itself). Its removals still remove the devices they name, whose writes they set aside (removals add up, section 5.2), but are untrusted: they never get a batch accepted above what a removal of the device they name names, and never make a device current. They can also, until a reset (stated limits, sync.md section 6.4):
  - **set its own writes aside**: removing itself where it did not see its removal, naming an earlier batch or none, lowers its own cut-off to `[0, null]`;
  - **set an honest device's writes aside**: removing the device that removed it, or an honest device that left, makes that device's removal or leaving untrusted too, as when two devices remove each other, and that device's cut-off falls to `[0, null]`;
  - **remove devices no removal names**: removing a device on early parents also removes the devices that device added later, and their removals become untrusted (they still remove).

  Each time, the entries are marked untrusted and a reset is advised (sync.md section 6.4 step 9). A reset with the recovery words (sync.md section 7.8) restores the cut-offs that the removals by the devices it keeps name, and voids what the removed device signed that it did not see.
- attachment content that honest devices dropped and asked the relay to delete stays marked if a later removal's cut-off brings it back into use (sync.md section 7.10, known limit): the relay deletes it after the grace period (devices let their copies go once it is marked), and the attachment then shows as `unavailable` (`notFound`). Nothing is read wrong, and the loss shows, but it is not undone;
- an honest device that removes a device `P` before it has seen `P` add another device also removes that other device, though no removal names it, and that device's removals become untrusted (they still remove). The removal stands, as an honest one does, so nothing is flagged and no reset is advised; a reset that keeps the device restores it (stated limits, sync.md section 6.4).

### 5.8 No forward secrecy for the log

Each epoch's key protects every batch sealed under it. Someone who obtains one epoch's database key, from a device or a grant and the matching device key, can read every batch of that epoch, past and future, until the next rotation. CairnDB does not use a group protocol with forward secrecy (see ADR 0011, options considered). The same holds for attachments: each attachment's key stays in the log for good, inside batches sealed under the epoch's key, and a relay may keep a stream after it was asked to delete it, so whoever later obtains that epoch's key, or an unlocked device, can read every attachment ever put under it, removed ones included.

### 5.9 Content from current devices

A current device, or a current member in phase 4, can write anything its rights allow, including well-formed nonsense. The relay cannot check content it cannot read. Signatures say who wrote a batch, not that what it says is true. Attachment content and its media type are what the device that put it gave: CairnDB checks that the content is the one that device put, not that it is a valid image or document, so an app SHOULD treat it as it treats any file from outside. A current device can also ask the relay to delete attachment content; the relay deletes it only after a grace period, and not if the device is removed first ([sync.md section 4.1](sync.md#41-endpoints)), so a thief or a device about to be removed cannot destroy content at once. With the developer's storage or an app's own store, which refuse no one, it can. A current device can also cancel uploads by deleting blobs that are not yet whole: a denial of service only, the uploader tries again. A device whose keys are misused can also sign two different batches under the same number and send each to different devices; they disagree until the two batches meet, and the pair is then kept and reported as proof.

A current device can also stop the others from taking in changes. If its writes make one set, or one record, larger than SQLite can store (1,000,000,000 bytes, which takes about 167 MB of writes at least), taking them in fails on every other device, again each time ([data-model.md section 6.4](data-model.md#64-arrays)). Nothing already stored is lost. Removing that device ends it if its cut-off ([sync.md section 6.6](sync.md#66-cut-offs-and-batches-of-removed-devices)) is before those writes. A limit with a defined result is planned.

Where devices run different versions of the app, a current device can use a faulty transaction that states a newer schema version. A device still on the older version cannot check it and takes it in, while newer ones refuse it:

- What the older device writes after it depends on it, so the newer devices do not take those writes in. When the older device moves to the new version, it sets the faulty transaction and those later writes of its own aside ([storage.md section 5.7](storage.md#57-quarantine)). They stay in its quarantine, but no device shows them.
- A snapshot that the older device makes holds the faulty transaction, and a joining device on the newer version refuses that snapshot whole. While the relay still holds the batches, the joining device takes those instead. If a relay deletes covered batches, such a snapshot can stop new devices from joining until its signer is removed.

### 5.10 Old pages and old files

Someone who can write to the device's files can put back an older copy of a page or of the whole database file. This is not detected as such on the device. Putting back an older write-ahead log beside a newer database file can damage the database, not only roll it back. Changing or removing a frame of the write-ahead log is not reported either: the database goes back, without an error, to the last commit before that frame, because a frame that fails its check is read as the end of the log, as a frame torn by a crash must be; the next sync brings back the newer data from other devices, if there are any. Putting back the page that holds the device's own write count makes the device take a new device id ([storage.md section 4.5](storage.md#45-a-copied-or-restored-database)), which limits the harm.

When encryption is turned on for an existing database, or its file key changed, the old file is deleted, but its bytes may stay on the disk or in the file system's history, where someone with the disk can read them.

### 5.11 Recovery

Losing every device and the recovery words loses the data that synced. No one can recover it: not the relay operator, not the developer, not CairnDB's maintainers. A database that does not sync is lost if its file key, or its key file, is lost and the app has no other way to unlock it. A backup of the database file must include its key file. Until recovery with the words is built (section 4, claim 8), losing every device loses the data that synced even with the words.

### 5.12 Side channels and traffic analysis

CairnDB uses implementations meant to run in constant time, but does not claim protection against an attacker who can measure power, cache use or timing on the device itself. It does not hide when a device is online or how often it syncs.

### 5.13 What encrypted files still show

Someone with a copy of the files (A3, A7) cannot read content or structure, but sees, as [encryption.md section 5.9](encryption.md#59-what-stays-visible-on-disk) also lists:

- the sizes of the database file and its write-ahead log, and when they grow;
- which pages changed between two copies taken at different times;
- the write-ahead log's 32-byte header;
- the key file's fields other than the sealed keys: its version, suite, sequence number, file id and page size, and the number, kinds, ids and parameters of its key slots (a passphrase slot's Argon2id settings and salt included);
- the platform's plain record of the device id and highest write number;
- on the web, the file names that the browser storage pool keeps in clear, and the files' sizes.

Removing a key slot, or changing a passphrase, does not stop someone who kept the old key file and the old secret.

### 5.14 Pairing

- **A scanned code can be raced.** Anyone who sees the code a device shows, within its lifetime (10 minutes at most), can try to join first with keys of their own. CairnDB gives both apps the joining device's fingerprint; an app that shows at least its first 16 hexadecimal digits on both screens, for the person to compare before confirming, stops this. An app that confirms at once does not, and fewer digits can be matched by someone who works with the relay and tries many keys.
- **A typed code** is short, so the person compares a six-digit code on both devices before the new device is added; a relay in the middle gets one guess in a million. An app that skips the comparison gives the relay the chance to add keys of its own; one that skips it on the new device lets the relay make the new device join a database the relay made (5.2).

## 6. Out of scope

- Keeping the person's identity or location hidden from the relay (for example through an anonymity network).
- Protecting data in exports the app makes ([data-model.md section 12](data-model.md#12-export-and-import)): an export is plain JSON Lines, and where it goes is the app's choice.
- Denial of service by the relay or the network.
- Access rules inside a shared space (roles, what a reader may do): phase 4, with its own additions to this document.
