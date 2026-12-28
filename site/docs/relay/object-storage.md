---
title: Keep files in object storage
description: Have your relay keep attachment files in Amazon S3, Cloudflare R2 or another S3-compatible storage instead of on its own disk.
---

# Keep files in object storage

The relay can keep [attachment files](../attachments.md) in an **object storage**: a service that stores files of any size, such as Amazon S3 or Cloudflare R2. Each stored file is an **object**, and objects are kept in a **bucket**, a named container. The relay works with **S3-compatible** storage: any that answers the same requests as Amazon S3. Use it when files would fill your relay's disk. Everything else stays in the relay's store.

It is a setting of the relay only. Your app and its devices change nothing, and never see the storage or its keys. For the relay on Cloudflare, see [Keep attachment files in R2](cloudflare.md#keep-attachment-files-in-r2) instead. The files are sealed before they leave a device, so the storage cannot read them either.

:::note[Not released yet]

Object storage comes with the release after 0.1.0-alpha.1.

:::

## Turn it on

:::warning[You cannot turn it off again]

Once files have moved, the relay does not move them back, and does not start without the settings. Try it first with a test relay and a test bucket. **It has not been tried with Amazon S3 or Cloudflare R2 themselves.** The tests use a small test server over plain `http`, and it was run once by hand with another one, s3s-fs 0.17.0.

:::

1. Make a private bucket for the relay alone. Leave versioning off: with it, the storage keeps files that the relay deleted. Set no rules that delete or archive objects by age.
2. Make an access key that may read, write and delete objects in this bucket, and nothing else. On Amazon S3, these are the permissions `s3:GetObject`, `s3:PutObject` and `s3:DeleteObject`. With `s3:ListBucket` too, Amazon S3 tells the relay when a file is gone; without it, the answer is only `AccessDenied`.
3. Put the key's secret in a file `relay-s3-secret`, beside the `compose.yaml` of [Run a relay](../relay.md). In the Docker image, the relay runs as the user 65532. On Linux, let only that user read the file, as with [the admission key](access.md#2-give-it-to-the-relay):

   ```sh
   sudo chown 65532 relay-s3-secret && sudo chmod 400 relay-s3-secret
   ```

4. Save this file as `compose.override.yaml` in the same folder, with your own values. Compose reads it together with `compose.yaml`.

   ```yaml file=../relay/server/program/deploy/object-storage.yaml title="compose.override.yaml"
   ```

   For Cloudflare R2, the endpoint is `https://<account id>.r2.cloudflarestorage.com` and the region is `auto`.

5. Start the relay with the new settings: `docker compose up -d`. `stop` and `start` would keep the old ones.

These two files were checked together with `docker compose config`, which reads them and starts nothing. They were not run with a storage.

**On a relay that already has files,** they move in the background, one after another. The relay serves them all the while.

## Check it

The relay does not try the storage when it starts. So put a file on a record in your app, wait a few seconds, and look in the bucket: there is an object, in a folder with the database's sync id as its name. If there is none, `docker compose logs relay` says what the storage answered.

## What happens to a file

1. A device uploads the file to the relay, which checks it and keeps it on its disk. The device is done.
2. The relay copies the file to the bucket, and asks the bucket whether it is all there.
3. Only then does the relay remove its own copy.

Devices still download through the relay, so logins, limits and [quotas](operate.md#quotas) work as before. A file counts the same wherever it is. **The defaults of 1 GiB for a database and 1 GiB for one file still hold:** raise `CAIRNDB_RELAY_QUOTA_BYTES` and `CAIRNDB_RELAY_MAX_BLOB_BYTES` to store more. With object storage, one file may have at most 5 GiB, and the relay does not start with a higher setting.

When a file is [due to be deleted](operate.md#what-the-relay-deletes), the relay deletes it from the bucket too. When you [delete an account](accounts.md#delete-an-account), the relay answers before its files have left the bucket. While the storage is down, or if the key may not delete, they stay there, and the relay keeps trying.

## When the storage does not answer

No file is lost:

- **Uploads go on** while the relay's disk has room. The relay tries again after a second, then less and less often, up to every five minutes.
- **Downloads of files already moved wait.** The app never hears that such a file is missing. Until the time in the [status](../sync/options.md#status)'s `retryLater`, all downloads on that device wait, also of files that the relay still has on its disk.
- **The relay's log says what is wrong**, at most every ten minutes, such as `PUT: status 403 AccessDenied`.

If a file is gone from the bucket, or has another length, the log says so in a line of its own. Put the object back from a backup of the bucket.

## What it costs

Storage services charge by request as well as by size. The relay makes:

- two requests to store a file (`PUT` and `HEAD`), and one to delete it;
- one `GET` for each MiB, or part of one, that a device downloads.

Each download goes from the storage to the relay and from there to the device. If your storage charges for traffic, run the relay near it.

**Any device that may use the relay can cause such requests and traffic**, by downloading its files again and again. The relay does not limit how much one account downloads. Set a budget alert at your storage.

## Back up both

**The store and the bucket belong together.** The store knows which object holds which file, and the bucket alone cannot be put back in order.

- **To back up**, first [back up the store](operate.md#back-up-the-store), then copy the bucket. In the other order, files that moved in between are in neither copy.
- **To restore**, stop the relay, put the store's copy back, and start it with the same bucket. If the bucket is lost too, first copy its backup into a new one and set that.
- **Files uploaded after the backup of the store are lost to the relay.** Their objects may still be in the bucket, but the restored store does not know them, and nothing uses or deletes them. Devices send again the changes that the relay lost, but not files. A device that has such a file keeps it; the others cannot download it.
- **Never start a copy of the store with the same bucket**, for example to test something. The copy would delete files that the real relay still needs.

**Do not change the endpoint or the bucket once files have moved**: the relay would look for them in the wrong place. The one exception is to move to another bucket: stop the relay, copy all objects under the same names, and start it with the new settings.

## Options

| Name | Type | Default | What it does |
|---|---|---|---|
| `CAIRNDB_RELAY_S3_ENDPOINT` | URL | none | The storage's address, without the bucket. It must be `https`, except [on the same host](#a-storage-on-the-same-host). The relay puts the bucket's name in the path, not in the host |
| `CAIRNDB_RELAY_S3_BUCKET` | text | none | The bucket |
| `CAIRNDB_RELAY_S3_KEY_ID` | text | none | The access key's id |
| `CAIRNDB_RELAY_S3_SECRET_FILE` | path | none | A file with the access key's secret |
| `CAIRNDB_RELAY_S3_SECRET` | text | none | The secret, if not in a file (set only one of the two) |
| `CAIRNDB_RELAY_S3_REGION` | text | `us-east-1` | The bucket's region. Many storages other than Amazon's take any |

Set the endpoint, bucket, key id and secret together, or none of them.

The relay trusts the certificates of its system. For a storage with a certificate of your own, name a file of CA certificates in `SSL_CERT_FILE`. It replaces the system's certificates and does not add to them.

### A storage on the same host

The relay takes `http://` only with the names `localhost`, `127.0.0.1` and `[::1]`. **Inside a container, these mean the container itself**, not the host and not another container. So with Docker, a storage of your own needs `https`.

## Limits

- **The relay's disk still needs room** for the files that have not moved yet. Its store's file does not shrink, but uses the space again.
- **Snapshots stay in the store**: the sealed copies of a database that new devices download.
- **An object that nothing uses can stay in the bucket**, in one rare case: the storage carries out an upload only after the relay gave it up and deleted the object. It takes space, and no file is lost.
- **The storage's operator** sees each object's size, when it is stored, read and deleted, and its name: the database's random id and the hash of the sealed file. It cannot read a file, or change one without the devices noticing. It can lose or withhold files, as a relay can.

## Learn more

- [Operate a relay](operate.md): backups, quotas and what the relay deletes.
- [Relay options](options.md): every other setting.
- [Attachments](../attachments.md) and [how they sync](../attachments/sync.md).
- [Glossary](../getting-started/glossary.md)
- [Sync protocol, section 10.1](https://github.com/cairndb/cairndb/blob/main/spec/sync.md#101-what-it-stores): what a relay stores.
