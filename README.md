# CairnDB

A local-first database with end-to-end encrypted sync and collaboration, for web, desktop, iOS and Android.

For private data owned by people and teams that must keep working offline. Not for public data, one central truth, or huge shared datasets ([is CairnDB right for you?](decisions/0001-scope.md)).

> **Status: design stage.** Nothing here is usable yet. The decisions so far are in [`decisions/`](decisions/) and the plan is in [ROADMAP.md](ROADMAP.md).

## What it will do

- **Store** records in collections with schemas, indexes and queries, on the device, fully offline.
- **Merge** changes made on different devices without a server. Each field has a merge rule; by default, values changed at the same time on two devices are both kept and the record is marked as in conflict, as in git, so nothing is lost silently ([ADR 0005](decisions/0005-field-merge-rules.md)).
- **Encrypt** data before it leaves the device, and on disk.
- **Sync** through a relay that only sees encrypted bytes, and directly between devices when they can reach each other.
- **Share** spaces with other people: invites, roles, removal, live cursors.

Every part after storage is an optional add-on: an app takes only what it needs.

## Platforms (planned)

| Platform | Package |
|---|---|
| Rust | crate `cairndb` |
| JavaScript and TypeScript (browser, Node, desktop web views) | npm `cairndb` |
| iOS and macOS | Swift package `CairnDB` |
| Android | Maven `cairndb` |

All of them run the same Rust core.

## Repository

| Folder | Holds |
|---|---|
| [`crates/`](crates/) | the Rust core and its add-ons |
| [`bindings/`](bindings/) | the JavaScript, Swift and Kotlin packages |
| [`relay/`](relay/) | the relay, self-hosted and on Cloudflare |
| [`spec/`](spec/) | the exact rules: data format, protocol, queries, with shared test cases |
| [`decisions/`](decisions/) | architecture decision records: what was decided and why |
| [`site/`](site/) | the documentation site |
| [`examples/`](examples/) | small complete apps |

## Contributing

Read [CONTRIBUTING.md](CONTRIBUTING.md). Questions go to [SUPPORT.md](SUPPORT.md); security reports follow [SECURITY.md](SECURITY.md).

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option. Unless you state otherwise, any contribution you submit for inclusion is dual licensed as above, without any additional terms or conditions.
