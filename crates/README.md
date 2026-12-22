# crates

The Rust workspace: the public facade crate `cairndb`, the core (records, queries, merging), the cryptography, sync, and the wasm build for the npm package. Planned: direct sync, shared spaces, presence, and builds for the other languages ([roadmap](../ROADMAP.md)).

| Crate | What it is |
|---|---|
| [`cairndb-core/`](cairndb-core/) | The core, layer 0: schemas, records, transactions, the change log and the record tables on SQLite, as [`spec/storage.md`](../spec/storage.md) lays them out. It reads no clock, random source or outside storage itself: a `Platform` given by each binding supplies them, so it builds for `wasm32-unknown-unknown` too. Its tests run the merge vectors of [`spec/vectors/merge/`](../spec/vectors/merge/). |
| [`cairndb-crypto/`](cairndb-crypto/) | The cryptography of encryption and sync, an add-on, layer 1 ([`spec/encryption.md`](../spec/encryption.md)). Not reviewed by an outside security expert. |
| [`cairndb-sync/`](cairndb-sync/) | The sync protocol as a state machine with no network code, an add-on, layer 1 ([`spec/sync.md`](../spec/sync.md)). |
| [`cairndb/`](cairndb/) | The public facade, layer 2: re-exports the core's API, adds `SystemPlatform` for native programs, and holds encryption at rest, attachments and the host that runs sync, each behind a cargo feature. Its [`benches/`](cairndb/benches/) measure CairnDB beside plain SQLite. |
| [`cairndb-wasm/`](cairndb-wasm/) | The WebAssembly build for the npm package, layer 3: the facade's API for JavaScript through `wasm-bindgen`, a `Platform` over the JavaScript clock and random source, and SQLite's storage there (OPFS in browsers, Node's file system in Node). Empty on other targets. The package in [`bindings/js/`](../bindings/js/) builds and loads it. |

The core is one crate with a module per part (schemas, writes, merging, queries, live queries, migrations); it is split when build times or add-ons need it. Each new crate is added to [`scripts/crate-layers.json`](../scripts/crate-layers.json), which enforces that crates depend only downwards.
