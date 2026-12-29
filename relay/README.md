# relay

The relay: a server that introduces devices to each other, holds encrypted changes for devices that are offline, and will check access in shared spaces. It sees the device list, public keys, the clear headers, mailbox bodies and IP addresses, and sealed bytes, never a key ([threat model 5.1](../spec/threat-model.md#51-metadata-the-relay-sees)). Its protocol is [`spec/sync.md`](../spec/sync.md).

| Folder | What it is |
|---|---|
| [`server/`](server/) | The relay's logic, with no network code (crate `cairndb-relay`) |
| [`server/program/`](server/program/) | The program that serves it, with its store in SQLite (crate `cairndb-relay-server`), and a `Dockerfile` for its image |
| [`server/sqlite/`](server/sqlite/) | The relay's store in SQLite, which both servers use (crate `cairndb-relay-sqlite`) |
| [`server/cloudflare/`](server/cloudflare/) | The relay as a Cloudflare Worker, without a server to look after (crate `cairndb-relay-cloudflare`) |

The program's image is `ghcr.io/cairndb/cairndb-relay`; the program itself is built from this repository. The [operator guide](../site/docs/relay.md) shows how to run it. The [Cloudflare guide](../site/docs/relay/cloudflare.md) sets the relay up there with one command, from the npm package `@cairndb/relay-cloudflare` (from 0.1.0-alpha.2).
