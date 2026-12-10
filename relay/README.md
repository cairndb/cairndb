# relay

Planned: the relay, a server that will introduce devices to each other, hold encrypted changes for devices that are offline, and check access in shared spaces. It will only ever see encrypted bytes. Its protocol is being written in [`spec/sync.md`](../spec/sync.md).

Planned folders ([ADR 0002](../decisions/0002-repository-layout.md)): `server/`, a self-hosted binary and Docker image, and `cloudflare/`, a version for a serverless hosting platform. Nothing is built here yet; see the [roadmap](../ROADMAP.md).
