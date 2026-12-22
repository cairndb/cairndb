---
title: Run a relay
---

# Run a relay

Devices sync through a relay from `0.1.0-alpha.1`: see [Sync](sync.md). Some parts do not work from the package yet, such as token admission: see [Limits](#limits).

A **relay** is the server that devices sync through. Each device sends its changes to the relay, sealed so that only the database's devices can read them, and fetches the changes of the others. You run the relay yourself, as one program, `cairndb-relay`, with its data in one SQLite file. This page shows how to run it with Docker behind a proxy that handles TLS, how to set it, back it up and upgrade it, and what it can and cannot see.

:::warning Use token admission on the internet

With `CAIRNDB_RELAY_ADMISSION=open`, anyone who reaches the relay can create databases. Each address may create only 10 a day by default, but someone with many addresses can still fill its disk. For a relay that faces the internet, use `token`, so that only devices your app's server lets in can create databases ([Admission and quotas](#admission-and-quotas)). Keep `open` for a relay that only your own apps reach, such as one on a private network. In every case, never open the relay's own port to the public: put a proxy with TLS in front of it.

Apps that use the `cairndb` package cannot use `token` yet. Until they can, run the relay `open` only while your own devices create their databases, then `closed`; or check your own sign-in in a Rust program that embeds the relay ([Add your own sign-in](sync.md#add-your-own-sign-in)).

:::

## Run it with Docker

There is no published image yet: build it from a copy of the repository, in its root folder.

```sh
docker build -f relay/server/program/Dockerfile -t cairndb-relay .
```

Then run it with its public origin, its admission policy and a volume for its data:

```sh
docker run -d --name relay -e CAIRNDB_RELAY_ORIGIN=https://relay.example.org -e CAIRNDB_RELAY_ADMISSION=closed -v relay-data:/data -p 127.0.0.1:8080:8080 cairndb-relay
```

- **Origin** is the address devices are configured with, such as `https://relay.example.org`. Devices sign it when they log in, so it must be the address they use, not the relay's own port.
- **Admission** says who may create a database: `token` (a device with a token your app's server signed, see [Admission and quotas](#admission-and-quotas)), `open` (anyone) or `closed` (no one; the databases already there keep working). There is no default: the relay does not start without one. For a relay on the internet, choose `token`. A relay that starts `closed` holds no database and can serve none: to try it, run it `open` where only your own devices reach it, and switch to `closed` (and start it again) once your databases are on it.
- **The volume** `/data` holds the store, `cairndb-relay.sqlite3`. The image runs as a user other than root, and has no shell.
- **The port** is 8080, plain HTTP. Publish it on `127.0.0.1` only, for a proxy on the same host, as above.

The image checks its own health every 30 seconds: `docker ps` shows `healthy` once the relay answers. A proxy or a load balancer can ask too: `GET /v1/health` answers `ok`.

To run it without Docker, build the program with `cargo build --release -p cairndb-relay-server` and run `target/release/cairndb-relay` with the same variables; it listens on `127.0.0.1:8080` and keeps its store in the working folder unless you set otherwise.

## Put it behind a proxy with TLS

Devices reach a relay over HTTPS only. The relay itself speaks plain HTTP, so a reverse proxy in front of it holds the certificate and passes requests on: WebSocket connections at `/v1/sync`, and plain HTTP requests for files at `/v1/blobs/...`.

The proxy must:

- pass WebSocket upgrades on, and keep a quiet WebSocket open for at least 90 seconds;
- pass request bodies of any size on as they arrive, and the relay's answers as it writes them, without holding them whole;
- set a header to the client's address, which you name in `CAIRNDB_RELAY_CLIENT_ADDRESS_HEADER`. The relay counts its limits per client address. Without the header, every client counts as the proxy.

The relay reads that header only from the proxies in `CAIRNDB_RELAY_TRUSTED_PROXIES` (this host's own address by default), so that a client that reaches the relay another way cannot choose its address. It warns at start when these two settings look wrong.

### With Caddy

Caddy gets and renews the certificate by itself. This Compose file runs the relay and Caddy together; only Caddy is reachable from outside, on ports 80 and 443:

```yaml file=../relay/server/program/deploy/compose.yaml
```

With this `Caddyfile` beside it:

```text file=../relay/server/program/deploy/Caddyfile
```

Caddy has a fixed address on the Compose network, `172.30.0.10`, which the relay trusts. Replace `relay.example.org` with your relay's name in both files, and point that name at your server.

### With nginx

For nginx on the same host as the relay, which listens on `127.0.0.1:8080`, with `CAIRNDB_RELAY_CLIENT_ADDRESS_HEADER=X-Forwarded-For`:

```nginx file=../relay/server/program/deploy/nginx.conf
```

The certificate's files come from your ACME client, such as Certbot.

This fits the program run directly on the host, where nginx connects from `127.0.0.1`, which the relay trusts by default. With the Docker image published on `127.0.0.1:8080` as above, nginx's connections reach the container from Docker's bridge gateway instead (`172.17.0.1` with Docker's default network), so also set `CAIRNDB_RELAY_TRUSTED_PROXIES=172.17.0.1` on the container. Otherwise the relay ignores the header, warns at start, and counts every device as that one address.

These examples are not run by the site's tests: they were checked with `caddy validate`, `nginx -t` and `docker compose config` when they were written. Check them again with your own versions.

## Admission and quotas

- **Admission**: with `closed`, no new database can be created. With `open`, any device that reaches the relay can create one, up to 10 a day from one address (`CAIRNDB_RELAY_DATABASES_PER_ADDRESS`; an IPv6 address counts by its /64 network). The relay counts this in memory, so a restart forgets it. With `token`, a device creates a database only with a token that your app's server made for that database, as below.
- **Databases per account**: with `token`, `CAIRNDB_RELAY_DATABASES_PER_SUBJECT` limits the databases made with tokens of one subject, your own id for the account, as below. Unset, there is no limit.
- **Quota**: each database may use 1 GiB by default (`CAIRNDB_RELAY_QUOTA_BYTES`): its changes, the keys granted to its devices, reports, snapshots and files together (its list of devices has limits of its own). A file counts at its full size from its first part. Past the quota, or past 64 grants of one key or 16,384 keys in all granted to one device, the relay refuses new data for that database with `quotaExceeded` (see [the protocol's errors](https://github.com/cairndb/cairndb/blob/main/spec/sync.md#13-errors)); what is stored stays readable.
- **What the relay deletes**, once an hour: changes that a snapshot covers, once the snapshot has been current for the grace period (30 days); snapshots no longer current, after the same period (or earlier, the oldest first, once 64 are kept); the changes a removed device had sent past its cut-off (the last change of it that the other devices keep), 90 days after the cut-off was last set or changed; attachment files the devices no longer need, once the attachment grace period has passed (`CAIRNDB_RELAY_ATTACHMENT_GRACE_DAYS`, 30 days by default), counted from the first request to delete them that still stands (the requests of a device removed before then fall, so it deletes nothing); and uploads left unfinished for 7 days. Each pass deletes a limited amount, and the next goes on a minute later. If the clock is more than a day past the last time the relay deleted, the relay deletes nothing and prints a warning every hour, so that a clock set wrong deletes nothing early. This also happens after the relay was stopped for more than a day. Check the host's clock; if it is right, restart the relay once with `CAIRNDB_RELAY_ACCEPT_CLOCK=1`, then remove that setting. A snapshot is one device's packed copy of the database, which a new device downloads instead of every change since the start. SQLite reuses the space freed; the file does not shrink by itself.

### Admission by token

Your app's server decides who may create a database on the relay, and the relay checks its decision. They share a secret key. The relay's side works today; the device's side, which asks your server for a token and sends it, is not supported from the package yet (see [Sync](sync.md#limits)).

1. Make a key of 32 random bytes, written as 64 hexadecimal digits, for example with `openssl rand -hex 32`.
2. Give it to the relay with `CAIRNDB_RELAY_ADMISSION=token`, in a file (one key per line) named by `CAIRNDB_RELAY_ADMISSION_KEYS_FILE`, or in `CAIRNDB_RELAY_ADMISSION_KEYS`. A file keeps the key out of the container's settings, where `docker inspect` would show it; on Linux, make it readable by the relay's user only (`chmod 600`), or the relay warns at start. The relay removes `CAIRNDB_RELAY_ADMISSION_KEYS` from its environment once it has read it, but the system still shows the environment the relay started with to its own user and to root (on Linux, in `/proc/<pid>/environ`), so prefer the file. With the Docker image, mount it read-only and let the image's user read it (the image runs as user 65532), for example `-v /etc/cairndb/admission-keys:/run/admission-keys:ro -e CAIRNDB_RELAY_ADMISSION_KEYS_FILE=/run/admission-keys`. The relay never prints a key.
3. Give the same key to your app's server. When a signed-in user's device is about to create a database, it sends your server the database's **sync id** (16 random bytes the device chooses for it), and your server makes a token for that sync id.

A token is a few bytes: the sync id, when the token expires, and your own id for the account (the **subject**), sealed with an HMAC (a keyed SHA-256 hash) of the key. In Node.js:

```ts file=samples/run/admission-token.ts region=token
```

Read the key from its hexadecimal form, and keep the token short-lived:

```ts file=samples/run/admission-token.ts region=use
```

The relay refuses with `admissionRefused` a `createDatabase` with no token, a token of another form, one not made with one of its keys, one for another database, one that has expired by the relay's clock, and one that expires more than an hour ahead (`CAIRNDB_RELAY_ADMISSION_TOKEN_MINUTES`). Keep your server's clock and the relay's close. A token creates only the database it names: sent again, it finds that database already there (`databaseExists`). Make a new token when a device is refused. Treat a token like a session token: send it only over HTTPS and never log it. Anyone who holds a valid one can create that one database first, so the device's own attempt fails and it must start again with a new sync id; it gives no access to any other database.

The subject is what `CAIRNDB_RELAY_DATABASES_PER_SUBJECT` counts: past that many databases for one subject, ever, the relay answers `quotaExceeded`. A token with an empty subject is not counted. The relay keeps a SHA-256 of each subject, so use an opaque id, never an email address or a name. The exact layout is in [the protocol, section 10.3](https://github.com/cairndb/cairndb/blob/main/spec/sync.md#103-other-requests), with test values to check another language's code against.

All the relay's keys belong to your one app's server: more than one is only for changing the key, and `CAIRNDB_RELAY_DATABASES_PER_SUBJECT` counts a subject the same whichever key made its tokens. To change the key: give the relay both keys (one per line in the file, or separated by commas in `CAIRNDB_RELAY_ADMISSION_KEYS`) and restart it, move your server to the new key, wait until the tokens made with the old one have expired, then remove the old key from the relay and restart it again.

## Back up the store

The store is one SQLite file in the volume, `cairndb-relay.sqlite3`, with a write-ahead file beside it, `cairndb-relay.sqlite3-wal`, while the relay runs. The relay holds the file locked, so no other program can read it while it runs. Back it up in one of two ways:

- **Stop, copy, start.** `docker stop relay` stops it cleanly (see [Upgrade](#upgrade)), and leaves the whole store in the one file. Copy it, then `docker start relay`. Devices reconnect by themselves.
- **A snapshot of the disk** taken at one instant, such as a cloud volume snapshot or a file system snapshot, while the relay runs. Keep both files from the same snapshot: SQLite finishes the last write from the write-ahead file when the relay opens the copy.

To restore, put the copy back in the volume while the relay is stopped. Devices keep full copies of their databases: once the relay is back, they are meant to send it again what it lost since the backup, as far as they still hold it, and to log in again where their sessions ended.

## Upgrade

1. Back up the store.
2. Build the new image.
3. Stop the relay: `docker stop relay`. On SIGTERM, the relay tells every connected device to come back in 5 seconds or more, closes its store, and exits within about 5 seconds.
4. Start the new image on the same volume.

The project's rule for releases is that a new version reads the store of the version before it, upgrading it if its format changed. Before the first release that rule does not hold yet: a development store of an older format is refused, and you start again from empty. An older version always refuses a store that a newer one has written: back up before you upgrade, so that you can go back.

## What the relay sees

Devices seal what they send with keys the relay never has, so the relay cannot read your records, their fields, the names of your collections or the content of files. It cannot change them either: each change is signed by a device of the database, and devices refuse what does not check.

The relay still sees:

- each database's random id, its devices' public keys, and the list of devices (who added whom, and when it stored each entry);
- which devices were given which keys (the database's key changes each time a device is removed), and the reports devices write about what they hold;
- for each change sent: which device sent it, its number, its padded size, and when it arrived;
- the sizes of snapshots, and which changes each snapshot covers;
- for each file: the id it is stored under (a hash of its encrypted bytes, which shows nothing of its content), its padded size, when it was uploaded, which device uploaded it, which devices download it and when, and which device asks to delete it and when (so a device that downloads a file only when your app reads it shows when the file is opened, two devices that download one file show that they read the same one, and an upload just after a change shows that this change names the file);
- when each device connects, and pairing messages (sealed) while a new device is added;
- the databases of one person: each database's list of devices starts with the keys of the person who created it, and the protocol lets one device sync all its databases over one connection, so the relay can link them (the JavaScript package opens one connection per database for now).

Its store keeps the ids, keys, lists, grants, reports, changes, snapshots and files, the sessions of logged-in devices and the sealed pairing messages, with the times it needs for its rules, not the time of each change. It sees the client's IP address and keeps it in memory for its limits, never in its store. Its logs never show an IP address: the two warnings about addresses, each printed once (a client that reaches the limit of connections per address, and a connection that sends the client address header without being a trusted proxy), leave the address out. From all this it can tell how many devices a database has, when each is used, and roughly how much each writes.

A relay that misbehaves can refuse service, lose or delete data, or hold back changes. Devices notice missing and replayed changes, and a relay that shows different devices different histories, when they compare their state. The full list is in the [threat model](https://github.com/cairndb/cairndb/blob/main/spec/threat-model.md).

## Options

Set them as environment variables. The origin and admission are required; sizes are in bytes. The admission keys, `CAIRNDB_RELAY_ADMISSION_TOKEN_MINUTES` and `CAIRNDB_RELAY_DATABASES_PER_SUBJECT` are for `token` only: with another admission, the relay does not start.

| Name | Type | Default | What it does |
|---|---|---|---|
| `CAIRNDB_RELAY_ORIGIN` | URL | required | The relay's public origin, as devices are configured with it, such as `https://relay.example.org`; letter case, the default port and a `/` at the end do not matter. With a path, the relay does not start |
| `CAIRNDB_RELAY_ADMISSION` | `token`, `open` or `closed` | required | Who may create a database |
| `CAIRNDB_RELAY_ADMISSION_KEYS_FILE` | path | none | With `token`: a file of admission keys, each 64 hexadecimal digits, one per line |
| `CAIRNDB_RELAY_ADMISSION_KEYS` | keys, separated by commas | none | With `token`: the admission keys, if not in a file (set only one of the two) |
| `CAIRNDB_RELAY_ADMISSION_TOKEN_MINUTES` | number, at least 1 | 60 | With `token`: how far ahead a token's expiry may be |
| `CAIRNDB_RELAY_DATABASES_PER_SUBJECT` | number, at least 1 | no limit | With `token`: the databases one subject's tokens may create, in all; past it, `quotaExceeded` |
| `CAIRNDB_RELAY_DATABASES_PER_ADDRESS` | number, at least 1 | 10 with `open`, otherwise no limit | The databases one client address may create in a day; past it, `rateLimited` with the wait |
| `CAIRNDB_RELAY_LISTEN` | address and port | `127.0.0.1:8080` (`0.0.0.0:8080` in the image) | Where the relay listens |
| `CAIRNDB_RELAY_STORE` | path | `cairndb-relay.sqlite3` (`/data/cairndb-relay.sqlite3` in the image) | The store's file |
| `CAIRNDB_RELAY_CLIENT_ADDRESS_HEADER` | header name | none | The header the proxy sets to the client's address, such as `X-Forwarded-For` |
| `CAIRNDB_RELAY_TRUSTED_PROXIES` | addresses or networks, separated by commas | `127.0.0.0/8, ::1` | The proxies whose header is read |
| `CAIRNDB_RELAY_ALLOWED_ORIGINS` | origins, separated by commas | none | The web origins whose pages may sync through the relay, such as `https://app.example.org` (see [Let web apps in](#let-web-apps-in)) |
| `CAIRNDB_RELAY_QUOTA_BYTES` | number | 1 GiB | The space one database may use |
| `CAIRNDB_RELAY_MAX_BLOB_BYTES` | number | 1 GiB | The largest file |
| `CAIRNDB_RELAY_SNAPSHOT_GRACE_DAYS` | number, at least 1 | 30 | How long a snapshot is current before the changes it covers are deleted, and how long one no longer current is kept. The relay keeps at most 64 snapshots of a database: past that, the oldest one no longer current is deleted early |
| `CAIRNDB_RELAY_ATTACHMENT_GRACE_DAYS` | number, at least 7 | 30 | How long an attachment's file is kept after a device asks to delete it, counted from the first request that still stands. The requests of a device removed before then fall |
| `CAIRNDB_RELAY_UNFINISHED_UPLOAD_DAYS` | number, at least 1 | 7 | How long an unfinished upload is kept after its last part |
| `CAIRNDB_RELAY_ACCEPT_CLOCK` | `1` or `0` | `0` | Set to `1` for one start to let the relay delete again after the clock warning (see what the relay deletes); remove it afterwards |
| `CAIRNDB_RELAY_MAX_CONNECTIONS` | number | 10000 | Connections open at once; keep it well under the process's limit of open files. Each connection can use memory beyond `CAIRNDB_RELAY_BUFFER_BYTES`: about 0.5 MiB before its device logs in, so about 5 GiB for 10,000, up to about 12 MiB once it has logged in, and at worst about 25 MiB if the device also reads nothing of what the relay sends. Lower it on a host with less memory |
| `CAIRNDB_RELAY_CONNECTIONS_PER_ADDRESS` | number | 32 | Connections one client address may hold; raise it when many devices share an address, such as an office |
| `CAIRNDB_RELAY_TRANSFERS_PER_ADDRESS` | number | 8 | File uploads and downloads one client address may have in flight. The relay allows fewer when they could hold more than a quarter of `CAIRNDB_RELAY_TRANSFER_BYTES`, counting 4 MiB each, but always one: 8 need 128 MiB |
| `CAIRNDB_RELAY_BUFFER_BYTES` | number, at least 20 MiB | 256 MiB | Memory for requests and answers in flight; past it, requests wait. File uploads and downloads have their own share of it (`CAIRNDB_RELAY_TRANSFER_BYTES`), large replies to sync messages another (`CAIRNDB_RELAY_REPLY_BYTES`), and sync messages the rest. So on the relay, a sync message never waits for a slow file transfer or for a device that reads its replies slowly. Other file and snapshot transfers may wait for slow ones. A message is counted once it has been read, so each connection also uses some memory of its own (see `CAIRNDB_RELAY_MAX_CONNECTIONS`) |
| `CAIRNDB_RELAY_TRANSFER_BYTES` | number, at least 4 MiB | half of `CAIRNDB_RELAY_BUFFER_BYTES`, or what leaves 12 MiB if that is less | The share of that memory for file uploads and downloads; at most what leaves 12 MiB for sync messages and their replies. While less than half of it is free, a download comes in parts of 1 MiB instead of 4 |
| `CAIRNDB_RELAY_REPLY_BYTES` | number, at least 6 MiB | half of what `CAIRNDB_RELAY_TRANSFER_BYTES` leaves | The share of that memory for large replies (over 8 KiB) until the device has read them; at most what leaves 6 MiB for sync messages. One client address may hold a quarter of it, or 6 MiB if that is more. When it is all held, or the address holds its part, the relay refuses a large reply with `rateLimited`; the device asks again after a second or more. When it asked for changes, it asks for fewer at once, down to 256 KiB, and its own changes do not wait for them. A few addresses that read slowly can use it all up: at least four with 24 MiB or more, one with 6 MiB. For a relay on the internet, keep it at 24 MiB or more. Raise it when many devices share an address |

The relay's other limits (logins and pairing requests a minute, changes a second per device, entries in a database's list of devices, the race window, its cache of device lists) are in the [program's README](https://github.com/cairndb/cairndb/blob/main/relay/server/program/README.md#configuration). Those of the protocol's own limits may be lowered, never raised; the race window may be set up to an hour, and the cache as large as you like. A value out of range stops the relay at start with a message that names it.

## Let web apps in

A web app syncs from a page on its own origin, such as `https://app.example.org`, which is another origin than the relay's. A browser lets the page's file uploads and downloads through only when the relay allows that origin (CORS). List each origin of your app in `CAIRNDB_RELAY_ALLOWED_ORIGINS`, exactly as the browser shows it: scheme, host, and port if it is not the default.

```sh
CAIRNDB_RELAY_ALLOWED_ORIGINS=https://app.example.org,http://localhost:5173
```

With a list, the relay answers a listed origin with that origin (never `*`, and no cookies), lets in a page on its own origin (`CAIRNDB_RELAY_ORIGIN`) as without a list, and refuses a page on any other origin, its WebSocket connections included. Apps that are not web pages, such as Node, send no origin and are not affected. Without a list, the relay sends no CORS headers and refuses a page on any origin but its own (`CAIRNDB_RELAY_ORIGIN`), its WebSocket connections included, so browsers can sync only from a page on the relay's own origin, and a page elsewhere cannot connect with the person's cookies.

## Limits

- A database that [syncs](sync.md) from the package cannot use token admission yet: your app learns the sync id a token must name only after the package has asked the relay to create the database.
- With open admission, the limit of databases per address is kept in memory: a restart forgets it, and someone with many addresses passes it (see the warning at the top).
- Plain HTTPS requests at `POST /v1/sync`, for devices that cannot keep a WebSocket open, answer 501 for now.
- One relay process serves one store. To serve more devices than one machine can, run more relays, each with its own databases.

## Learn more

- [Glossary](getting-started/glossary.md): the terms these pages use.
- [Security](security.md): what CairnDB protects and what it does not.
- [The relay program's README](https://github.com/cairndb/cairndb/blob/main/relay/server/program/README.md): every setting and every limit, exactly.
- [Sync](https://github.com/cairndb/cairndb/blob/main/spec/sync.md): sections 4 (what the relay serves), [10](https://github.com/cairndb/cairndb/blob/main/spec/sync.md#10-the-relay) (what it stores) and 14 (its limits).
- [Threat model](https://github.com/cairndb/cairndb/blob/main/spec/threat-model.md): what the relay can and cannot do.
