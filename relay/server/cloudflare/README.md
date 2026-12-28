# The relay on Cloudflare (Rust crate `cairndb-relay-cloudflare`)

CairnDB's relay as a Cloudflare Worker: the relay's logic ([`cairndb-relay`](../README.md)) and store ([`cairndb-relay-sqlite`](../sqlite/README.md)), the same as in [the relay's program](../program/README.md), without a server to look after. Devices cannot tell the two apart.

There is no setup guide yet: this folder has the Worker and its tests, which run on your own computer.

## How it works

- **One Durable Object is one relay.** Its SQLite is the relay's store, of at most 10 GB, and every request of the Worker goes to it. An app too large for one relay deploys one for each account or team, at a host name of its own.
- **Whole attachments move to R2** when the Worker has a bucket bound as `CONTENT`. Without one they stay in the store.
- **It sleeps.** After 10 seconds without a request, Cloudflare drops the object's memory and keeps the WebSockets open. What the relay knew of each connection is kept with its socket, and taken back when the next message comes. While forgetting would let someone pass a limit, such as the logins of the last minute, the object stays awake.
- **No client address is stored.** A limit per address counts by a label of 16 bits, made from the address with a key of the object's own. Tens of thousands of addresses share a label, so now and then two clients share a limit.
- **Each event is one transaction.** Cloudflare sends an answer only when the writes before it are safe on disk.

| Where | What |
|---|---|
| `src/lib.rs` | The relay as an object that JavaScript drives |
| `sqlite/` | What the store uses of `rusqlite`, over a Durable Object's SQL |
| `worker/` | The Worker: sockets, requests, time, transactions, R2 |
| `test/` | The host that runs the Worker on this computer, and the Worker's own tests |

## What differs from the program

- **Admission `open`** works only on your own computer: its limit of databases a day is counted in memory, which sleep would forget. The Worker refuses to run with it at any other origin.
- **A silent connection** is closed after 90 seconds or up to 10 minutes later, since each check is billed ([`spec/sync.md`](../../../spec/sync.md) section 4.2 allows it).
- **A large message** is read whole, up to Cloudflare's 32 MiB, before the relay refuses it.
- **Limits of the network** are Cloudflare's: slow clients, bare TCP connections and memory for bytes in flight. The variables about them, the listening address, the store's file, the proxies and the S3 storage do nothing here.

## Configuration

The Worker reads the program's variables by the same names: `CAIRNDB_RELAY_ORIGIN` and `CAIRNDB_RELAY_ADMISSION` are required, and [the program's list](../program/README.md#configuration) explains the others. Keys go in the secrets `CAIRNDB_RELAY_ADMISSION_KEYS` and `CAIRNDB_RELAY_ACCOUNT_KEYS`; there are no files. `CAIRNDB_RELAY_DEVICE_LIST_CACHE_BYTES` is 16 MiB by default here. A variable whose value is wrong makes every request fail with status 500, and the reason is in the Worker's log.

## Build and test

It needs the tools of the npm package's build: Rust with the target `wasm32-unknown-unknown`, clang, and `wasm-bindgen`.

```sh
node scripts/build.ts   # the WebAssembly, into worker/pkg/
node scripts/test.ts    # every test, in Cloudflare's own runtime
```

`scripts/test.ts` runs the Worker's own tests, then the tests of the relay's program and of the npm package's sync against the Worker. It names the five of the program's tests that do not apply here, with the reasons. Nothing in it talks to Cloudflare.
