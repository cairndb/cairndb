# Threat model

- **Status:** draft (phase 2)
- **Covers:** what CairnDB's encryption protects, from whom, and what it does not protect: the assets, the attackers, and the claims made for each.
- **Related:** [ADR 0011](../decisions/0011-encryption.md), [storage.md](storage.md), [SECURITY.md](../SECURITY.md).

This document states claims, not mechanisms. How each claim is met is in [ADR 0011](../decisions/0011-encryption.md), and later in the encryption, wire format and relay specs. The documentation's Security section will repeat these claims and limits, in the same words where it can, before the first release that syncs.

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
2. **The relay cannot forge or change data** (A1, A2). Every batch is signed by a current device and sealed with an authenticated cipher. A device MUST refuse a batch whose seal or signature fails, or whose signer is not a current device, and report it to the app.
3. **Missing, replayed and swapped batches are noticed** (A1, A2). Batches are numbered without holes per device id, and each names the one before it by hash; device list entries are numbered per database and chained the same way. A device notices a gap, a repeat, a batch whose content differs from the one its successor names, and a device list rolled back to an older entry it has already seen. It does not notice the newest batches or entries being held back (see 5.2), nor a relay showing different devices different device lists until they compare them.
4. **Data recorded today stays secret against a future quantum computer** (A9), as long as ML-KEM or X25519 holds for key exchange, and XChaCha20-Poly1305 holds. Signatures hold as long as Ed25519 or ML-DSA does.
5. **A copied database file cannot be read without its key** (A3, A7): a copy taken from a locked device, on platforms whose key store is then closed (Keychain, Android Keystore), or a copy taken anywhere when the app unlocks with something the device does not keep (a passphrase, a passkey, a key from its own server). A copy of the file alone, without its key file, cannot be read on any platform. A page changed in the database file is detected; a frame changed or removed in the write-ahead log is not (see 5.10). What the files still show is listed in 5.13. A passphrase can be guessed offline by anyone with the key file, at Argon2id's cost per guess.
6. **A removed device cannot read what other devices write after they have learned of its removal** (A8), because the database key is rotated and granted only to the devices that remain, and devices do not keep the identity's private keys. Its batches after the last one the removal accepts are set aside by every device that holds the removal, with the writes that depend on them. The limits are in 5.7.
7. **A ciphertext opens under one key only.** Each object sealed under a shared key carries a key commitment, so a holder of several keys cannot make one object that shows different content to different devices. A device that signs two different batches under the same number is not stopped by this; it is caught when the two meet, and the pair is kept as proof (5.9).
8. **Losing devices need not lose data.** With the recovery words, a new device gets back every epoch's key and, from the relay, every batch.
9. **The relay cannot make devices use an older or weaker suite.** Suites are never negotiated; the database's suite is in its signed device list.

## 5. What CairnDB does not protect

These limits MUST be stated wherever an encryption claim is made.

### 5.1 Metadata the relay sees

The relay sees: each database's random sync id; each device's id, its public keys and the device list; for each batch its device, number, key epoch, suite, padded size and time; which devices hold grants for which epochs; for each attachment its address, padded size and times; IP addresses and when each device connects. From these it can tell how many devices a database has, when each is used, and roughly how much each writes. Padding hides small size differences, not large ones.

### 5.2 Things the relay can still do

- **Withhold or delay** data: a device cannot know about batches it was never told of. It notices only when it compares state with another device of the database.
- **Show different devices different histories** (a fork): noticed only when the devices compare state.
- **Refuse service**, delete data or lose it. Each device keeps its own full copy, so the relay losing data does not lose the person's data while a device holds it.
- **Hand out the wrong public keys** when a device is added by a typed code instead of a scanned one, if the person does not compare the short code both devices show.
- **Hold back a removal or a key rotation** from other devices, working with a removed device (A1 with A8), so that they keep sealing under the old epoch, which the removed device can read. This is noticed only when devices compare their device lists.

### 5.3 An unlocked device

On an unlocked device (A4), CairnDB protects nothing that the app can see. Malware running as the person, or a thief who gets the device while it is unlocked, can read all data and use every key the device holds, including the database keys of every epoch it has. Removing the device later protects only what is written after the removal.

### 5.4 Other programs and the operating system

On Windows and Linux desktops, the key store protects the file key from other users of the computer, not from other programs run by the same user (A5). On macOS and iOS, the Keychain limits an item to the app that made it. CairnDB does not protect against an operating system, or an administrator, that is hostile.

### 5.5 The web

