# crates

The Rust workspace: the public facade crate `cairndb`, the core (records, queries, merging) and one crate per add-on (encryption, sync, direct sync, shared spaces, presence, attachments), plus the wasm build and the FFI builds for the other languages.

| Crate | What it is |
|---|---|
| [`cairndb-core/`](cairndb-core/) | The core, layer 0: schemas, records, transactions, the change log and the record tables on SQLite, as [`spec/storage.md`](../spec/storage.md) lays them out. It reads no clock, random source or outside storage itself: a `Platform` given by each binding supplies them, so it builds for `wasm32-unknown-unknown` too. Its tests run the merge vectors of [`spec/vectors/merge/`](../spec/vectors/merge/). |
| [`cairndb/`](cairndb/) | The public facade, layer 1: re-exports the core's API and adds `SystemPlatform` for native programs. Its [`benches/`](cairndb/benches/) measure CairnDB beside plain SQLite. |
| [`cairndb-wasm/`](cairndb-wasm/) | The WebAssembly build for the npm package, layer 2: the facade's API for JavaScript through `wasm-bindgen`, a `Platform` over the JavaScript clock and random source, and SQLite's storage there (OPFS in browsers, Node's file system in Node). Empty on other targets. The package in [`bindings/js/`](../bindings/js/) builds and loads it. |

The core is one crate with a module per part; it is split when build times or add-ons need it. Merging, queries and live queries arrive as modules of the core in later phase 1 stages, and add-ons as their own crates. Each new crate is added to [`scripts/crate-layers.json`](../scripts/crate-layers.json), which enforces that crates depend only downwards.
