# crates

The Rust workspace: the public facade crate `cairndb`, the core (records, queries, merging) and one crate per add-on (encryption, sync, direct sync, shared spaces, presence, attachments), plus the wasm and FFI builds for the other languages.

| Crate | What it is |
|---|---|
| [`cairndb/`](cairndb/) | The public facade. A placeholder until phase 1. |

The rest of the crate list is set in phase 1, on the foundation chosen in [ADR 0006](../decisions/0006-records-and-queries-foundation.md) (see [ROADMAP.md](../ROADMAP.md)). Each new crate is added to [`scripts/crate-layers.json`](../scripts/crate-layers.json), which enforces that crates depend only downwards.
