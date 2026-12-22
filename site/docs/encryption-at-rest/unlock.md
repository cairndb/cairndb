---
title: Ways to unlock
description: Unlock an encrypted database with a passphrase, a key, a key store or a passkey, with every option.
---

# Ways to unlock

Give [`encryption()`](../encryption-at-rest.md) at least one way to unlock the database. A new database can be opened by each one you give; an existing one opens with any of them that its key file has.

## With a passphrase

```ts file=samples/run/encryption.ts region=open
```

CairnDB makes a key from the passphrase slowly on purpose (with Argon2id), so that guessing is costly. At the default cost, opening takes about a second and 64 MiB of memory. Raise `passphraseCost` to make guessing, and opening, slower.

Anyone who has the key file can guess passphrases on their own computer, so a short or common one protects little.

## With a key

```ts file=samples/run/encryption.ts region=key
```

A **key** is 32 random bytes that your app keeps elsewhere, for example on your server. Opening is fast. `keyId` is a name for the key, stored in the clear, so that your app can tell its keys apart. Give the same one every time: another one fails with [`wrongKey`](../generated/errors.md#wrong-key).

## With a key store

```ts file=samples/run/encryption.ts region=keystore
```

A **key store** is where your app keeps secrets, such as your server or a password manager your app talks to. You write two functions over it:

- `put(id, key)` is called when the database is created, or its key changed, and the store has no key under that `id`. CairnDB makes the key.
- `get(id)` is called at each open. It gives the 32 bytes back, or `undefined`. Both may return a promise.

The rest you need to know:

- Databases given the same `id` share one key. To change the secret, for example after a leak, give `changeEncryptionKey` a **new** `id`: the same one would get the same key again.
- If `get` gives nothing, the next way is tried. If it throws, the open fails with [`storage`](../generated/errors.md#storage), or with the CairnDB error you threw: throw a `KeyUnavailableError` when the person cancels a prompt.
- In a browser, both run on your page, also while its tab is in the background. A store that shows a prompt should wait until `document.visibilityState` is `"visible"`.
- `get` is called only if the key file has a place for a key with that `id`. The `id` is stored in the clear.

## With a passkey, or another key that stays on the device

```ts file=samples/types/encryption.ts region=challenge
```

Some keys never leave the device, so your app cannot read them, only ask them. CairnDB makes a **challenge** of 32 bytes, and your `answer` function gives back the 32 bytes that only that key can make from it, the same each time. Two things work:

- a **passkey's PRF output** (the WebAuthn PRF extension, with the challenge as its input);
- an **HMAC-SHA-256** of the challenge, made with a browser key your app cannot read.

A passkey's signature does not work, because it differs each time.

In a browser, `answer` runs on your page before the database opens, so it can show a prompt. If it throws, or gives anything but 32 bytes, the next way is tried.

## With several ways

Opening tries the ways **in the order you write them**. A challenge or a key store is asked only when its turn comes, so write a passkey last if a key should open the database without a prompt.

If none opens the database, the open fails with the first of these that fits:

| Error | When |
|---|---|
| [`storage`](../generated/errors.md#storage) | the key file is damaged |
| [`keyUnavailable`](../generated/errors.md#key-unavailable) | a challenge or key store could not give its key |
| [`wrongKey`](../generated/errors.md#wrong-key) | otherwise |

A key store whose `get` throws ends the open at once. When a database is **created**, every way must work, since each gets its place in the key file.

## In several tabs

In a browser, each tab checks its own `encryption` when it opens the database, even while another tab holds it. A wrong secret fails that tab's open, and a tab without `encryption` fails with [`invalidValue`](../generated/errors.md#invalid-value). A tab that takes over later asks for nothing again.

A tab in the background calls a challenge's `answer` only once it is shown, so its open waits until then. If that tab holds the database, the other tabs' reads and writes wait too. If your `answer` shows no prompt, give `answerWhenHidden: true`.

## Options

| Name | Type | Default | What it does |
|---|---|---|---|
| `passphrase` | string, not empty | none | Unlocks with a passphrase a person types |
| `passphraseCost` | `{ memory, passes, lanes }` | `{ memory: 65536, passes: 3, lanes: 1 }` | How costly making a key from the passphrase is: `memory` in KiB, from 64 MiB to 1 GiB; `passes` from 3 to 64; `lanes` from 1 to 16. Used when a key file is made: by the first open, `encryptDatabase` and `changeEncryptionKey`. Outside the limits fails with [`invalidValue`](../generated/errors.md#invalid-value) |
| `key` | `Uint8Array` of 32 bytes | none | Unlocks with a key your app keeps |
| `keyId` | string, at most 1,024 bytes | `""` | A name for `key`, stored in the clear |
| `keyStore` | `{ id?, get, put }` | none | Unlocks with a key your key store keeps. `id`: a string or bytes, default empty |
| `challenge` | `{ id?, answer, answerWhenHidden? }` | none | Unlocks with a key that stays on the device. `id`: a string or bytes, default empty, stored in the clear. `answerWhenHidden`: call `answer` while the tab is hidden too, default `false` |
| `fileKey` | `Uint8Array` of 32 bytes | none | The key the database file itself is encrypted with, kept by your app. Use it only if your app already keeps keys safely. It gets no place in the key file, which is still made and needed to open the database. Each other way you give beside it gets a place there and opens the database too |
| `wasmUrl` | URL or string | next to the package | The address of the encryption build's WebAssembly file, as below |

## Tell CairnDB where the encryption build is

An encrypted database runs on a WebAssembly file of its own, `dist/wasm/encryption/cairndb_wasm_bg.wasm` in the package. CairnDB finds it next to its own JavaScript. If your bundler or CDN moves it, give its address here: `encryption({ passphrase, wasmUrl })`. In Node, give a `file:` URL.

The `wasmUrl` of `createDatabase` is another file: the default build, which plain databases, and deleting, use.

Load it only from your own site or a source you trust: a build changed by someone else can read your secrets and records.

## Learn more

- [Encryption at rest](../encryption-at-rest.md)
- [Glossary](../getting-started/glossary.md)
