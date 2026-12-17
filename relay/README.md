# relay

The relay: a server that introduces devices to each other, holds encrypted changes for devices that are offline, and will check access in shared spaces. It sees the device list, public keys, the clear headers, mailbox bodies and IP addresses, and sealed bytes, never a key ([threat model 5.1](../spec/threat-model.md#51-metadata-the-relay-sees)). Its protocol is [`spec/sync.md`](../spec/sync.md).

Planned folders ([ADR 0002](../decisions/0002-repository-layout.md)): `server/`, a self-hosted binary and Docker image, and `cloudflare/`, a version for a serverless hosting platform. `server/` holds the relay's logic with no network code (crate `cairndb-relay`, see its README), and in `server/program/` the program that serves it, with its store in SQLite (crate `cairndb-relay-server`); its Docker image and `cloudflare/` are still to come (see the [roadmap](../ROADMAP.md)).
