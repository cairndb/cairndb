---
title: Encryption at rest
---

# Encryption at rest

Available from `0.1.0-alpha.1`, in browsers and Node.

**Encryption at rest** keeps a database's file unreadable to anyone who copies it without its secret: a stolen laptop's disk, a backup, or another program that reads the browser profile. Use it when your records hold data that must not be read from the disk.

:::warning Not reviewed yet

The encryption has **not been reviewed by an outside security expert**, and no review is planned for now. Its [specification](https://github.com/cairndb/cairndb/blob/main/spec/encryption.md), its [test vectors](https://github.com/cairndb/cairndb/tree/main/spec/vectors/encryption) and the code are public, for anyone to check, and the vectors were checked by a second implementation built on other libraries. Weigh that before you rely on it.

:::

## Encrypt a database

```ts file=samples/run/encryption.ts region=open
```

Import `encryption` from `cairndb/encryption` and give its result as the `encryption` option of `createDatabase`. The first time, CairnDB creates the database encrypted, and a small **key file** beside it (`shop.cairndb-key` in Node), which holds the database's key locked under your secret. After that, the same option opens it. Every page of the database file is encrypted before it is written, so the records, their history and the schema never reach the disk in the clear (a database encrypted later is another case: see Limits).

Encryption is a separate part of the package. An app that never imports `cairndb/encryption` (or `cairndb/sync` or `cairndb/attachments`, which come in the same build) does not download it: that build adds about 500 KB (gzipped) to what a browser loads.

## Unlock with a key

```ts file=samples/run/encryption.ts region=key
```

A **key** is 32 random bytes that your app keeps elsewhere, for example on your server. Opening with a key is fast. `keyId` is a name for the key, stored in the clear in the key file, so your app can tell its keys apart; give the same `keyId` every time, since another one fails with [`wrongKey`](generated/errors.md#wrong-key).

## Unlock with a key store

```ts file=samples/run/encryption.ts region=keystore
```

A **key store** is where your app keeps secret keys, for example your server, or a password manager your app talks to. CairnDB does not supply one: you write `get` and `put` over the store you use.

When the database is created, CairnDB calls `get(id)`; if the store has no key under that `id`, it makes 32 random bytes and calls `put(id, key)`. So databases given the same `id` share one key. `changeEncryptionKey` with the same `id` gets the same key from the store, so that key still opens the database afterwards: to change the secret, give a new `id`. When the database is opened, CairnDB calls `get(id)`, which gives the 32 bytes back, or `undefined` if the store has none. Both functions may return a promise, and in a browser they run on your page, in a tab in the background too: a store that shows a prompt should wait until `document.visibilityState` is `"visible"`. `id` names the key and is stored in the clear in the key file. `get` is called only if the key file has a place for a key with that `id`. If it gives nothing, the next way is tried, and the open fails with [`keyUnavailable`](generated/errors.md#key-unavailable) if none opens the database. If `get` or `put` throws, the open fails with [`storage`](generated/errors.md#storage), or with the CairnDB error it threw: throw a `KeyUnavailableError` when the person cancels a prompt.

Keep the key apart from the database: a key store that saves it in the same browser profile, such as IndexedDB on your site, protects nothing against a copied profile.

## Unlock with a key that stays on the device

```ts file=samples/types/encryption.ts region=challenge
```

A **challenge** is 32 bytes that CairnDB gives a key that never leaves the device; the key's answer unlocks the database. Your `answer` function gives back 32 bytes that only that key can make from the challenge, the same each time: for example a passkey's PRF output (the WebAuthn PRF extension, with the challenge as its input), or an HMAC-SHA-256 of the challenge made with a browser key your app cannot read. A passkey's signature does not work: it differs each time. In a browser, `answer` runs on your page, so it can show a prompt, before the database opens. `id` names the key and is stored in the clear in the key file. If `answer` throws, or gives back anything but 32 bytes, the next way is tried; if none opens the database, the open fails with [`keyUnavailable`](generated/errors.md#key-unavailable).

## Change the secret, or turn encryption on or off

```ts file=samples/run/encryption.ts region=copies
```

`encryptDatabase`, `decryptDatabase` and `changeEncryptionKey` make an encrypted or plain copy of the database and then put it in its place, so a crash or a closed tab in the middle leaves the database whole, under the old secret or the new one. Use `encryptDatabase` to turn encryption on for a database that already has records. `changeEncryptionKey` encrypts the database under a new key, and only the ways given in its third argument open it afterwards: give your backup way there too. With a key store, a new `id` is needed for a new secret: the same `id` gets the same key from the store, so after a leak of that key give a new `id`. In a browser, give the `name`, and the `folder` and `workerUrl` you gave `createDatabase`, if any. Give a `log` callback to get their log entries.

They need the database closed in every tab or process, or they fail with [`databaseLocked`](generated/errors.md#database-locked). A wrong current secret fails with [`wrongKey`](generated/errors.md#wrong-key) and changes nothing:

```ts file=samples/run/encryption.ts region=wrong
```

## Delete an encrypted database

`deleteDatabase` deletes a closed encrypted database without its secret, and its key file with it. Give it the same location options as `createDatabase`: `name`, and in Node `path`, and `deviceFolder` if you gave one; in a browser, `folder` and `workerUrl` if you gave them. Deleting uses the default build, so its `wasmUrl` is the default build's address. See [deleting a database](core/database.md#delete-a-database).

## Options

The options of `encryption()`. Give at least one way to unlock: `key`, `passphrase`, `challenge`, `keyStore` or `fileKey`. A new database's key file can be unlocked by each one you give (for example a passphrase, and a key kept as a backup); an existing one opens with any of them that its key file has.

Opening tries the ways **in the order you write them** in the object. A `challenge` or a `keyStore` is asked only when its turn comes, so write a challenge last if a key or passphrase you also give should open the database without a prompt. When a way does not open the database, the next one is tried; a key store whose `get` throws ends the open at once. If none opens the database, the open fails with [`storage`](generated/errors.md#storage) if the key file is damaged, else with [`keyUnavailable`](generated/errors.md#key-unavailable) if a challenge or key store could not give its key, and otherwise with [`wrongKey`](generated/errors.md#wrong-key). When a database is created, every way you give but `fileKey` gets a place in its key file, so a challenge or key store that fails makes the create fail.

| Name | Type | Default | What it does |
|---|---|---|---|
| `key` | `Uint8Array` of 32 bytes | none | Unlocks with a key your app keeps. |
| `keyId` | string, at most 1,024 bytes | `""` | A name for `key`, stored in the clear. Give the same one every time. |
| `passphrase` | string, not empty | none | Unlocks with a passphrase a person types. CairnDB makes a key from it slowly (Argon2id), so guessing passphrases is costly: at the default cost, opening takes about a second and 64 MiB of memory. |
| `passphraseCost` | `{ memory, passes, lanes }` | `{ memory: 65536, passes: 3, lanes: 1 }` (64 MiB) | How costly that is, used when a key file is made (by the first open, or by `encryptDatabase` and `changeEncryptionKey`): memory in KiB, from 64 MiB to 1 GiB; passes from 3 to 64; lanes from 1 to 16. A higher cost makes guessing slower, and opening too. Outside these limits is refused with [`invalidValue`](generated/errors.md#invalid-value). |
| `challenge` | `{ id?, answer, answerWhenHidden? }` | none | Unlocks with a key that stays on the device: `answer(challenge)` gives back 32 bytes. `id` (a string or bytes, default empty) is stored in the clear. In a browser, `answer` is called only while the tab is shown, unless `answerWhenHidden` is `true` (default `false`). |
| `keyStore` | `{ id?, get, put }` | none | Unlocks with a key your key store keeps: `put(id, key)` keeps a new database's key, `get(id)` gives it back. If either throws, the open fails with `storage`. `id` (a string or bytes, default empty) is stored in the clear. |
| `wasmUrl` | URL or string | next to the package | The address of the encryption build's WebAssembly file, `dist/wasm/encryption/cairndb_wasm_bg.wasm` in the package. Give it if your bundler or CDN moves the file; see [below](#tell-cairndb-where-the-encryption-build-is). |
| `fileKey` | `Uint8Array` of 32 bytes | none | The key the database itself is encrypted with, which your app keeps: a new database is made with it, and it needs no place in the key file. Use it only if your app already keeps keys safely. A key file is still made beside the database and needed to open it; each other way given beside `fileKey` gets a place in it and opens the database too. |

## Tell CairnDB where the encryption build is

An encrypted database runs on the package's encryption build, a WebAssembly file of its own. The package finds it next to its own JavaScript. If your bundler or CDN moves it, give its address to `encryption`, not to `createDatabase`: `encryption({ passphrase, wasmUrl })`. The `wasmUrl` of `createDatabase` is the default build's, which plain databases, and deleting, use. In Node, give a `file:` URL. Load it only from your own site or a source you trust: a build changed by someone else can read your secrets and records.

## Limits

- **A lost secret is lost data.** CairnDB keeps no copy of your key or passphrase, and nothing can open the database without one. Keep a second way to unlock, or an [export](core/export-import.md), somewhere safe.
- A wrong secret fails with [`wrongKey`](generated/errors.md#wrong-key). An encrypted database opened without the `encryption` option, or without its key file, fails with [`invalidValue`](generated/errors.md#invalid-value).
- Giving `encryption` to a database that already exists unencrypted fails with `invalidValue`: encrypt it first with `encryptDatabase`.
- A database file that [syncs](sync.md) must be encrypted: `createDatabase` with `sync` and no `encryption` fails with [`invalidValue`](generated/errors.md#invalid-value). Give `encryption: false` to keep such a file plain on purpose.
- In a browser, each tab checks its own `encryption` when it opens the database, even while another tab holds it: a wrong secret fails that tab's open with [`wrongKey`](generated/errors.md#wrong-key), and a tab without `encryption` (or with it, for a database that is not encrypted) fails with [`invalidValue`](generated/errors.md#invalid-value). A tab that takes over later asks for nothing again. A tab in the background calls its challenge's `answer` only once it is shown, so its open waits until then; if that tab is the one that holds the database, the other tabs' reads and writes wait too. Give `answerWhenHidden: true` with a challenge whose `answer` shows no prompt, such as one made with a browser key your app cannot read.
- The `encryption` option without the import (an object you wrote yourself) fails with `invalidValue`, naming `cairndb/encryption`.
- `encryption` with `storage: "memory"` fails with `invalidValue`: a database in memory has no file to protect. Browsers without the private file system (OPFS) that CairnDB stores files in keep databases in memory only, so they cannot open an encrypted one.
- It protects the file, not the running app: code in your app's process, or on your site's origin, can open the database as your app does.
- The size of the file, and when it changes, can still be seen.
- After `encryptDatabase` or `changeEncryptionKey`, the old file's bytes may stay on the disk until the system reuses that space: a plain database's records, or the database under its old key. Encrypt a database before it holds sensitive records, and keep an old secret from those who must not read old copies.
- Deleting a file that is neither a database nor an encrypted database with its key file beside it fails with `invalidValue`, and leaves it alone.
- Native programs in Rust have encryption at rest too; the system key store and recovery words are [planned](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md).

## Learn more

- [Glossary](getting-started/glossary.md): the terms these pages use.
- [Security](security.md): what CairnDB protects and what it does not.
- [Encryption, section 5](https://github.com/cairndb/cairndb/blob/main/spec/encryption.md#5-encryption-at-rest): the format of the key file and the encrypted pages, exactly.
- [ADR 0011](https://github.com/cairndb/cairndb/blob/main/decisions/0011-encryption.md): why the encryption is built this way.
