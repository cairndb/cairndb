---
title: Attachments
---

# Attachments

Available from `0.1.0-alpha.1`, in Node and browsers.

An **attachment** is a file kept with a record: a photo, a scan, a document. The record stays small, and the file's content is encrypted and stored beside it, a piece at a time, so a large file need not fit in memory. Use attachments in place of a `bytes` field for anything larger than a few kilobytes, or that not every device needs.

## Put a file on a record

```ts file=samples/run/attachments.ts region=put
```

Two things turn attachments on: `attachments: true` in the collection's schema, and `attachments()` from `cairndb/attachments` as an option of `createDatabase`. The import loads the build of CairnDB that can encrypt, the same one [encryption](encryption-at-rest.md) and [sync](sync.md) load. Without the option, a schema that turns attachments on fails with [`notSupported`](generated/errors.md#not-supported).

`putAttachment` takes the record's key, an **attachment id** and the content. The id is unique in the record; a second put with the same id replaces the file. Give `undefined` as the id to have CairnDB make one, which `putAttachment` returns. The record must exist.

In a browser, a file input gives a `File`, which `putAttachment` takes as it is:

```ts file=samples/types/attachments.ts region=browser
```

:::warning Not reviewed yet

Files are encrypted with the same code as [sync](sync.md), which has **not been reviewed by an outside security expert**. See [Security](security.md).

:::

## Read a file

```ts file=samples/run/attachments.ts region=read
```

