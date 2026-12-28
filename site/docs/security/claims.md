---
title: Claims and limits
description: What CairnDB's encryption protects, from whom, and the limits of it, in the threat model's words.
---

# Claims and limits

The full list behind the [Security](../security.md) page: what CairnDB protects, from whom, and what it does not. This page repeats the claims and limits of the [threat model](https://github.com/cairndb/cairndb/blob/main/spec/threat-model.md), sections 4 and 5, in the same words where it can. If the two ever differ, the threat model is right.

The encryption has **not been reviewed by an outside security expert**, and no review is planned for now.

## Who the claims are about

- **The person:** the user of your app, who owns the data on their devices.
- **The app:** your app. It runs on the person's devices and sees all their data in plain form.
- **The relay:** the server that stores and forwards sealed changes: CairnDB's open-source relay, run by you or by anyone you choose.
- **A batch** is a group of one device's changes, sealed and signed together; **the device list** is the signed list of a database's devices; **a snapshot** is a sealed copy of the database a device puts on the relay, for new devices to start from. **Forward secrecy** would mean that a key taken today cannot read what was sealed before; CairnDB does not have it (see below).
- **An unlocked device:** a device on which the database is open, or can be opened without anything the person has to type or present. A phone that was unlocked once since start-up and then locked again counts as unlocked.

The attackers the claims are about:

- the relay's operator, or anyone who takes over the relay;
- the network between devices and the relay;
- a thief with a locked device;
- a thief with an unlocked device, or malware running as the person;
- another program on the same computer;
- script in your web app's origin: a cross-site scripting flaw, a hostile third-party script or browser extension;
- someone with a copy of the files: a backup, a disk image, a copied browser profile;
- a removed device;
- a future attacker with a large quantum computer, using data recorded today;
- a supply-chain attacker: a hostile release of CairnDB, of one of its dependencies, or of your app's code.

## What CairnDB protects

Each claim assumes that the code on the device is genuine and that the algorithms CairnDB uses are not broken.

1. **Content and structure on the relay and the network stay secret.** The relay and the network see sealed batches, sealed keys, sealed snapshots and encrypted attachment files only. They learn the metadata listed [below](#what-the-relay-sees), not your records, their fields or the names of your collections.
2. **The relay cannot forge or change data.** Every batch of changes is signed by a device of the database's device list and sealed with an authenticated cipher. A device refuses a batch whose seal or signature fails, or that a device of the list did not sign, and reports it to the app.
3. **Missing, replayed and swapped batches are noticed.** Batches are numbered without holes per device, and each names the one before it. A device notices a gap, a repeat, a changed batch, and a device list from which an entry it has already seen is missing. It does not notice the newest batches being held back (see [below](#what-the-relay-can-still-do)).
4. **Data recorded today stays secret against a future quantum computer**, as long as either of the two key exchanges CairnDB combines (ML-KEM and X25519) holds, and XChaCha20-Poly1305 holds. Signatures hold as long as Ed25519 or ML-DSA does.
5. **A copied database file cannot be read without its key**, when [encryption at rest](../encryption-at-rest.md) is on: a copy of the file alone, without its key file, cannot be read on any platform; and a copy of both cannot be read when the app unlocks with something the device does not keep (a passphrase, a passkey, a key from your server). A page changed in the database file is detected; a change of its write-ahead log is not (see [below](#old-pages-and-old-files)). A passphrase can be guessed offline by anyone with the key file, at Argon2id's cost per guess.
6. **A removed device cannot read what other devices write after they have learned of its removal**, because the database's key is changed and given only to the devices that remain. Its changes after the removal are set aside by every device that holds the removal, with the writes that depend on them. One exception, only with a relay that takes changes to the device list from removed devices: a reset with the recovery words may then accept changes the removal had cut off. A relay can keep refusing a removal: the device that removed then seals nothing more, so the removed device reads none of its writes, but they wait to be sent until the relay takes the removal or the person gives it up. The limits are [below](#what-a-removed-device-keeps).
7. **A sealed object opens under one key only**, so a device that holds several keys cannot make one object that shows different content to different devices. A device that signs two different batches under the same number is not stopped by this; it is caught when the two meet, and the pair is kept as proof.
8. **Losing devices need not lose data.** While another device of the database still syncs, it holds every record. If every device is lost, or a thief removed them all, the recovery words bring back on a new device what the devices had sent to the relay ([Devices](../sync/devices.md#recover-with-the-words)). The exceptions are a current device that sealed a wrong key for the recovery words, or published a premature or false snapshot (see [An unlocked device](#an-unlocked-device)).
9. **The relay cannot make devices use older or weaker algorithms.** They are never negotiated; the database's set of algorithms is in its signed device list.

## What CairnDB does not protect

These limits hold wherever the claims above are made.

### What the relay sees

The relay sees: each database's random sync id; each device's id, its public keys and the device list; for each batch its device, number, which key of the database sealed it, its algorithm set, padded size and time; which devices were given which keys; for each device's report its device, which key it uses, its sequence and time; for each snapshot its signer, the changes it covers, its size and time, and which devices download it; for each attachment its address, padded size and times, which device uploads it and which devices download it and when (see [Attachments](#attachments)); if the relay keeps files in [object storage](../relay/object-storage.md), that storage's provider sees the same of each attachment, and the sync id of its database, but not which device uploads or downloads it; pairing messages and their sizes; IP addresses and when each device connects. From these it can tell how many devices a database has, when each is used, and roughly how much each writes. Padding hides small size differences, not large ones.

Changes and snapshots are compressed before they are encrypted, so their sizes also depend a little on how much the text in them repeats. This gives a way to guess a secret only to someone who sees the sizes, and whose own text the app writes into the same database beside that secret, again and again. An app like that can [turn compression off](../sync/options.md#when-to-turn-compression-off). Files are not compressed. The details are in the [threat model, section 5.15](https://github.com/cairndb/cairndb/blob/main/spec/threat-model.md#515-what-compression-shows).

Device keys are made per database, so the relay cannot link two databases by a device's keys. It can still link the databases of one person, because each device list's first entry names the keys made from the person's recovery words, and the databases that one device syncs over one connection. [Run a relay](../relay.md#what-the-relay-sees) lists what the relay program keeps.

### What the relay can still do

- **Withhold or delay** data: a device cannot know about batches it was never told of. It notices only when it compares state with another device of the database.
- **Show different devices different histories**: noticed only when the devices compare state.
- **Refuse service**, delete data or lose it. Each device keeps its own full copy of the records, so the relay losing data does not lose the person's records while a device holds them.
- **Claim that it lost changes.** Each device then seals its own changes again under the current key and sends them, less and less often if the relay goes on. New changes wait until the relay has them. Working with a removed device that kept an old key, the relay can also keep a device's last changes from the others this way. The app is told with the notices `batchConflict` and [`batchesLeftOut`](../sync/devices.md#changes-that-were-left-out).
- **Hand out the wrong public keys** when a device is added by a typed code instead of a scanned one, if the person does not compare the short code both devices show. If the new device skips the comparison, the relay can also take the other device's place and make the new device join a database the relay made, whose keys it holds: it then reads what the new device writes there.
- **Hold back a removal or a key change** from other devices, working with a removed device, so that they keep sealing under the old key, which the removed device can read. This is noticed only when devices compare their device lists.
- **Make devices change keys again and again**, working with a removed device that kept an old key: each round makes a device report `batchConflict`, make new keys and remove its old entry in the list. A relay **alone** can do it too, with bytes that nobody can read. Then a device makes new keys at most 3 times in 24 hours. If the relay goes on, that device's changes wait. If someone had copied the app's files to another machine without the device noticing, that copy is removed with the old entry, and must be [added again](../sync/devices.md#add-a-device).
- **Hold back the reports devices send about what they hold.** Devices find different device lists by reading each other's reports, so a relay that hides reports also hides that. Without reports, no new snapshot is made, so the relay deletes nothing more.
- **Let a removed device or a thief go on** when the relay does not refuse them. A thief with one of the person's devices, or a removed device that kept its keys, can then remove the person's other devices, until a device that is still in the list, or one [recovered with the words](../sync/devices.md#after-a-theft), resets it with the recovery words. The reset brings back the writes those removals set aside, as far as the relay still has them, and nothing the thief signed after its own removal counts. The devices that were removed are paired again as new ones.

### An unlocked device

On an unlocked device, CairnDB protects nothing that the app can see. Malware running as the person, or a thief who gets the device while it is unlocked, can read all data and use every key the device holds, including every key of the database it has. Removing the device later protects only what is written after the removal. They can also remove the person's other devices first, and then keep the database; [Devices](../sync/devices.md#two-removals-at-once) says what the person can do. A removal they make while their device is still in the list can also set aside changes the removed device had already sent. A reset with the recovery words brings those back, as long as it does not keep the thief's device and the relay still has them, which is 90 days. What the removed device had not sent comes back only from an [export](../sync/devices.md#remove-a-device): make one before you pair it again. They cannot stop their own device from being removed.

While the device is current, such an attacker can also make another device wait: they put bytes that nobody can read where its next changes belong on the relay. It takes new keys and sends them again, at most 3 times in 24 hours. After that its changes wait until you remove the attacker's device, or until those 24 hours are over. With bytes that the person's devices can read, they can do this again and again, without help from the relay: the device reports `batchConflict` and takes new keys each time. Each time also uses up two of the 10,000 entries that the relay allows in a database's device list. When none are left, only the recovery words can add a device. You can always remove the attacker's device, and that ends it. Nothing is lost.

They can also give a device that joins, or starts again from a snapshot, a false history in other devices' names, push every device's clock forward so that time no longer orders writes, seal a wrong key for the recovery words, so that the words do not open what is written under that key, keep another device from getting a key on the relay, so that it cannot read what is written under that key until you pair it again, and cancel other devices' uploads. The details are in the [threat model, section 5.3](https://github.com/cairndb/cairndb/blob/main/spec/threat-model.md#53-an-unlocked-device).

If your app keeps the recovery words on the device, a thief who takes it holds the person's identity and can reset the device list whenever they like; nothing takes that back. The way out is to [start over](../sync/devices.md#start-over) under new words.

### Other programs and the operating system

On Linux and macOS, where the file system has such permissions and the files are the user's own, CairnDB makes the database's files and the device folder readable by their owner only, which protects them from other users of the computer, not from other programs run by the same user. The folder that holds the database is left as your app made it. On Windows, they keep the permissions of the folder they are in. CairnDB does not protect against an operating system, or an administrator, that is hostile. In Node, the [device folder](../platforms/node.md#the-device-folder) holds this device's sync keys, unsealed unless you give `deviceKeysKey`.

### The web

- **Script in your site's origin can read everything.** It can ask CairnDB's Worker for data just as your app does. No CairnDB setting prevents this; your app's defences against cross-site scripting, and what scripts it loads, decide it.
- **A key kept in the browser protects little.** A challenge or key store whose key lives in the same browser profile, and the browser's own key that seals the sync device keys when you give no `deviceKeysKey`, let someone with the whole profile or the disk open what they protect. Only an unlock the browser does not keep (a passphrase, a passkey, a key from your server) protects the database file.
- **The web app's code comes from a server each time it loads.** A hostile or taken-over server can serve code that reads the data or takes the keys.
- **The browser can delete the data** under storage pressure or after a while without a visit, unless the site has persistent storage. With sync, a person gets it back by pairing the browser again from another device that still syncs, except changes that had not been sent yet. If this was the only device, the recovery words bring back what it had sent. Without sync, it is lost.

### The app, its developer, and the supply chain

The app sees all data in plain form; CairnDB cannot protect data from the app that uses it, or from the developer who controls the app's code or its releases. Nor does it protect against a hostile release of CairnDB or of its dependencies.

### What a removed device keeps

A removed device keeps everything it read before the removal and every key of the database it had (the key changes at each removal; each key is kept for the changes sealed under it). With the relay's help it can still get old batches, and read them. Removal does not take back what was already shared. In addition:

- a device that is offline when the removal is made goes on sealing under the old key until it learns of it, and what it writes meanwhile can be read by the removed device;
- a thief with an unlocked device can add a device of their own before the stolen one is removed; that device stays until the person removes it too (removing a device returns the devices it added, so your app can offer to remove them);
- writes that other devices made after seeing the removed device's late changes are set aside with them, and your app is given the list;
- a removed device can go on signing entries of the device list as if it had not learned of its removal, and a relay may pass them on. A relay that works as it should refuses them. They never get it accepted again, but until the person resets the device list with the recovery words they can set aside the writes of your other devices, and remove devices, among them ones the removed device had added itself. Your app is told that a reset is advised;
- attachment files your devices no longer needed, and asked the relay to delete, are still deleted after the grace period if a later removal brings them back into use: the attachment then shows as unavailable. Nothing is read wrong, and the loss shows, but the file is not recovered: your devices let their copies go once the relay marked it.

### No forward secrecy

Each key of the database protects every batch sealed under it. Someone who obtains one key, from a device, or from the relay together with a device's own key, can read every batch sealed under it, past and future, until the key is changed (at a removal, a reset, or after a `batchConflict`). There are two cases in which older changes are sealed again under the current key: in a snapshot, and when a relay [lost changes](../relay/operate.md#what-a-restore-brings-back) and the device that made them sends them again. Someone who gets only the current key can then read those too.

The same holds for [attachments](../attachments.md). Each attachment's own key stays for good in the batch that put it, sealed under the database's key of that time, and a relay may keep an attachment's encrypted content after it was asked to delete it. So whoever later obtains that key of the database, or an unlocked device, can read every attachment ever put under it, removed ones included.

### Content from current devices

A current device can write anything, including well-formed nonsense. The relay cannot check content it cannot read. Signatures say who wrote a batch, not that what it says is true. A device whose keys are misused can also sign two different batches under the same number and send each to different devices; they disagree until the two batches meet, and the pair is then kept and reported as proof.

### Old pages and old files

Someone who can write to the device's files can put back an older copy of a page or of the whole database file. This is not detected as such on the device. Putting back an older write-ahead log beside a newer database file can damage the database, not only roll it back. Changing or removing part of the write-ahead log is not reported either: the database goes back, without an error, to the last commit before it; the next sync brings back the newer data from other devices, if there are any.

When encryption is turned on for an existing database, or its key changed, the old file is deleted, but its bytes may stay on the disk, where someone with the disk can read them.

If a whole machine was copied, both copies use the same keys. When the relay is then [put back to an older backup](../relay/operate.md#what-a-restore-brings-back), and the other copy writes first, three things can go wrong. The error `relayLostData` can go away after a restart though changes are still missing on the relay. And changes that had not been sent when the machine was copied, and of which only a part was sent before the restore, can count twice on a device that joins later. Changes can also count twice on a device that is already there. That happens if this device sent them just before the restore, the other device got them, and the relay's answer never came back. This device then shows the notice `equivocation`, but no error.

### Recovery

If the words are lost or stolen but one honest device is left, [start over](../sync/devices.md#start-over) on it. The old words, keys and devices can neither read nor write the new database. It does not undo what a thief read, or wrote before their removal. Attachments keep their keys and addresses, so a relay that holds both databases can link them, and a thief who has the old records can open an old attachment that a relay gives them.

Losing every device and the recovery words loses the data that synced. No one can recover it: not the relay operator, not you, not CairnDB's maintainers. With the words, a new device gets back what the relay holds: not changes that a lost device never sent, and nothing if the relay's own data is gone. A database that does not sync is lost if its key, or its key file, is lost and your app has no other way to unlock it. A backup of the database file must include its key file.

### Side channels and traffic

CairnDB uses implementations meant to run in constant time, but does not claim protection against an attacker who can measure power, cache use or timing on the device itself. It does not hide when a device is online or how often it syncs.

### What encrypted files still show

Someone with a copy of the files cannot read content or structure, but sees: the sizes of the database file and its write-ahead log, and when they grow; which pages changed between two copies taken at different times; the write-ahead log's 32-byte header; the key file's fields other than the sealed keys (its version, algorithm set, sequence number, file id and page size, and the number, kinds, ids and settings of its ways to unlock, a passphrase's Argon2id settings and salt included); the plain record of the device id and highest write number; and on the web, the file names the browser keeps in clear, and the files' sizes. Removing a way to unlock, or changing a passphrase, does not stop someone who kept the old key file and the old secret.

### Pairing

- **A scanned code can be raced.** Anyone who sees the code a device shows, within its lifetime (10 minutes at most), can try to join first with keys of their own. Both apps get the joining device's fingerprint; an app that shows at least its first 16 digits on both screens, for the person to compare before confirming, stops this. An app that confirms at once does not, and fewer digits can be matched by someone who works with the relay and tries many keys.
- **A typed code** is short, so the person compares a six-digit code on both devices before the new device is added; a relay in the middle gets one guess in a million. An app that skips the comparison lets the relay add keys of its own; one that skips it on the new device lets the relay make the new device join a database the relay made (see [What the relay can still do](#what-the-relay-can-still-do)).

### Attachments

[Attachments](../attachments.md) are files kept with records. Their content is encrypted before it leaves the device, but:

- the relay sees each attachment's address, padded size and times, which device uploads it, and which devices download it and when, and which device asks to delete it and when. A device that downloads an attachment only when a read asks for it shows when it is opened; two devices downloading one address show that they read the same attachment; and an upload just after a batch shows that this batch names it. With `attachmentDownload` `"all"`, devices download everything ahead, which hides when attachments are opened.
- devices download content when a read asks for it, unless `attachmentDownload` says to fetch it before, so content no device holds is lost with the relay, and devices do not put lost content back yet.
- a device can ask the relay to delete content; the relay keeps it for its grace period (30 days by default) and drops the request if that device is removed first. A removed attachment is not proof that its content is gone: a relay that misbehaves can keep it, and each attachment's key stays in the sealed batch that put it (see [No forward secrecy](#no-forward-secrecy)). See also the attachment line in "What a removed device keeps".
- a file and its media type are what the device that put it gave: CairnDB checks that they arrived unchanged, not that they are safe. Treat them as any file from outside (see [Attachments](../attachments.md#read-a-file)).

### Out of scope

Hiding the person's identity or location from the relay; protecting data in exports your app makes (an export is plain JSON Lines); denial of service by the relay or the network.

## Learn more

- [Security](../security.md): the short version, and how to report a problem.
- [Glossary](../getting-started/glossary.md)
- [Threat model](https://github.com/cairndb/cairndb/blob/main/spec/threat-model.md)
