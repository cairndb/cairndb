---
title: Encryption at rest
description: Keep the database file unreadable to anyone who copies it without its secret.
---

# Encryption at rest

**Encryption at rest** keeps a database's file unreadable to anyone who copies it without its secret: from a stolen laptop's disk, a backup, or a copied browser profile. Your app works as before; only the way you open the database changes.

:::warning Not reviewed yet

The encryption has **not been reviewed by an outside security expert**, and no review is planned for now. Its [specification](https://github.com/cairndb/cairndb/blob/main/spec/encryption.md), [test vectors](https://github.com/cairndb/cairndb/tree/main/spec/vectors/encryption) and code are public, for anyone to check. Weigh that before you rely on it.

:::

## Encrypt a database

```ts file=samples/run/encryption.ts region=open
```

The first time, this creates the database encrypted. After that, the same option opens it. CairnDB never writes records, their history or the schema to the disk in the clear.

To encrypt a database that already has records, use [`encryptDatabase`](#turn-encryption-on-or-off) instead.

## How it works

![Your secret, a passphrase, a key or a passkey, opens the key file. The key file holds the key of the database file, locked. That key opens the database file, whose every page is encrypted.](img/unlock.svg)

CairnDB encrypts every page of the database file with a random key. It keeps that key in a small **key file** beside the database (`shop.cairndb-key` in Node), locked under your secret. The database needs both files to open, so back up and move them together.

One key file can hold several locks. Give two secrets when you create the database, for example a passphrase and a backup key, and either opens it.

## Choose how to unlock

| Give | The secret is | Choose it when |
|---|---|---|
| [`passphrase`](encryption-at-rest/unlock.md#with-a-passphrase) | words the person types | the person should be the only one who can open it |
| [`key`](encryption-at-rest/unlock.md#with-a-key) | 32 bytes your app keeps, for example on your server | the database should open without asking |
| [`keyStore`](encryption-at-rest/unlock.md#with-a-key-store) | a key that CairnDB makes and your key store keeps | you already have a place for secrets |
| [`challenge`](encryption-at-rest/unlock.md#with-a-passkey-or-another-key-that-stays-on-the-device) | a passkey, or another key that never leaves the device | the person should unlock with their finger or face |

:::warning Keep the secret away from the database

In a browser, a key saved on your site, such as in IndexedDB, protects nothing against someone who copies the whole profile: they get both. Only a secret the browser does not keep protects the file: a passphrase, a passkey, or a key from your server.

:::

## Change the secret

```ts file=samples/run/encryption.ts region=change
```

`changeEncryptionKey` encrypts the database under a new key. Afterwards only the ways given in its third argument open it, so give your backup way there too.

## Turn encryption on or off

```ts file=samples/run/encryption.ts region=on-off
```

These calls, and `changeEncryptionKey`, make a new copy of the database and then put it in place, so a crash in the middle leaves the database whole, under the old secret or the new one: if one does not open it, try the other.

- The database must be closed in every tab and process. Otherwise they fail with [`databaseLocked`](generated/errors.md#database-locked).
- A wrong current secret fails with [`wrongKey`](generated/errors.md#wrong-key) and changes nothing.
- In Node, `encryptDatabase` keeps a key file that another database left there, and so does making a new encrypted database there: the key file gets a new name, ending in `.replaced-1` or the next free number, and is logged as `keyFileReplaced`.
- In a browser, give the `name`, and the `folder` and `workerUrl` you gave `createDatabase`, if any. Give a `log` callback to get their log entries.

## Handle a wrong secret

```ts file=samples/run/encryption.ts region=wrong
```

## Delete an encrypted database

`deleteDatabase` deletes a closed encrypted database and its key file, and does not need the secret. A key file beside an unencrypted database, or left where a database was moved away, stays: the moved database needs it. See [Delete a database](core/database.md#delete-a-database).

## Limits

- **A lost secret is lost data.** CairnDB keeps no copy of your key or passphrase, and nothing opens the database without one. Keep a second way to unlock, or an [export](core/export-import.md), somewhere safe.
- **It protects the file, not the running app.** Code in your app's process, or on your site's origin, can open the database as your app does.
- **The old file's bytes may stay on the disk** after `encryptDatabase` or `changeEncryptionKey`, until the system reuses the space. Encrypt a database before it holds sensitive records, and keep an old secret from those who must not read old copies.
- The size of the file, and when it changes, can still be seen.
- **Someone who can write to the files can take the database back.** A changed page is reported, but an older copy of the file, or a write-ahead log (the file of recent changes) that was changed or cut short, is not: see [Old pages and old files](security/claims.md#old-pages-and-old-files).
- An attachment read as a `Blob` may be written to the disk by the browser itself: see [Attachments](attachments.md#read-a-file).
- Giving `encryption` to a database that exists unencrypted, or opening an encrypted one without `encryption` or without its key file, fails with [`invalidValue`](generated/errors.md#invalid-value). So does an `encryption` object you wrote yourself instead of taking it from `encryption()`.
- A database in memory has no file to protect: `encryption` with `storage: "memory"` fails with `invalidValue`. A browser without the private file system (OPFS) can keep databases in memory only, so it cannot open an encrypted one.
- In browsers, each tab gives its own `encryption`, even while another tab holds the database: see [Unlock in several tabs](encryption-at-rest/unlock.md#in-several-tabs).
- Encryption is a separate part of the package. An app that imports it downloads about 560 KB more (gzipped); [sync](sync.md) and [attachments](attachments.md) use the same part.
- In native Rust programs, encryption at rest works too; unlocking with the system's key store or the recovery words is [planned](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md).

## Learn more

- [Ways to unlock](encryption-at-rest/unlock.md): each way in full, and every option.
- [Security](security.md): what CairnDB protects and what it does not.
- [Glossary](getting-started/glossary.md)
- [Encryption specification, section 5](https://github.com/cairndb/cairndb/blob/main/spec/encryption.md#5-encryption-at-rest), and [why it is built this way](https://github.com/cairndb/cairndb/blob/main/decisions/0011-encryption.md)