- **Script in the origin (A6) can read everything.** It can ask CairnDB's Worker for data just as the app does. No CairnDB setting prevents this; the app's own defences against cross-site scripting, and what scripts it loads, decide it.
- **By default, encryption on disk protects little.** The file key is kept by a WebCrypto key in the same browser profile, so someone with the whole profile or the disk (A3, A7) can open the database. Only an unlock the browser does not keep (a passphrase, a passkey's PRF output, a key from the app's server) protects it.
- **The web app's code comes from a server each time it loads** (A10). A hostile or taken-over server can serve code that reads the data or takes the keys. Installed apps that check signatures on their updates do not have this weakness in the same form.
- **The browser can delete the data.** Browsers may clear a site's storage under storage pressure or after a period without a visit, unless the site has persistent storage. With sync, the data comes back from the relay; without sync, it is lost.

### 5.6 The app, its developer, and the supply chain

The app sees all data in plain form; CairnDB cannot protect data from the app that uses it, or from the developer who controls the app's code or its releases (A10). Nor does it protect against a hostile release of CairnDB or of its dependencies. Signed releases and reproducible builds reduce this risk; they are decided separately.

### 5.7 What a removed device or member keeps

A removed device or member (A8) keeps everything it read before the removal and the keys of every epoch before it. With the relay's help it can still get old batches, and read them. Removal does not take back what was already shared. In addition:

- a device that is offline when the removal is made goes on sealing under the old epoch until it learns of it, and what it writes meanwhile can be read by the removed device;
- a thief with an unlocked device can add a device of their own before the stolen one is removed; that device stays until the person removes it too (removing a device returns the devices the removed one added, so the app can offer to remove them);
- writes that other devices made after seeing the removed device's late batches are set aside with them, and the app is given the list.

### 5.8 No forward secrecy for the log

Each epoch's key protects every batch sealed under it. Someone who obtains one epoch's database key, from a device or a grant and the matching device key, can read every batch of that epoch, past and future, until the next rotation. CairnDB does not use a group protocol with forward secrecy (see ADR 0011, options considered).

### 5.9 Content from current devices

A current device, or a current member in phase 4, can write anything its rights allow, including well-formed nonsense. The relay cannot check content it cannot read. Signatures say who wrote a batch, not that what it says is true. A device whose keys are misused can also sign two different batches under the same number and send each to different devices; they disagree until the two batches meet, and the pair is then kept and reported as proof.

### 5.10 Old pages and old files

Someone who can write to the device's files can put back an older copy of a page or of the whole database file. This is not detected as such on the device. Putting back an older write-ahead log beside a newer database file can damage the database, not only roll it back. Changing or removing a frame of the write-ahead log is not reported either: the database goes back, without an error, to the last commit before that frame, because a frame that fails its check is read as the end of the log, as a frame torn by a crash must be; the next sync brings back the newer data from other devices, if there are any. Putting back the page that holds the device's own write count makes the device take a new device id ([storage.md section 4.5](storage.md#45-a-copied-or-restored-database)), which limits the harm.

When encryption is turned on for an existing database, or its file key changed, the old file is deleted, but its bytes may stay on the disk or in the file system's history, where someone with the disk can read them.

### 5.11 Recovery

Losing every device and the recovery words loses the data that synced. No one can recover it: not the relay operator, not the developer, not CairnDB's maintainers. A database that does not sync is lost if its file key, or its key file, is lost and the app has no other way to unlock it. A backup of the database file must include its key file.

### 5.12 Side channels and traffic analysis

CairnDB uses implementations meant to run in constant time, but does not claim protection against an attacker who can measure power, cache use or timing on the device itself. It does not hide when a device is online or how often it syncs.

### 5.13 What encrypted files still show

Someone with a copy of the files (A3, A7) cannot read content or structure, but sees: the sizes of the database file and its write-ahead log, and when they grow; which pages changed between two copies taken at different times; the write-ahead log's 32-byte header; the key file's fields other than the sealed keys (its version, suite, sequence number, file id, page size, and the number, kinds and settings of its key slots, a passphrase slot's Argon2id settings included); the platform's plain record of the device id and highest write number; and, on the web, the file names that the browser storage pool keeps in clear, and the files' sizes. [encryption.md section 5.9](encryption.md#59-what-stays-visible-on-disk) gives the same list.

Removing a key slot, or changing a passphrase, does not stop someone who kept the old key file and the old secret.

## 6. Out of scope

- Keeping the person's identity or location hidden from the relay (for example through an anonymity network).
- Protecting data in exports the app makes ([data-model.md section 12](data-model.md#12-export-and-import)): an export is plain JSON Lines, and where it goes is the app's choice.
- Denial of service by the relay or the network.
- Access rules inside a shared space (roles, what a viewer may do): phase 4, with its own additions to this document.
