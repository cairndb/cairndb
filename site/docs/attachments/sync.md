---
title: Files and sync
description: Download files on demand or ahead, wait for one, and free space on the device.
---

# Files and sync

With [sync](../sync.md) on, records reach the other devices first, and their [files](../attachments.md) follow through the relay, encrypted on the device with keys the relay never sees.

## Choose when files are downloaded

```ts file=samples/types/attachments.ts region=sync
```

| `attachmentDownload` | A device downloads | Good to know |
|---|---|---|
| `"onDemand"` (the default) | a file when your app reads it | takes the least space; the relay learns when a file is opened |
| `{ upTo: bytes }` | files up to that size ahead, larger ones when read | thumbnails work offline, videos wait |
| `"all"` | every file ahead | everything works offline; hides from the relay when files are opened; needs the space |

The relay cannot read a file, but in every case it sees which device uploads it, which devices download it, and when. See [Security](../security/claims.md#attachments).

## Wait for a file

```ts file=samples/types/attachments.ts region=wait
```

`readAttachment` waits while the file downloads. Give a `signal` to stop waiting: the read then fails with the signal's reason. The event `attachmentDownloaded` says that files arrived.

## When a file cannot be had

The read fails with [`attachmentUnavailable`](../generated/errors.md#attachment-unavailable), and `error.reason` says why:

| `reason` | Why | What happens next |
|---|---|---|
| `offline` | sync is off, or the relay cannot be reached | the download is tried again later |
| `notFound` | the relay does not have the file; the device that put it may not have uploaded it yet | read again later |
| `noStore` | the file is on another device, and files do not sync | read it there |

Two other failures: [`storageFull`](../generated/errors.md#storage-full) or [`storage`](../generated/errors.md#storage) when this device cannot store the file. If the relay answers with another error, the read goes on waiting, and the file is asked for again after a minute (`retryLater`). Other files are not held back, unless the relay refuses many in a row: then all of them wait as long.

In [`attachments()`](../attachments.md#list-and-remove-files), a file whose `state` is `unavailable` can also have the reason `tampered`: its content does not match it.

**When it tries again.** With `"all"` or `upTo`, a file the relay does not have is asked for again after a minute, then less and less often, at the least every hour (`attachmentRetryMax`). `syncNow` asks at once, and so does a read. If the relay sent bytes that were not the file's, the device waits an hour, then twice as long each time, and only a read asks sooner, so that a faulty relay does not use up your users' data. Uploads are limited too: if the relay refuses a file that is right, the device sends it again after a minute, then waits twice as long each time. Opening the database again ends that wait; `syncNow` does not.

## Show what is still uploading

The [status](../sync/options.md#status) counts the files the relay does not have yet in `pendingAttachments`: how many (`streams`), and their `bytes` once encrypted and padded. Its `notices` tell of a file the relay refused (`attachmentNotUploaded`) or that came damaged (`attachmentNotDownloaded`), each with the `attachments` and a `reason`.

The reason `tampered` in `attachmentNotUploaded` means that the file on this device was damaged, by its disk for example. It is not sent again until your app opens the database again. If the relay has the whole file, the device downloads it and replaces the damaged one, also with `"onDemand"`. If that fails, it tries again by itself, and a read tries at once. If the relay does not have the file, the damaged one stays, and only putting the file again helps. In an [encrypted database](../encryption-at-rest.md), damage on the disk gives the error `storage` instead, and the file is not repaired from the relay yet.

The reason `storage` in `attachmentNotUploaded` means that this device could not read the file several times in a row. It goes on trying.

## Free space on the device

```ts file=samples/types/attachments.ts region=release
```

`releaseAttachment` removes this device's copy of a file; the next read downloads it again. It does so only if the relay said it holds the file, when it was uploaded or downloaded. If the relay loses the file later, the file is lost. With `"all"` or `upTo`, a released file may come back without a read.

## Options

`sync()` takes:

| Name | Type | Default | What it does |
|---|---|---|---|
| `attachmentDownload` | `"onDemand"`, `"all"` or `{ upTo: bytes }` | `"onDemand"` | Which files are downloaded without a read, as above |
| `attachmentRetryMax` | number (ms) | 3,600,000 | The longest wait before a file that `attachmentDownload` wants, and the relay does not have, is asked for again. From 1,000 to 24 hours. Lower it if files that are uploaded late must arrive sooner; it costs a request for each missing file each time. After the relay sent wrong bytes, this is the first wait, and each is twice the last. |
| `attachmentStore` | `"sync"` or `"none"` | `"sync"` | `"none"` keeps each file on the device that put it. Give the same on every device. Files uploaded before you change it to `"none"` stay on the relay |
| `transferTimeout` | number (ms) | 300,000 | How long a request for a part of a file, 1 MiB at most, waits for its answer. From 10,000 to 24 hours; raise it for links slower than about 4 KB/s |

## Limits

- **A relay takes less than an attachment can hold.** An attachment is at most 4 GiB; by default a relay takes [1 GiB for a file and 1 GiB for the whole database](../relay/options.md#space-and-deletion), unless its operator raises it. A file past that stays on the device, and the notice `attachmentNotUploaded` has the reason `tooLarge` or `quotaExceeded`.
- **Removing a file is not proof that it is gone.** The relay deletes it only after every device has the change, and then after a [grace period](../relay/operate.md#what-the-relay-deletes) of 30 days by default. A relay that misbehaves can keep its encrypted content, and the file's key stays in the sealed change that put it, which the relay and every device keep. So whoever later gets the key the database used then, or an unlocked device, can still read the file. See [No forward secrecy](../security/claims.md#no-forward-secrecy).
- Files of a [local-only collection](../core/local-only.md) never leave the device.

## Learn more

- [Attachments](../attachments.md)
- [Glossary](../getting-started/glossary.md)
