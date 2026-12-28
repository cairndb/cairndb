---
title: Run a relay
description: Run the relay that a person's devices sync through, with Docker and Caddy, and know what it can see.
---

# Run a relay

A **relay** is the server that devices [sync](sync.md) through. Each device sends its changes to it, sealed so that only the database's devices can read them, and fetches the changes of the others. You run it yourself: one program, `cairndb-relay`, that keeps everything in one SQLite file. Attachment files can go to [object storage](relay/object-storage.md) instead.

To try sync on your own computer, follow [Sync two devices](sync/first-sync.md#1-start-a-relay) instead: there, one command is enough. This page puts a relay on the internet, on a server of yours. Without a server, you can [run it on Cloudflare](relay/cloudflare.md) with one command.

![Devices reach a proxy over HTTPS. The proxy holds the certificate and passes requests over HTTP to the relay, which keeps one file. Only the proxy is open to the internet.](img/relay-setup.svg)

Devices reach a relay over HTTPS only, and the relay speaks plain HTTP. So a **proxy** stands in front of it, holds the certificate and passes requests on.

## Run it with Docker and Caddy

There is no published image yet: build it from a copy of the [repository](https://github.com/cairndb/cairndb), in its root folder.

```sh
docker build -f relay/server/program/Dockerfile -t cairndb-relay .
```

This Compose file runs the relay beside Caddy, a proxy that gets and renews the certificate by itself:

```yaml file=../relay/server/program/deploy/compose.yaml title="compose.yaml"
```

Put this file beside it:

```text file=../relay/server/program/deploy/Caddyfile title="Caddyfile"
```

1. Replace `relay.example.org` with your relay's name in both files, and point that name at your server's IPv4 address. Give it no IPv6 address (`AAAA` record): the file's network has none, so the relay may count every IPv6 client as one, and they would share one client's limits.
2. Choose who may create databases, as below.
3. Start both with `docker compose up -d`.
4. Open `https://<your relay>/v1/health`: it answers `ok`.

Then give the address to your app: `sync({ relay: "https://relay.example.org" })`.

The Compose file, the `Caddyfile` and the nginx example were checked with each program's own check command, not run by the site's tests. Check them again with your versions. For nginx or another proxy, see [Use another proxy](relay/operate.md#use-another-proxy).

## Choose who may create databases

`CAIRNDB_RELAY_ADMISSION` has no default, so the relay does not start without it:

| Value | Who may create a database | Use it for |
|---|---|---|
| `closed` | no one; the databases already there keep working | a relay for your own devices, once their databases are on it |
| `open` | anyone who reaches the relay, up to 10 a day from one address | your own computer or a private network; briefly, while your own devices create their databases |
| `token` | a device with a token from your app's server | an app with users: see [Admission by token](relay/access.md#admission-by-token) |

:::warning Do not leave a relay on the internet open

Anyone who reaches it can create databases, and someone with many addresses can fill its disk. For an app with users, choose `token`. For your own devices, run it `open` only while they create their databases, then `closed`.

:::

A relay that starts `closed` holds no database and can serve none, so start with `open` where only your devices reach it. [Who may use your relay](relay/access.md) has the details.

## Let web apps in

A browser lets a web page talk to a server on another address only when that server allows it (CORS). List your app's addresses, exactly as the browser shows them:

```sh
CAIRNDB_RELAY_ALLOWED_ORIGINS=https://app.example.org,http://localhost:5173
```

Give the scheme, the host, and the port if it is not the default. Without this list, only a page on the relay's own address can sync, and pages elsewhere are refused, their WebSocket connections included. Apps that are not web pages, such as Node programs, are not affected.

## What the relay sees

![On the left, a device sees a product with its name, price and photo. On the right, the relay sees three sealed boxes, each with a device's id, a number or kind, a size and a time.](img/relay-sees.svg)

Devices seal what they send with keys the relay never has. So the relay **cannot read** your records, their fields, the names of your collections or the content of files. It **cannot change** them either: each change is signed by a device of the database, and devices refuse what does not check.

It still sees:

| About | What the relay sees |
|---|---|
| Databases | Each one's random id, its devices' public keys, and its list of devices: who added whom, and when it stored each entry |
| Keys | Which devices were given which keys (the database's key changes each time a device is removed), and when each device reports what it holds (the report itself is sealed) |
| Changes | Which device sent each one, its number, its padded size, when it arrived, and which key and algorithms sealed it |
| Snapshots (sealed copies of the database for new devices) | Who made each one and when, its size, which changes it covers, and which devices download it |
| Files | The id each is stored under (a hash of its encrypted bytes, which shows nothing of its content), its padded size, who uploaded it and when, who downloads it and when, and who asks to delete it and when |
| Connections | When each device connects, its IP address, and pairing messages (sealed) while a device is added |

[Claims and limits](security/claims.md#what-the-relay-sees) has the full list. From this it can tell how many devices a database has, when each is used, and roughly how much each writes. Three things are less obvious:

- **It can tell when a file is opened**, if devices download files only when your app reads them. Two devices that download one file show that they read the same one, and an upload just after a change shows that this change names the file.
- **It can link one person's databases**: each database's list of devices starts with the keys of the person who created it. The protocol also lets one device sync all its databases over one connection (the JavaScript package opens one per database for now).
- **It keeps no IP address** in its store or its logs, only in memory, for its limits.

Its store holds the ids, keys, lists, reports, changes, snapshots and files, the sessions of logged-in devices and the sealed pairing messages, with the times its rules need, not the time of each change.

A relay that misbehaves can refuse service, lose or delete data, or hold back changes. Devices notice missing and replayed changes, and when they compare their state, a relay that shows different devices different histories. See [Claims and limits](security/claims.md#what-the-relay-can-still-do).

## Limits

- Plain HTTPS requests at `POST /v1/sync`, for devices that cannot keep a WebSocket open, answer 501 for now.
- One relay process serves one store. To serve more devices than one machine can, run more relays, each with its own databases.

## Learn more

- [Run a relay on Cloudflare](relay/cloudflare.md): without a server to look after.
- [Operate a relay](relay/operate.md): backups, upgrades, quotas and what it deletes.
- [Limit what an account stores](relay/accounts.md): for an app with users, such as paid storage.
- [Keep files in object storage](relay/object-storage.md): such as Amazon S3 or Cloudflare R2.
- [Relay options](relay/options.md): every setting.
- [Security](security.md) and the [threat model](https://github.com/cairndb/cairndb/blob/main/spec/threat-model.md)
- [The relay program's README](https://github.com/cairndb/cairndb/blob/main/relay/server/program/README.md): every limit, exactly.
- [Glossary](getting-started/glossary.md)
