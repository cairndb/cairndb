---
title: Keep files in object storage
description: Have your relay keep attachment files in Amazon S3, Cloudflare R2 or another S3-compatible storage instead of on its own disk.
---

# Keep files in object storage

The relay can keep [attachment files](../attachments.md) in an **object storage**: a service that stores files of any size in a **bucket**, such as Amazon S3 or Cloudflare R2. Use it when files would fill your relay's disk. Everything else stays in the relay's store.

It is a setting of the relay only. Your app and its devices change nothing, and never see the storage or its keys. The files are sealed before they leave a device, so the storage cannot read them either.

:::note[Not released yet]

Object storage comes with the release after 0.1.0-alpha.1. It is tested with a test server, and not yet with Amazon S3 or Cloudflare R2 themselves.

:::

## Turn it on

1. Make a private bucket for the relay alone. Leave versioning off: with it, the storage keeps files that the relay deleted.
2. Make an access key that may read, write and delete objects in this bucket, and nothing else. On Amazon S3, these are the permissions `s3:GetObject`, `s3:PutObject` and `s3:DeleteObject`.
3. Put the secret in a file that only the relay can read.
4. Set these variables, here for Amazon S3, and start the relay again:

   ```sh
   CAIRNDB_RELAY_S3_ENDPOINT=https://s3.eu-central-1.amazonaws.com
   CAIRNDB_RELAY_S3_REGION=eu-central-1
   CAIRNDB_RELAY_S3_BUCKET=my-relay-files
   CAIRNDB_RELAY_S3_KEY_ID=<access key id>
   CAIRNDB_RELAY_S3_SECRET_FILE=/run/secrets/relay-s3
   ```

For Cloudflare R2, the endpoint is `https://<account id>.r2.cloudflarestorage.com` and the region is `auto`.

**On a relay that already has files,** they move in the background, one after another. The relay serves them all the while.

## What happens to a file

1. A device uploads the file to the relay, which checks it and keeps it on its disk. The device is done.
2. The relay copies the file to the bucket, and asks the bucket whether it is all there.
3. Only then does the relay remove its own copy.

Devices still download through the relay, so logins, limits and [quotas](operate.md#quotas) work as before. A file counts the same wherever it is. When a file is [due to be deleted](operate.md#what-the-relay-deletes), the relay deletes it from the bucket too.

## When the storage does not answer

Nothing is lost:

- **Uploads go on** while the relay's disk has room. The relay tries again after a second, then less and less often, up to every five minutes.
- **Downloads of files already moved wait.** The device is told to try again, never that the file is missing.
- **The relay's log says what is wrong**, at most every ten minutes, such as `PUT: status 403 AccessDenied`.

## What it costs

Storage services charge by request as well as by size. The relay makes:

- two requests to store a file (`PUT` and `HEAD`), and one to delete it;
- one `GET` for each MiB, or part of one, that a device downloads.

Each download goes from the storage to the relay and from there to the device. If your storage charges for traffic, run the relay near it.

## Back up both

**The store and the bucket belong together.** The store knows which object holds which file, and the bucket alone cannot be put back in order.

- **To restore**, use a [backup of the store](operate.md#back-up-the-store) with the same bucket. Files deleted from the bucket since that backup stay missing. Files stored since stay in the bucket, where nothing uses or deletes them.
- **Never start a copy of the store with the same bucket**, for example to test something. The copy would delete files that the real relay still needs.
- **To move to another bucket**, stop the relay, copy all objects under the prefix, and start it with the new settings.

## Options

| Name | Type | Default | What it does |
|---|---|---|---|
| `CAIRNDB_RELAY_S3_ENDPOINT` | URL | none | The storage's address, without the bucket. It must be `https`, except for a storage on the relay's own host. The relay puts the bucket's name in the path, not in the host |
| `CAIRNDB_RELAY_S3_BUCKET` | text | none | The bucket |
| `CAIRNDB_RELAY_S3_KEY_ID` | text | none | The access key's id |
| `CAIRNDB_RELAY_S3_SECRET_FILE` | path | none | A file with the access key's secret |
| `CAIRNDB_RELAY_S3_SECRET` | text | none | The secret, if not in a file (set only one of the two) |
| `CAIRNDB_RELAY_S3_REGION` | text | `us-east-1` | The bucket's region. Many storages other than Amazon's take any |
| `CAIRNDB_RELAY_S3_PREFIX` | text | none | What the objects' names start with, for a bucket that holds other things too |

Set the first four together, or none. The relay trusts the certificates of its system. For a storage with a certificate of your own, name its CA file in `SSL_CERT_FILE`.

## Limits

- **It cannot be turned off again** once files have moved. The relay does not move them back, and does not start without the settings.
- **The relay's disk still needs room** for the files that have not moved yet. Its store's file does not shrink, but uses the space again.
- **Snapshots stay in the store**: the sealed copies of a database that new devices download.
- **The storage's operator** sees each object's size, when it is stored, read and deleted, and its name: the database's random id and the hash of the sealed file. It cannot read a file, or change one without the devices noticing. It can lose or withhold files, as a relay can.

## Learn more

- [Operate a relay](operate.md): backups, quotas and what the relay deletes.
- [Relay options](options.md): every other setting.
- [Attachments](../attachments.md) and [how they sync](../attachments/sync.md).
- [Glossary](../getting-started/glossary.md)
- [Sync protocol, section 10.1](https://github.com/cairndb/cairndb/blob/main/spec/sync.md#101-what-it-stores): what a relay stores.
