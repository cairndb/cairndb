# crates

The Rust workspace: the public facade crate `cairndb`, the core (records, queries, merging) and one crate per add-on (encryption, sync, direct sync, shared spaces, presence, files), plus the wasm and FFI builds for the other languages.

| Crate | What it is |
|---|---|
| [`cairndb/`](cairndb/) | The public facade. A placeholder until phase 1. |

The rest of the crate list is set once the records-and-queries foundation is chosen (phase 0, see [ROADMAP.md](../ROADMAP.md)). Each new crate is added to [`scripts/crate-layers.json`](../scripts/crate-layers.json), which enforces that crates depend only downwards.
