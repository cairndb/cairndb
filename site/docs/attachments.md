---
title: Attachments
description: Keep files, such as photos and documents, with your records, encrypted and synced.
---

# Attachments

An **attachment** is a file kept with a record: a photo of a product, a scan, a PDF. The record stays small and quick to query, and the file's content is stored beside it, encrypted and a piece at a time, so a large file never has to fit in memory.

Use attachments for anything larger than a few kilobytes. For smaller binary values, a [`bytes` field](core/schema.md#write-and-read-typed-values) is enough.

## Put a file on a record

```ts file=samples/run/attachments.ts region=put
```

Two things turn attachments on: `attachments: true` in the collection's schema, and `attachments()` from `cairndb/attachments` when you open the database.

`"photo"` is the **attachment id**, which is unique in its record. Putting another file under the same id replaces the first. Give `undefined` to have CairnDB make an id, which `putAttachment` returns. The record must exist.

In a browser, a file input gives a `File`, which you can put as it is:

```ts file=samples/types/attachments.ts region=browser
```

## Read a file

```ts file=samples/run/attachments.ts region=read
```

With `as: "blob"` you get the whole file as a `Blob`. Without it you get a `ReadableStream`, which needs little memory whatever the file's size; cancel a stream you do not read to its end.

The content is checked as it is read. If it was damaged, the read fails with [`tampered`](generated/errors.md#tampered) before the end.

:::warning A Blob may be written to disk unencrypted

A browser may keep a large `Blob` in its own storage on disk, and that copy is **not encrypted**, even in a database with [encryption at rest](encryption-at-rest.md). For sensitive files, read the stream and keep the content in memory yourself.

:::

**Do not trust a file more than any other file from outside.** Its content and its media type are what the device that put it gave. In a browser, show only the types you expect, such as images in an `<img>`, and offer the rest as downloads: an HTML or SVG file opened from a `blob:` address runs with your page's rights.

## Store a large file

```ts file=samples/run/attachments.ts region=stream
```

The content can be a `Blob`, a `File`, a `Uint8Array`, an `ArrayBuffer`, a `ReadableStream`, or an async iterable of `Uint8Array` such as a Node file stream. A stream also needs its `size` in bytes. If it gives more or less, the put fails with [`invalidValue`](generated/errors.md#invalid-value) and nothing is put.

## List and remove files

```ts file=samples/run/attachments.ts region=list
```

Each file has its `id`, `type`, `size`, `hash` (the SHA-256 of the content) and a `state`:

| `state` | Where the content is |
|---|---|
| `local` | on this device |
| `uploading` | on this device, and not on the relay yet |
| `remote` | not on this device: a read downloads it |
| `unavailable` | it cannot be read; `reason` says [why](attachments/sync.md#when-a-file-cannot-be-had) |

```ts file=samples/run/attachments.ts region=remove
```

A record you read has the same methods, without the key:

```ts file=samples/run/attachments.ts region=record
```

## Put files in a transaction

```ts file=samples/run/attachments.ts region=transaction
```

A [transaction](core/transactions.md) cannot wait for a file to be stored, so store it first. `prepareAttachment` stores the content and gives a **prepared attachment**, which an insert or a transaction then puts on a record.

- Put each one once, in the collection you prepared it for. Otherwise the write fails with [`invalidValue`](generated/errors.md#invalid-value).
- `discardAttachment` removes one you no longer need. Any that was never put is removed when the database opens again.
- In browsers, a prepared attachment is lost if the tab that holds the database closes: prepare it again.

## Sync files between devices

With [sync](sync.md) on, files follow their records to the other devices, encrypted. By default, a device downloads a file when your app first reads it. [Files and sync](attachments/sync.md) shows how to download ahead, wait for a file, and free space.

## Resolve a conflict

Two devices that put different files under one id at the same time make a [conflict](core/conflicts.md), as with a field. The record shows the later file, and both are kept until you choose:

```ts file=samples/run/attachments.ts region=conflict
```

`attachmentConflicts` gives the `versions` of each attachment in conflict, oldest first. Each has a `value` (the file's `type`, `size` and `hash`, or `undefined` if that version removed it), the `device` that wrote it and the `time`. `readAttachment` reads only the version the record shows; to see another one's content, resolve with it first.

`resolveAttachment` takes one of the versions, a prepared attachment, or `null` to remove the attachment. To have the later file always win, set `conflicts: "lastWins"`, as below. `record.inConflict` and `find({ hasConflicts: true })` count attachments too.

## Options

In a collection's schema, `attachments` is `true`, or an object with:

| Name | Type | Default | What it does |
|---|---|---|---|
| `maxSize` | number (bytes) | 64 MiB | The largest file a write on this device may put, up to 4 GiB. Raise it for videos, and [the relay's limits](attachments/sync.md#limits) with it |
| `conflicts` | `"keepBoth"` or `"lastWins"` | `"lastWins"` if that is the collection's or the database's rule, otherwise `"keepBoth"` | What two devices' changes of one attachment become |

`attachments()` takes:

| Name | Type | Default | What it does |
|---|---|---|---|
| `paddingMinimum` | number (bytes) | 4,096 | The smallest size an encrypted file is padded to: a power of two up to 1,048,576. A larger one hides more about the sizes of small files, and takes more space. With `sync`, the larger of this and its own `paddingMinimum` is used |
| `wasmUrl` | URL or string | next to the package | The address of the encryption build's WebAssembly file, if you serve it elsewhere. With `encryption` or `sync` too, give it to `encryption`, or else to `sync`: theirs is used |

`putAttachment` and `prepareAttachment` take `type` (default: the `Blob`'s own, else `application/octet-stream`), `size` and `signal`, which stops the work. `readAttachment` takes `as` and `signal`. With a prepared attachment, `putAttachment` takes only `signal`.

## Limits

- **The key of each file is in the database file.** The content is always encrypted on disk, but without [encryption at rest](encryption-at-rest.md), whoever can read the database file can read the files too. The encryption has [not been reviewed](security.md) by an outside expert.
- **A live query does not run again** when only a record's attachments change, unless the change makes or ends a conflict. Change a field in the same transaction, such as a counter, if a query must notice.
- **[Exports](core/export-import.md) leave attachments out**, and a record's [history](core/records.md#read-a-records-history) lists files but does not keep them: `restore` cannot bring one back.
- These fail with [`invalidValue`](generated/errors.md#invalid-value): a file larger than `maxSize`, an attachment id that is not 1 to 255 bytes long or holds U+0000, and a `type` that is not 3 to 255 printable ASCII characters with a `/`.
- Without `attachments()`, opening a schema that turns attachments on fails with [`notSupported`](generated/errors.md#not-supported). Once a schema has `attachments`, a later version cannot turn it off ([`schemaChangeNotAllowed`](generated/errors.md#schema-change-not-allowed)).
- When the device's storage is full, a put, or a read that must download, fails with [`storageFull`](generated/errors.md#storage-full).
- In browsers, if the tab that holds the database closes while another tab stores a file or reads a stream, that fails with [`storage`](generated/errors.md#storage): do it again. A read still waiting for its download goes on.
- A relay can [keep files in object storage](relay/object-storage.md), such as Amazon S3, instead of on its disk. Devices that use such a storage directly, without a relay, are [planned](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md).

## Learn more

- [Files and sync](attachments/sync.md)
- [Security](security/claims.md#attachments): what the relay sees of a file.
- [Glossary](getting-started/glossary.md)
- [Data model specification, section 4.1](generated/spec/data-model.md#41-attachments)
