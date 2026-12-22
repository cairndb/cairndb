# relay

The relay: a server that introduces devices to each other, holds encrypted changes for devices that are offline, and will check access in shared spaces. It sees the device list, public keys, the clear headers, mailbox bodies and IP addresses, and sealed bytes, never a key ([threat model 5.1](../spec/threat-model.md#51-metadata-the-relay-sees)). Its protocol is [`spec/sync.md`](../spec/sync.md).

| Folder | What it is |
|---|---|
| [`server/`](server/) | The relay's logic, with no network code (crate `cairndb-relay`) |
| [`server/program/`](server/program/) | The program that serves it, with its store in SQLite (crate `cairndb-relay-server`), and a `Dockerfile` for its image |

Build the program or its image from this repository: neither is published yet. The [operator guide](../site/docs/relay.md) shows how to run it. Planned: `cloudflare/`, a version for a serverless hosting platform ([ADR 0002](../decisions/0002-repository-layout.md), [roadmap](../ROADMAP.md)).
