# cairndb-relay-sqlite

The store of CairnDB's relay in one SQLite file: `SqliteStore`, which implements the relay's `RelayStore`.

- **Depends on:** `cairndb-relay` (the trait it implements), `cairndb-sync`, `sha2`, and `rusqlite`; on Cloudflare, [`cairndb-durable-sqlite`](../cloudflare/sqlite/README.md) in its place.
- **Test:** `cargo test -p cairndb-relay-sqlite`, with power cuts at every write (`src/power_cut.rs`). On Cloudflare, the tests of [the Worker](../cloudflare/README.md) use it.

It is a part of the relay, not a library to use by itself. To run a relay, see [the relay's program](../program/README.md).
