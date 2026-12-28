# @cairndb/relay-cloudflare

CairnDB's relay as a Cloudflare Worker: the relay's logic ([`cairndb-relay`](https://github.com/cairndb/cairndb/blob/main/relay/server/README.md)) and store ([`cairndb-relay-sqlite`](https://github.com/cairndb/cairndb/blob/main/relay/server/sqlite/README.md)), the same as in [the relay's program](https://github.com/cairndb/cairndb/blob/main/relay/server/program/README.md), without a server to look after. Devices cannot tell the two apart.

```sh
npx @cairndb/relay-cloudflare@alpha setup shop-relay --app https://app.example.org
```

This makes a folder with the relay's settings and a new admission key, and deploys the relay to your Cloudflare account. The [guide](https://cairndb.github.io/cairndb/relay/cloudflare) has the options, the costs and the limits. The rest of this page is about how the Worker works inside.

## How it works

- **One Durable Object is one relay.** Its SQLite is the relay's store, of at most 10 GB (1 GB on Cloudflare's free plan), and every request of the Worker goes to it. An app too large for one relay deploys one for each account or team, at a host name of its own.
- **Whole attachments move to R2** when the Worker has a bucket bound as `CONTENT`. Without one they stay in the store.
- **It sleeps.** After 10 seconds without a request, Cloudflare drops the object's memory and keeps the WebSockets open. What the relay knew of each connection is kept with its socket, and taken back when the next message comes. While forgetting would let someone pass a limit, such as the logins of the last minute, the object stays awake.
- **No client address is stored.** A limit per address counts by a label of 16 bits, made from the address with a key of the object's own. Tens of thousands of addresses share a label, so now and then two clients share a limit.
- **Each event is one transaction.** Cloudflare sends an answer only when the writes before it are safe on disk. After a fault in the relay's code the object starts again from its store, as the program does.
- **Memory is limited.** An object has 128 MB for everything, so what clients hold is counted, and a few addresses cannot take all of it.
  - Blob transfers have 32 MiB, of which an address may hold 8 and 8 are kept for addresses that have none: at most 100 at once, 8 for an address (`CAIRNDB_RELAY_TRANSFERS_PER_ADDRESS`) and 2 for a session, each at 16 KiB a second or faster.
  - Replies on WebSockets that were not read have 40 MiB for large ones, of which an address may hold 13 and 4 are kept as well, and 8 MiB for small ones, of which an address may hold 2. Connections without a login have 4 MiB of their own, of which an address may hold 256 KiB. The relay sends a `ping` after a large reply or some small ones, and the device's `pong` says that they were read.
  - Past a limit a request is refused with `rateLimited`, and the device tries again. A connection is closed when small messages pass a limit, or when it reads nothing for 5 minutes. It counts until its socket is gone, and what a client left unread when it closed the connection counts for a minute or longer.
  - There are 4,000 connections at most, unless `CAIRNDB_RELAY_MAX_CONNECTIONS` says otherwise: each may hold a few KiB more that are not counted.
- **What is stored of an open connection** is listed in [`spec/sync.md`](https://github.com/cairndb/cairndb/blob/main/spec/sync.md) section 10.1. Cloudflare drops it when the connection closes.

| Where | What |
|---|---|
| `src/` | The relay as an object that JavaScript drives (Rust crate `cairndb-relay-cloudflare`) |
| `sqlite/` | What the store uses of `rusqlite`, over a Durable Object's SQL |
| `worker/` | The Worker: sockets, requests, time, memory, R2 |
| `setup/` | The command that sets a relay up |
| `test/` | The host that runs the Worker on this computer, and the package's own tests |

## What differs from the program

- **Admission `open`** works only on your own computer: its limit of databases a day is counted in memory, which sleep would forget. The Worker refuses to run with it at any other origin.
- **`CAIRNDB_RELAY_DATABASES_PER_ADDRESS`** works only there too, for the same reason. Use `CAIRNDB_RELAY_DATABASES_PER_SUBJECT`.
- **A silent connection** is closed after 90 seconds or up to 10 minutes later, since each check is billed ([`spec/sync.md`](https://github.com/cairndb/cairndb/blob/main/spec/sync.md) section 4.2 allows it). `CAIRNDB_RELAY_SILENCE_CHECK_MINUTES` sets another time.
- **No access hook.** The app's own sign-in token is not read, and not stored.
- **No `goodbye` when it stops.** Cloudflare ends an object without a word, for example when a new version is deployed. Devices connect again by themselves.
- **The R2 bucket must stay.** Once attachments have moved to it, the relay refuses to run without the binding `CONTENT`.
- **A large message** is read whole, up to Cloudflare's 32 MiB, before the relay refuses it. Several at once can use up the memory: the object then starts again, and devices connect again by themselves. Nothing stored is lost.
- **Limits of the network** are Cloudflare's: bare TCP connections and the time to send a request's headers. The variables about memory, the listening address, the store's file, the proxies and the S3 storage do nothing here.

## Configuration

The Worker reads the program's variables by the same names: `CAIRNDB_RELAY_ORIGIN` and `CAIRNDB_RELAY_ADMISSION` are required, and [the program's list](https://github.com/cairndb/cairndb/blob/main/relay/server/program/README.md#configuration) explains the others. Keys go in the secrets `CAIRNDB_RELAY_ADMISSION_KEYS` and `CAIRNDB_RELAY_ACCOUNT_KEYS`; there are no files. A variable may be a text, a number or a boolean. `CAIRNDB_RELAY_ACCEPT_CLOCK=1` holds for one deletion pass, until it is taken away and set again. `CAIRNDB_RELAY_DEVICE_LIST_CACHE_BYTES` is 16 MiB by default here. A variable whose value is wrong makes every request fail with status 500, and the reason is in the Worker's log.

## Build and test

It needs the tools of the npm package's build: Rust with the target `wasm32-unknown-unknown`, clang, and `wasm-bindgen`.

```sh
node scripts/build.ts   # the WebAssembly, into worker/pkg/
node scripts/test.ts    # every test, in Cloudflare's own runtime
```

`scripts/test.ts` runs the Worker's own tests, then the tests of the relay's program and of the npm package's sync against the Worker. It names the program's tests that do not apply here, with the reasons. Nothing in it talks to Cloudflare.
