---
title: Security
description: What CairnDB protects, what it does not, and how to report a security problem.
---

# Security

This page says in short what CairnDB protects, what it does not, and what is left to your app. [Claims and limits](security/claims.md) is the full list, and the [threat model](https://github.com/cairndb/cairndb/blob/main/spec/threat-model.md) the exact one.

:::warning Not reviewed yet

The encryption has **not been reviewed by an outside security expert**, and no review is planned for now. Its design is public so that anyone can check it: the [encryption](https://github.com/cairndb/cairndb/blob/main/spec/encryption.md) and [sync](https://github.com/cairndb/cairndb/blob/main/spec/sync.md) specifications, the threat model, and the [test vectors](https://github.com/cairndb/cairndb/tree/main/spec/vectors). Weigh that before you rely on it.

:::

## Who can read what

| Who | Can read your users' records? |
|---|---|
| Whoever runs the **relay**, or takes it over | **No.** They see [who, when and how much](relay.md#what-the-relay-sees). They can also delay, lose or refuse data |
| Someone on the **network** | **No.** They see that a device syncs, when, and how much |
| Someone who **copies the database file** | **Not** with [encryption at rest](encryption-at-rest.md), without its secret. **Yes** without it |
| A device you **removed** | What was written before, **yes**, also what it had not read yet if the relay helps it. What others write after they learn of the removal, **no** |
| Someone with an **unlocked device**, or malware on it | **Yes**, everything |
| **Script on your site's origin** | **Yes**, everything |
| **Your app** and its developer | **Yes**, everything |

These answers assume that the code on the device is genuine and that the algorithms CairnDB uses are not broken.

## What encrypted sync gives you

- **Sealed and signed.** Each change is encrypted and signed on the device. A device refuses a change that was altered, or that no device of the database signed.
- **Gaps are noticed.** A device notices missing, repeated and swapped changes. It cannot notice the newest ones being held back.
- **Made for later, too.** Data recorded today stays secret against a future quantum computer, as long as either of the two key exchanges CairnDB combines holds.
- **No weaker mode.** The relay cannot make devices use older or weaker algorithms.

## What it does not give you

- **It does not hide activity.** The relay sees how many devices a database has, when each connects, and the sizes and times of what they send.
- **It depends on the comparison when you add a device.** An app that skips it can let the relay, or someone who saw the code, in: see [Add a device](sync/devices.md#add-a-device).
- **It has no forward secrecy.** A key taken today also reads what was sealed under it before.
- **It cannot take back what was shared.** A removed device keeps what it read and the keys it had. With a relay that works with it, it can go on longer than you expect: see [What removing does not do](sync/devices.md#what-removing-does-not-do).
- **It cannot bring back what was never sent, or what no one has the words for.** If every device is lost, the [recovery words](sync/devices.md#recover-with-the-words) bring back what the devices had sent to the relay. Without the words, no one can.
- **It does not judge content.** A device of the database can write anything, and a [file](attachments.md) from it is as untrusted as any file from outside.

## In the browser

- **Script on your site's origin can read everything.** It can ask for data as your app does. No CairnDB setting prevents this: your defences against cross-site scripting, and the scripts you load, decide it.
- **A key kept in the browser protects little.** Someone who copies the whole browser profile gets the key with the database. That holds for a key your site stores, and for the browser's own key that seals the device's sync keys unless you give `deviceKeysKey`. Only an unlock the browser does not keep (a passphrase, a passkey, a key from your server) protects the file.
- **Your app's code comes from a server each time it loads.** A hostile or taken-over server can send code that reads the data.
- **The browser can delete the data** when space runs short or after a while without a visit, unless the site has persistent storage. With sync, you get it back by pairing this browser again from another device that still syncs, except changes that had not been sent yet. If this was the only device, the [recovery words](sync/devices.md#recover-with-the-words) bring back what it had sent. Without sync, it is lost.

## In Node

The [device folder](platforms/node.md#the-device-folder) holds the device's sync keys, **unsealed unless you give `deviceKeysKey`**: see [Protect a device's keys](sync/devices.md#protect-a-devices-keys). On Linux and macOS, CairnDB makes its files readable by their owner only. That stops other users of the computer, not other programs of the same user.

## Without sync

A database that does not sync has no relay to worry about. What holds:

- **Every write is checked** against the schema before it is stored.
- **A transaction is stored whole or not at all**, also when the app or the device stops in the middle.
- **A copied or restored database file is noticed**, so that it never reuses the numbers the original gave its changes. One restored together with its device folder is not: see [Copied databases](core/copied-databases.md#fix-a-copy-that-was-not-noticed).
- **[Logs](core/events-and-logs.md) hold no record data** unless you turn it on.

What does not: **there is no access control**, so any code in your app's process or on your site's origin can open the database; and **its file is plain** unless you turn on [encryption at rest](encryption-at-rest.md). A database file that syncs must be encrypted, or plain only when you say so with `encryption: false`.

## Report a vulnerability

Report security problems **privately**, with GitHub's "Report a vulnerability" button on the repository's Security tab. Do not open a public issue, discussion or pull request. Say what is affected, how to reproduce it, and what an attacker could do with it.

You will get an answer within 7 days. Once a fix is released, the report is published as a security advisory, with credit to you if you want it. The full policy is in [SECURITY.md](https://github.com/cairndb/cairndb/blob/main/SECURITY.md).

## Learn more

- [Claims and limits](security/claims.md): every claim, and the limits in full.
- [Encryption at rest](encryption-at-rest.md) and [Sync](sync.md)
- [Glossary](getting-started/glossary.md)
- [ADR 0011](https://github.com/cairndb/cairndb/blob/main/decisions/0011-encryption.md): why the encryption is built this way.
