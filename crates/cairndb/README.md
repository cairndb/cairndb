# cairndb (Rust crate)

The public facade crate: the one crate apps depend on. Add-ons are switched on with cargo features.

- **State:** placeholder. It exports only `VERSION` until the core arrives in phase 1.
- **Depends on:** nothing yet. It will depend on the core and the add-on crates; nothing may depend on it ([scripts/crate-layers.json](../../scripts/crate-layers.json)).
- **Test:** `cargo test -p cairndb`, or every check with `scripts/check.sh`.
