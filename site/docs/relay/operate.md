---
title: Operate a relay
description: Back up, restore and upgrade a relay, use another proxy, and know what the relay deletes.
---

# Operate a relay

What you do with a [relay](../relay.md) once it runs. The commands name the container `relay`; with the Compose file, use `docker compose stop relay` and `docker compose start relay` in its folder.

**After you change a setting** in `compose.yaml`, run `docker compose up -d` again: `stop` and `start` keep the old settings. With `docker run`, remove the container and run it again with the new setting; the volume keeps the data.

## Check that it is up

`GET /v1/health` answers `ok`. The Docker image checks this itself every 30 seconds, so `docker ps` shows `healthy`.

When as many devices are connected as the relay allows, it still answers this check. It keeps two connections for checks from inside its own container or host. A check from outside, also one through a proxy on another host, shares a few with everyone else, so it can fail while other clients hold them. That does not mean that the relay is down.

## Back up the store

Everything is in one SQLite file in the volume, `cairndb-relay.sqlite3`. While the relay runs, recent changes are in a second file, `cairndb-relay.sqlite3-wal`, and no other program can read either. So back up in one of two ways:

- **Stop, copy, start.** `docker stop relay` leaves the whole store in the one file. Copy it, for example with `docker cp relay:/data/cairndb-relay.sqlite3 .` (with the Compose file, `docker compose cp relay:/data/cairndb-relay.sqlite3 .`), then `docker start relay`. Devices reconnect by themselves.
- **Take a snapshot of the disk** at one instant, while the relay runs. Keep both files from the same snapshot.

To restore, put the copy back while the relay is stopped.

### What a restore brings back

**Restore only when the newer store is lost, and use the newest backup you have.** No device loses records, since each keeps its own full copy. But the relay lacks what it stored after the backup, and the devices bring back only a part of that:

