# crates

The Rust workspace: the public facade crate `cairndb`, the core (records, queries, merging) and the wasm build for the npm package. Planned: one crate per add-on (encryption, sync, direct sync, shared spaces, presence, attachments) and builds for the other languages ([roadmap](../ROADMAP.md)).

| Crate | What it is |
|---|---|
| [`cairndb-core/`](cairndb-core/) | The core, layer 0: schemas, records, transactions, the change log and the record tables on SQLite, as [`spec/storage.md`](../spec/storage.md) lays them out. It reads no clock, random source or outside storage itself: a `Platform` given by each binding supplies them, so it builds for `wasm32-unknown-unknown` too. Its tests run the merge vectors of [`spec/vectors/merge/`](../spec/vectors/merge/). |
| [`cairndb/`](cairndb/) | The public facade, layer 2: re-exports the core's API and adds `SystemPlatform` for native programs. Its [`benches/`](cairndb/benches/) measure CairnDB beside plain SQLite. |
| [`cairndb-wasm/`](cairndb-wasm/) | The WebAssembly build for the npm package, layer 3: the facade's API for JavaScript through `wasm-bindgen`, a `Platform` over the JavaScript clock and random source, and SQLite's storage there (OPFS in browsers, Node's file system in Node). Empty on other targets. The package in [`bindings/js/`](../bindings/js/) builds and loads it. |

The core is one crate with a module per part (schemas, writes, merging, queries, live queries, migrations); it is split when build times or add-ons need it. Each add-on will be its own crate. Each new crate is added to [`scripts/crate-layers.json`](../scripts/crate-layers.json), which enforces that crates depend only downwards.
