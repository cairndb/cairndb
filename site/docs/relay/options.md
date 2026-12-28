---
title: Relay options
description: The environment variables of the relay program, with their defaults.
---

# Relay options

You set the relay up with environment variables. Two are required: `CAIRNDB_RELAY_ORIGIN` and `CAIRNDB_RELAY_ADMISSION`. Sizes are in bytes. A value out of range stops the relay at start, with a message that names it.

The relay [on Cloudflare](cloudflare.md#change-a-setting) reads the same names, but gives keys as secrets and refuses to run with `CAIRNDB_RELAY_ADMISSION_KEYS_FILE`, `CAIRNDB_RELAY_ACCOUNT_KEYS_FILE` or `CAIRNDB_RELAY_DATABASES_PER_ADDRESS`. The options about proxies, memory, the store's path and object storage do nothing there.

## Address and storage

| Name | Type | Default | What it does |
|---|---|---|---|
| `CAIRNDB_RELAY_ORIGIN` | URL | required | The relay's public origin, as devices are configured with it, such as `https://relay.example.org`; letter case, the default port and a `/` at the end do not matter. With a path, the relay does not start |
| `CAIRNDB_RELAY_LISTEN` | address and port | `127.0.0.1:8080` (`0.0.0.0:8080` in the image) | Where the relay listens |
| `CAIRNDB_RELAY_STORE` | path | `cairndb-relay.sqlite3` (`/data/cairndb-relay.sqlite3` in the image) | The store's file |
| `CAIRNDB_RELAY_ALLOWED_ORIGINS` | origins, separated by commas | none | The web origins whose pages may sync through the relay, such as `https://app.example.org` (see [Let web apps in](../relay.md#let-web-apps-in)) |

To keep files in Amazon S3, Cloudflare R2 or a like storage, see the options of [object storage](object-storage.md#options).

## Behind a proxy

| Name | Type | Default | What it does |
|---|---|---|---|
| `CAIRNDB_RELAY_CLIENT_ADDRESS_HEADER` | header name | none | The header the proxy sets to the client's address, such as `X-Forwarded-For` |
| `CAIRNDB_RELAY_TRUSTED_PROXIES` | addresses or networks, separated by commas | `127.0.0.0/8, ::1` | The proxies whose header is read |

## Who may create a database

The settings marked "With `token`" are for that admission only: with another one, the relay does not start. See [Who may use your relay](access.md).

| Name | Type | Default | What it does |
|---|---|---|---|
| `CAIRNDB_RELAY_ADMISSION` | `token`, `open` or `closed` | required | Who may create a database |
| `CAIRNDB_RELAY_ADMISSION_KEYS_FILE` | path | none | With `token`: a file of admission keys, each 64 hexadecimal digits, one per line |
| `CAIRNDB_RELAY_ADMISSION_KEYS` | keys, separated by commas | none | With `token`: the admission keys, if not in a file (set only one of the two) |
| `CAIRNDB_RELAY_ADMISSION_TOKEN_MINUTES` | number, at least 1 | 60 | With `token`: how far ahead a token's expiry may be |
| `CAIRNDB_RELAY_DATABASES_PER_SUBJECT` | number, at least 1 | no limit | With `token`: the databases one subject may have; past it, `quotaExceeded` |
| `CAIRNDB_RELAY_DATABASES_PER_ADDRESS` | number, at least 1 | 10 with `open`, otherwise no limit | The databases one client address may create in a day; past it, `rateLimited` with the wait |

## Accounts

All of these need the admission `token`: with another one, the relay does not start. See [Limit what an account stores](accounts.md).

| Name | Type | Default | What it does |
|---|---|---|---|
| `CAIRNDB_RELAY_ACCOUNT_KEYS_FILE` | path | none | A file of account keys, each 64 hexadecimal digits, one per line. With no key, the relay does not serve `/v1/accounts` |
| `CAIRNDB_RELAY_ACCOUNT_KEYS` | keys, separated by commas | none | The account keys, if not in a file (set only one of the two) |
| `CAIRNDB_RELAY_ACCOUNT_BYTES` | number | no limit | The space all databases of one account may use together, unless your server sets another limit for it; at most 2^53 - 1. Each database also keeps its own limit, `CAIRNDB_RELAY_QUOTA_BYTES`. With `0`, an account stores nothing until your server gives it a limit |

## Space and deletion

See [what the relay deletes](operate.md#what-the-relay-deletes).

| Name | Type | Default | What it does |
|---|---|---|---|
| `CAIRNDB_RELAY_QUOTA_BYTES` | number | 1 GiB | The space one database may use |
| `CAIRNDB_RELAY_MAX_BLOB_BYTES` | number | 1 GiB | The largest file |
| `CAIRNDB_RELAY_SNAPSHOT_GRACE_DAYS` | number, at least 1 | 30 | How long a snapshot is current before the changes it covers are deleted, and how long one no longer current is kept. The relay keeps at most 64 snapshots of a database: past that, the oldest one no longer current is deleted early |
| `CAIRNDB_RELAY_ATTACHMENT_GRACE_DAYS` | number, at least 7 | 30 | How long an attachment's file is kept after a device asks to delete it, counted from the first request that still stands. The requests of a device removed before then fall |
| `CAIRNDB_RELAY_UNFINISHED_UPLOAD_DAYS` | number, at least 1 | 7 | How long an unfinished upload is kept after its last part |
| `CAIRNDB_RELAY_ACCEPT_CLOCK` | `1` or `0` | `0` | Set to `1` for one start to let the relay delete again after the clock warning (see what the relay deletes); remove it afterwards |

## Connections and memory

On a host with little memory, lower `CAIRNDB_RELAY_MAX_CONNECTIONS` first.

| Name | Type | Default | What it does |
|---|---|---|---|
| `CAIRNDB_RELAY_MAX_CONNECTIONS` | number | 10000 | Connections open at once. Past it, the relay still answers its health check, and refuses devices, which try again later. Keep it well under the process's limit of open files. Each connection can use memory beyond `CAIRNDB_RELAY_BUFFER_BYTES`: about 0.5 MiB before its device logs in, so about 5 GiB for 10,000, up to about 12 MiB once it has logged in, and at worst about 25 MiB if the device also reads nothing of what the relay sends. Lower it on a host with less memory |
| `CAIRNDB_RELAY_CONNECTIONS_PER_ADDRESS` | number | 32 | Connections one client address may hold; raise it when many devices share an address, such as an office |
| `CAIRNDB_RELAY_SILENCE_CHECK_MINUTES` | number, 0 to 10 | 0 | How often the relay looks for connections that have been silent for 90 seconds, to close them. With `0`, each is closed on time |
| `CAIRNDB_RELAY_TRANSFERS_PER_ADDRESS` | number | 8 | File uploads and downloads one client address may have in flight. The relay allows fewer when they could hold more than a quarter of `CAIRNDB_RELAY_TRANSFER_BYTES`, counting 4 MiB each, but always one: 8 need 128 MiB |
| `CAIRNDB_RELAY_BUFFER_BYTES` | number, at least 20 MiB | 256 MiB | Memory for requests and answers in flight; past it, requests wait. File uploads and downloads have their own share of it (`CAIRNDB_RELAY_TRANSFER_BYTES`), large replies to sync messages another (`CAIRNDB_RELAY_REPLY_BYTES`), and sync messages the rest. So on the relay, a sync message never waits for a slow file transfer or for a device that reads its replies slowly. Other file and snapshot transfers may wait for slow ones. A message is counted once it has been read, so each connection also uses some memory of its own (see `CAIRNDB_RELAY_MAX_CONNECTIONS`) |
| `CAIRNDB_RELAY_TRANSFER_BYTES` | number, at least 4 MiB | half of `CAIRNDB_RELAY_BUFFER_BYTES`, or what leaves 12 MiB if that is less | The share of that memory for file uploads and downloads; at most what leaves 12 MiB for sync messages and their replies. While less than half of it is free, a download comes in parts of 1 MiB instead of 4. With [object storage](object-storage.md), a quarter of it, at least 1 MiB, is for downloads from there |
| `CAIRNDB_RELAY_REPLY_BYTES` | number, at least 6 MiB | half of what `CAIRNDB_RELAY_TRANSFER_BYTES` leaves | The share of that memory for large replies (over 8 KiB) until the device has read them; at most what leaves 6 MiB for sync messages. One client address may hold a quarter of it, or 6 MiB if that is more. When it is all held, or the address holds its part, the relay refuses a large reply with `rateLimited`; the device asks again after a second or more. When it asked for changes, it asks for fewer at once, down to 256 KiB, and its own changes do not wait for them. A few addresses that read slowly can use it all up: at least four with 24 MiB or more, one with 6 MiB. For a relay on the internet, keep it at 24 MiB or more. Raise it when many devices share an address |

## Other limits

The relay's other limits (logins and pairing requests a minute, changes a second per device, entries in a database's list of devices, its cache of device lists) are in the [program's README](https://github.com/cairndb/cairndb/blob/main/relay/server/program/README.md#configuration). Those of the protocol's own limits may be lowered, never raised; the cache may be as large as you like. A value out of range stops the relay at start with a message that names it.

## Learn more

- [Run a relay](../relay.md)
- [Glossary](../getting-started/glossary.md)