| Stored after the backup | After the restore |
|---|---|
| Devices added or removed, and new keys | A device that knows of them sends them again when it next connects. Until then, a removed device is let in again, and an added one waits with the error `notDevice` |
| Changes to records | The device that wrote them sends them again when it next connects. Until then its status is `waiting` with the error `relayLostData`. Other devices cannot send them for it, so a device that [leaves](../sync/devices.md#leave) sends them first |
| Changes from a device that is gone, such as one that was lost or removed, or that has new keys since. Also changes of a machine that was copied, if the other copy wrote first after the restore | **They do not come back.** Devices that have them keep them and show `relayLostData`, but a new device cannot get all records |
| A device paired after the backup that had not loaded yet | Pair it again |
| [Attachment files](../attachments/sync.md) | They are not sent again. A device that holds a file keeps it, and others show it as `unavailable`. Files deleted since the backup are back and take up room |
| Databases created after the backup | They are gone from the relay, and sync stops with `unknownDatabase` |

**A device that was removed after the backup is let in again.** This includes a stolen one. Until a device that knows of the removal connects, the removed one can read what others write, and can remove the others and take the database over. Any change to the devices in that time, also by an honest device that had not heard of the removal, keeps the removal out for good.

So after a restore:

1. **Before any other device connects, open the app on the device that made the latest removal.** If you can, keep the relay closed to everyone else until that device is up to date. If you cannot, prefer a newer store.
2. **Let every device connect once.** A device may show the notice `forkSuspected`, because the relay lacked for a while what another device has.
3. **If a device shows `relayLostRemoval` and it stays,** the removal did not come back, and the removed device is still let in. Put the newer store back if you still can. Otherwise [recover the database](../sync/devices.md#recover-with-the-words) on a new device, then [reset](../sync/devices.md#after-a-theft) there without the removed device. A reset on a device that shows this error never completes. A device that still shows it afterwards has to be paired again as a new one: first [export](../core/export-import.md) what only it holds.
4. **If the devices stop with `deviceRemoved`,** though nobody removed them, a removed device took the database over. The way out is the same: recover on a new device, then reset.
5. **If a database still shows `relayLostData` or `unknownDatabase` when all its devices were online**, put the newer store back if you still can. Otherwise the person [starts over](../sync/devices.md#start-over) from the device with the most complete records.
6. **If a device goes on showing `notDevice`,** no other device knows it, as when it recovered the database after the backup and is the only one left. The person starts over from it, which keeps all its records. Or a new device recovers with the words, without what only the waiting device wrote.

Keep the store you replace until every device is up to date.

If you keep files in [object storage](object-storage.md#back-up-both), back up the store first and then the bucket. Files uploaded after the backup are lost to the relay in the same way, although their objects may still be in the bucket.

If you use [account limits](accounts.md), a restore also brings back the limits and the deleted accounts of that time. Have your server set every limit again, and repeat the deletions made since the backup.

## Upgrade

1. Back up the store. An older version refuses a store that a newer one has written, so the backup is your way back.
2. Put the new version in the image's name: in `compose.yaml`, or in your `docker run` command.
3. Stop the relay: `docker stop relay`. It tells every device to come back in 5 seconds or more (with many devices some wait longer, up to 30 seconds, so that they do not all log in at once), closes its store, and exits within about 5 seconds.
4. Start the new image on the same volume: with Compose, `docker compose up -d`; without it, remove the old container and run the command again.

The project's rule for releases is that a new version reads the store of the version before it. The relay upgrades an older store when it starts, which can take a while for a large one.

## Quotas

Each database may use 1 GiB by default (`CAIRNDB_RELAY_QUOTA_BYTES`): its changes, keys, reports, snapshots and files together. A file counts at its full size from its first part. Past the quota, the relay refuses new data for that database with `quotaExceeded`; what is stored stays readable. The same answer comes past 64 grants of one key, or 16,384 keys in all granted to one device.

When the quota is used up, the relay first deletes what no device can need any more: changes that removed devices sent past the cut-off that a [reset](../sync/devices.md#after-a-theft) set. Keys and snapshot records may use 1 MiB more than the quota, so that a stolen device that filled it can still be removed.

After you raise the quota, the devices send what waited by themselves: each within an hour, while its app is open and online. An app can [make them do it at once](accounts.md#in-your-app).

Some of what a stolen device stored stays, because it may be needed: the changes the other devices took in, its files, and, for 90 days after a removal without a reset, its changes past the cut-off. If a database stays full after the removal, raise the quota, or the person [starts over](../sync/devices.md#start-over) with a new database.

To limit all the databases of one account together, see [Limit what an account stores](accounts.md).

The list of devices has limits of its own: see [the protocol's errors](https://github.com/cairndb/cairndb/blob/main/spec/sync.md#13-errors).

## What the relay deletes

Once an hour, the relay deletes what no device should need any more:

| What | When |
|---|---|
| Changes that a **snapshot** covers (one device's packed copy of the database, which a new device downloads instead of every change since the start) | once the snapshot has been current for 30 days (`CAIRNDB_RELAY_SNAPSHOT_GRACE_DAYS`) |
| Snapshots that are no longer current | after the same time, or earlier, the oldest first, once 64 are kept |
| Changes a removed device sent past its **cut-off** (the last change of it that the other devices keep) | 90 days after the removal, or, if a reset with the recovery words set the cut-off, sooner when the quota needs the space |
| Attachment files the devices no longer need | 30 days after the first request to delete them that still stands (`CAIRNDB_RELAY_ATTACHMENT_GRACE_DAYS`). The requests of a device removed before then do not count, so a stolen device removed in time deletes nothing |
| Unfinished uploads | after 7 days (`CAIRNDB_RELAY_UNFINISHED_UPLOAD_DAYS`) |

Each pass deletes a limited amount, and the next goes on a minute later. SQLite reuses the space; the file does not shrink by itself.

An account that [your server deletes](accounts.md#delete-an-account) is gone for its devices at once. The relay frees its space over the next seconds or minutes, outside these passes.

### The clock warning

If the clock is more than a day past the last time the relay deleted, it deletes nothing and prints a warning every hour, so that a clock set wrong deletes nothing early. This also happens after the relay was stopped for more than a day. Check the host's clock. If it is right, set `CAIRNDB_RELAY_ACCEPT_CLOCK=1` and start the relay with it once, then remove the setting in the same way.

## How many devices one relay holds

One relay held 5,000 connected devices in our tests, with every change delivered. More was not tried. We measured on Linux, with this result:

| | 1,000 devices | 5,000 devices |
|---|---|---|
| The relay's memory, with quiet devices | 146 MiB | 716 MiB |
| A login, with 64 at a time | 24 ms | 31 ms |
| A change reaches the other devices | 4 ms | 4 ms |
| The same, while 4 in 5 devices disconnect at once | 3 ms | 4 ms |
| The same, while one device downloads 4 MiB of changes again and again | 15 ms | 19 ms |
| The same, while eight devices do so | 127 ms | 198 ms |
| All devices are back after a restart | 7 s | 15 s |

Times are medians, except the last row, which is the time until the last device was back. Each number is the middle of two runs.

Read them as a rough guide, not as a promise:

- **The computer:** a laptop with an Intel Core Ultra 7 258V (8 cores) and 32 GB of memory, with Ubuntu 24.04 under WSL2 on Windows 11.
- **One machine for all:** the relay and all the devices shared it, and other programs were open. There was no real network, so add your network's delay.
- **The disk:** WSL2 uses a virtual disk, whose speed varies. The relay waits for the disk each time it stores a change, so yours matters.

The restart takes that long on purpose: the relay tells the devices to come back spread out. A full relay refuses new devices, and they try again after up to a minute, so it can take that long until they use a place that became free. Busy devices need far more memory than quiet ones: see [Connections and memory](options.md#connections-and-memory) before you raise the limit.

To measure your own computer, run `scripts/relay-load.sh 5000` in the repository.

## Use another proxy

Any proxy works that does three things:

- It passes WebSocket upgrades at `/v1/sync` on, and keeps a quiet WebSocket open for at least 90 seconds.
- It passes file requests at `/v1/blobs/...` on as they arrive, whatever their size, and the relay's answers as it writes them, without holding them whole.
- It sets a header to the client's address, which you name in `CAIRNDB_RELAY_CLIENT_ADDRESS_HEADER`. The relay counts its limits per address; without the header, every client counts as the proxy.

The relay reads that header only from the proxies in `CAIRNDB_RELAY_TRUSTED_PROXIES` (this host's own address by default), so that a client that gets around the proxy cannot choose its address. It warns at start when these two settings look wrong. Never open the relay's own port to the public.

If you use [account limits](accounts.md) and your app's server runs on the same host or on an encrypted private network, it can connect to the relay directly. Then make the proxy refuse `/v1/accounts/`, so that no one can try keys from the internet. Otherwise use the relay's `https` address: the relay itself speaks plain HTTP, and the key would travel unprotected.

### nginx

For nginx on the same host as the relay, with `CAIRNDB_RELAY_CLIENT_ADDRESS_HEADER=X-Forwarded-For`:

```nginx file=../relay/server/program/deploy/nginx.conf title="nginx.conf"
```

The certificate's files come from your ACME client, such as Certbot.

This fits the relay program run directly on the host. With the Docker image published on `127.0.0.1:8080`, nginx's connections reach the container from Docker's bridge instead (`172.17.0.1` with Docker's default network), so also set `CAIRNDB_RELAY_TRUSTED_PROXIES=172.17.0.1`. Otherwise the relay ignores the header, warns at start, and counts every device as that one address.

## Run it without Compose

With Docker alone, behind a proxy on the same host:

```sh
docker run -d --name relay -e CAIRNDB_RELAY_ORIGIN=https://relay.example.org -e CAIRNDB_RELAY_ADMISSION=closed -v relay-data:/data -p 127.0.0.1:8080:8080 ghcr.io/cairndb/cairndb-relay:0.1.0-alpha.2
```

- `CAIRNDB_RELAY_ORIGIN` is the address devices use, not the relay's own port: devices sign it when they log in.
- `closed` lets no one create a database. On a new relay, start with `open` while only your devices reach it: see [Choose who may create databases](../relay.md#choose-who-may-create-databases).
- The volume `/data` holds the store. The image runs as a user other than root, and has no shell.
- The port is plain HTTP, so publish it on `127.0.0.1` only.

Without Docker, build the program with `cargo build --locked --release -p cairndb-relay-server` and run `target/release/cairndb-relay` with the same variables. It listens on `127.0.0.1:8080` and keeps its store in the working folder unless you set otherwise.

## Learn more

- [Relay options](options.md)
- [Glossary](../getting-started/glossary.md)
