# cairndb (Rust crate)

The public facade crate: the one crate apps depend on. The add-ons are planned; each will be switched on with a cargo feature of this crate.

- **State:** alpha. It re-exports the core's API (`Database`, `Schema`, `Value` and the rest) and adds `SystemPlatform`, the platform for native programs. It is not published to crates.io yet; the JavaScript package is the way in for the alpha.
- **Depends on:** `cairndb-core`; the add-on crates will follow. Only layer 3 may depend on it (the bindings, such as `cairndb-wasm`, and later the relay's server) ([scripts/crate-layers.json](../../scripts/crate-layers.json)).
- **Slow queries:** in development mode, `slowQuery` warnings go to the handler given with `QueryOptions::with_slow_query_handler`, or else to the platform's logger (`SystemPlatform::with_logger`) as `warn` entries. With neither, they are not shown. `Database::set_query_options` replaces all the query options, the handler included; the JavaScript `setQueryOptions` keeps the options it is not given.
- **Features:** `test-platform` re-exports `TestPlatform`, a platform for tests whose random bytes are not secure.
- **Test:** `cargo test -p cairndb`, or every check with `scripts/check.sh`.
- **Benchmarks:** `cargo bench -p cairndb`; see [benches/README.md](benches/README.md).