`as: "blob"` gives the whole file as a `Blob`, with its media type. Without it, `readAttachment` gives a `ReadableStream`, which takes little memory for a file of any size. The content is checked as it is read: if it was damaged, the read fails with [`tampered`](generated/errors.md#tampered) before the end.

:::warning A `Blob` may be written to disk unencrypted

A browser may keep a large `Blob` in its own storage on disk, not in memory, and that copy is **not encrypted**, even in a database with [encryption at rest](encryption-at-rest.md). For sensitive files, read the stream and keep the content in memory yourself.

:::

Cancel a stream you do not read to its end.

A file and its media type are what the device that put it gave. Treat them as any file from outside: in a browser, open only the types you expect, such as images in an `<img>`, and offer the rest as downloads. An HTML or SVG file opened from a `blob:` address runs with your page's rights.

## Stream a large file

```ts file=samples/run/attachments.ts region=stream
```

The content can be a `Blob`, a `File`, a `Uint8Array`, an `ArrayBuffer`, a `ReadableStream` or an async iterable of `Uint8Array`, such as a Node file stream. A stream needs its `size` in bytes, which is checked before the content is read. If the stream then gives more or less, the put fails with [`invalidValue`](generated/errors.md#invalid-value) and nothing is put.

## List and remove files

```ts file=samples/run/attachments.ts region=list
```

`attachments` gives each file's `id`, `type`, `size`, `hash` (the SHA-256 of the content) and `state`, which says where the content is:

| `state` | Meaning |
|---|---|
| `local` | On this device |
| `uploading` | On this device, and not on the relay yet |
| `remote` | Not on this device: a read downloads it |
| `unavailable` | It cannot be read. `reason` says why: `notFound` (the relay does not have it, or not yet), `noStore` (it is on another device, and files do not sync) or `tampered` |

```ts file=samples/run/attachments.ts region=remove
```

A record read from the database has the same methods, without the key:

```ts file=samples/run/attachments.ts region=record
```

## Put files in a transaction

```ts file=samples/run/attachments.ts region=transaction
```

A transaction cannot wait for a file to be stored, so store it first: `prepareAttachment` stores the content and returns a **prepared attachment**, which an insert or a transaction then puts. Each is put once, in the collection it was prepared for; otherwise the write fails with [`invalidValue`](generated/errors.md#invalid-value). `discardAttachment` removes one you no longer need; any that was never put is removed when the database opens again. In browsers, a prepared attachment is lost if the tab that holds the database closes: prepare it again.

## Sync files between devices

```ts file=samples/types/attachments.ts region=sync
```

With [sync](sync.md), records go to the other devices first, and files follow through the relay, encrypted on the device with keys the relay never sees. A device downloads a file when your app reads it, or before, as `attachmentDownload` says. The relay cannot read a file, but it sees which device uploads it and which devices download it, and when. If a device downloads a file only when your app reads it, the relay learns when the file is opened; with `attachmentDownload` `"all"`, devices download every file ahead, which hides that. [Security](security.md#attachments) lists what the relay sees and what the encryption does not protect.

```ts file=samples/types/attachments.ts region=wait
```

`readAttachment` waits while the file downloads. Give a `signal` to stop waiting: the read then fails with the signal's reason. If the file cannot be had, it fails with [`attachmentUnavailable`](generated/errors.md#attachment-unavailable), and `error.reason` says why:

- `offline`: sync is off, or the relay cannot be reached. The download is tried again later.
- `notFound`: the relay does not have the file. The device that put it may not have uploaded it yet, so read again later. With `attachmentDownload` `"all"` or `upTo`, it also comes without a read: the device asks again after a minute, then less and less often, at the least every hour (`attachmentRetryMax`). `syncNow` asks at once. If the relay sent bytes that were not the file's, the device waits an hour, then twice as long each time, and `syncNow` does not ask sooner, so that a faulty relay does not use up your users' data. A read always asks at once.
- `noStore`: the file is on another device, and files do not sync.

If this device cannot store the file, the read fails with [`storageFull`](generated/errors.md#storage-full) or [`storage`](generated/errors.md#storage). If the relay answers with another error, the read goes on waiting: the file is asked for again after `retryLater`, a minute by default, and other files are not held back, unless the relay refuses many in a row: then all of them wait as long.

The event `attachmentDownloaded` says that files arrived. The sync status counts the files still to upload in `pendingAttachments` (`streams`, how many, and their `bytes` once encrypted and padded), and its `notices` tell of a file the relay refused (`attachmentNotUploaded`) or that came damaged (`attachmentNotDownloaded`), with the `attachments` and a `reason`.

```ts file=samples/types/attachments.ts region=release
```

`releaseAttachment` frees space: it removes this device's copy of a file, and the next read downloads it again. It does so only if the relay said it holds the file, when it was uploaded or downloaded; if the relay loses the file later, the file is lost. With `attachmentDownload` `"all"` or `upTo`, a released file may come back without a read.

## Resolve a conflict

Two devices that put different files under one id at the same time make a **conflict**, as with a [field](core/conflicts.md): the record shows the later file, and both are kept until you choose. `record.inConflict` is `true`, and `find({ hasConflicts: true })` finds the record.

```ts file=samples/run/attachments.ts region=conflict
```

`attachmentConflicts` gives, by attachment id, the `versions`, oldest first. Each has a `value` (the file's `type`, `size` and `hash`, or `undefined` if that version removed it), the `device` that wrote it and the `time`. `readAttachment` reads only the version the record shows; to see another one's content, resolve with it first.

`resolveAttachment` takes one of the versions, a prepared attachment, or `null` to remove the attachment. To have the later file always win, give `conflicts: "lastWins"` in the schema's `attachments`.

## Options

In a collection's schema, `attachments` is `true`, or an object with:

| Name | Type | Default | What it does |
|---|---|---|---|
| `maxSize` | number (bytes) | 64 MiB | The largest file a write on this device may put, up to 4 GiB. Raise it for videos, and the relay's limits with it (see [Limits](#limits)) |
| `conflicts` | `"keepBoth"` or `"lastWins"` | `"lastWins"` if that is the collection's or the database's rule, otherwise `"keepBoth"` | What two devices' changes of one attachment become |

`attachments()` takes:

| Name | Type | Default | What it does |
|---|---|---|---|
| `paddingMinimum` | number (bytes) | 4,096 | The smallest size an encrypted file is padded to: a power of two up to 1,048,576. A larger one hides more about the sizes of small files, and takes more space. With `sync`, the larger of this and its own `paddingMinimum` is used |
| `wasmUrl` | URL or string | next to the package | The address of the encryption build's WebAssembly file, if you serve it elsewhere. With `encryption` or `sync` too, give it to `encryption`, or else to `sync`: theirs is used |

`sync()` takes:

| Name | Type | Default | What it does |
|---|---|---|---|
| `attachmentDownload` | `"onDemand"`, `"all"` or `{ upTo: bytes }` | `"onDemand"` | Which files are downloaded without a read. `"all"` makes every file readable offline, and needs the space for them; it also hides from the relay when files are opened |
| `attachmentRetryMax` | number (ms) | 3,600,000 | The longest wait before a file that `attachmentDownload` wants, and the relay does not have, is asked for again. From 1,000 to 24 hours. Lower it if files that are uploaded late must arrive sooner; it costs a request for each missing file each time. After the relay sent wrong bytes, this is the first wait, and each is twice the last |
| `attachmentStore` | `"sync"` or `"none"` | `"sync"` | `"none"` keeps each file on the device that put it. Give the same on every device. Files uploaded before you change it to `"none"` stay on the relay |
| `transferTimeout` | number (ms) | 300,000 | How long a request for a part of a file, 1 MiB at most, waits for its answer. From 10,000 to 24 hours; raise it for links slower than about 4 KB/s |

`putAttachment` and `prepareAttachment` take `type` (default: the `Blob`'s own, else `application/octet-stream`), `size` and `signal` (for a prepared attachment, only `signal`); `readAttachment` takes `as` and `signal`.

## Limits

- These fail with [`invalidValue`](generated/errors.md#invalid-value): a file larger than `maxSize`, an attachment id that is not 1 to 255 bytes long or holds U+0000, and a `type` that is not 3 to 255 printable ASCII characters with a `/`.
- An attachment is at most 4 GiB. A relay takes less unless its operator raises it: by default [1 GiB for a file and 1 GiB for the whole database](relay.md#options). A file past that stays on the device, and the notice `attachmentNotUploaded` has the reason `tooLarge` or `quotaExceeded`.
- When the device's storage is full, a put, or a read that must download, fails with [`storageFull`](generated/errors.md#storage-full).
- Once a collection's schema has `attachments`, a later version cannot turn it off: it fails with [`schemaChangeNotAllowed`](generated/errors.md#schema-change-not-allowed).
- A live query does not run again when only a record's attachments change, unless the change makes or ends a conflict. Change a field in the same transaction, such as a counter, if a query must notice.
- [Exports](core/export-import.md) leave attachments out.
- A record's [history](core/records.md#read-a-records-history) lists the files put and removed, but does not keep them: `restore` cannot bring one back.
- Files of a [local-only collection](core/local-only.md) never leave the device.
- In browsers, if the tab that holds the database closes while another tab stores a file or reads a stream, that fails with [`storage`](generated/errors.md#storage); do it again. A read still waiting for its download goes on.
- On disk, a file's content is encrypted, but its key is in the database file. Without [encryption at rest](encryption-at-rest.md), whoever can read the database file can read the files too.
- A removed file is deleted from the relay only after every device has the change, and then after the relay's [grace period](relay.md#options) (30 days by default). Removing a file is not proof that it is gone. A relay that misbehaves can keep its encrypted content, and the file's key stays in the sealed batch that put it, which the relay and every device keep. So whoever later gets the key the database used then (it changes each time a device is removed), or an unlocked device, can still read the file. See [No forward secrecy](security.md#no-forward-secrecy).
- Keeping files in your own storage, in place of the relay, is [planned](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md).

## Learn more

- [Data model specification, section 4.1](generated/spec/data-model.md#41-attachments)
- [Sync](sync.md) and [Security](security.md#attachments)
- [Glossary](getting-started/glossary.md)
