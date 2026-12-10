# cairndb (Rust crate)

The public facade crate: the one crate apps depend on. The add-ons are planned; each will be switched on with a cargo feature of this crate.

- **State:** alpha. It re-exports the core's API (`Database`, `Schema`, `Value` and the rest) and adds `SystemPlatform`, the platform for native programs. It is not published to crates.io yet; the JavaScript package is the way in for the alpha.
- **Depends on:** `cairndb-core`; the add-on crates will follow. Only layer 3 may depend on it (the bindings, such as `cairndb-wasm`, and later the relay's server) ([scripts/crate-layers.json](../../scripts/crate-layers.json)).
- **Slow queries:** in development mode, `slowQuery` warnings go to the handler given with `QueryOptions::with_slow_query_handler`, or else to the platform's logger (`SystemPlatform::with_logger`) as `warn` entries. With neither, they are not shown. `Database::set_query_options` changes only the options it is given (`QueryOptions::default().with_*`), as the JavaScript `setQueryOptions` does.
- **Features:** `test-platform` re-exports `TestPlatform`, a platform for tests whose random bytes are not secure; `encryption` adds the `encryption` module, encryption at rest for native programs: the database file and its WAL sealed page by page, with a key file beside them (`spec/encryption.md` section 5).
- **Test:** `cargo test -p cairndb`, or every check with `scripts/check.sh`. [`tests/crash.rs`](tests/crash.rs) kills a process writing to a database 20 times at random moments and checks the database each time (`CAIRNDB_CRASH_KILLS=200` for a long run; `CAIRNDB_CRASH_SEED` the seed). [`tests/scale.rs`](tests/scale.rs), run by [`scripts/scale.sh`](../../scripts/scale.sh), measures a database of a million records; its numbers are in [`benches/README.md`](benches/README.md).
- **Benchmarks:** `cargo bench -p cairndb`; see [benches/README.md](benches/README.md).
