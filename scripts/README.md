# scripts

Repository scripts: checks now; release and code generation later.

| File | What it does |
|---|---|
| `check.sh` | Runs every check. `scripts/check.sh` runs all; `scripts/check.sh rust`, `js` or `repo` runs one group. `scripts/check.sh quick` is a fast subset to run while working (format, lint, Rust tests, the JS tests in Node, spelling; no browsers or site). CI runs the full script. |
| `prepack.ts` | First step of each npm package's `prepack`: removes `dist/`, which the package then builds again, and copies the license files in. |
| `check-crate-layers.ts` | Fails if a crate depends on a crate in the same or a higher layer (an add-on may use the add-ons listed before it), if a workspace crate is not listed in `crate-layers.json`, or if a crate has no `README.md` ([ARCHITECTURE.md section 1](../ARCHITECTURE.md#1-layers)). Its rules are tested in `check-crate-layers.test.ts`. |
| `crate-layers.json` | The workspace crates by layer, lowest first: core, add-ons (in their order), facade, then bindings, the relay's logic, its store and its servers. Add each new crate here. |
| `check-vectors.ts` | Checks every test vector in `spec/vectors/<area>/` against `spec/vectors/<area>.schema.json`, with Ajv. A new area needs its schema. |
| `third-party-notices.ts` | Writes the `THIRD-PARTY-NOTICES.txt` that the npm packages `cairndb` and `@cairndb/relay-cloudflare` and the relay's image ship: the licence texts of every crate compiled into them, from `cargo tree` and `Cargo.lock`, with the notices of C code those crates compile in (from `third-party-notices/` and the crates' sources). With `--check`, fails if the file is out of date. Its pure parts are tested in `third-party-notices.test.ts`. |
| `check-image.sh` | Checks an image of the relay, `scripts/check-image.sh <image>`: it starts on a read-only system, is healthy, keeps its store across a restart, stops cleanly and has its licences. Needs Docker; run by [`relay-image.yml`](../.github/workflows/relay-image.yml), not part of the checks. |
| `packed-install.ts` | Packs `cairndb` and `@cairndb/react` with `npm pack`, installs the tarballs into a new project outside the repository, type-checks the README quickstart and React example there, and runs the quickstart in Node. It also packs `@cairndb/relay-cloudflare`, makes a relay's folder with its command, and bundles the Worker with `wrangler`, without deploying. It needs the npm registry (or an npm cache with React and TypeScript), so `check.sh` runs it only when `PACKED_INSTALL` is set, as CI does. |
| `test-port.ts` | The port of each package's browser-test server: a free one the system gives, so that several checkouts can run the browser tests at once. To fix one, set its variable: `CAIRNDB_JS_TEST_PORT`, `CAIRNDB_REACT_TEST_PORT`, `CAIRNDB_TODO_TEST_PORT` or `CAIRNDB_README_TEST_PORT`. |
| `bench-compare.sh` | Runs the benchmarks at two commits and prints each change: `scripts/bench-compare.sh main` compares the working tree with `main`. Not part of the checks ([`crates/cairndb/benches/README.md`](../crates/cairndb/benches/README.md)). |
| `scale.sh` | Runs the scale test (`crates/cairndb/tests/scale.rs`): 1,000,000 records and 100,000 changes, then opening, queries, export, import and memory. Takes several minutes; not part of the checks ([`crates/cairndb/benches/README.md`](../crates/cairndb/benches/README.md)). |
| `relay-load.sh` | Runs the relay's load test (`relay/server/program/tests/load`): the relay program with hundreds or thousands of devices connected over 127.0.0.1, and what it measured of memory, processor use, logins and writes. Each part takes under three minutes; not part of the checks. |

## The checks

| Group | Checks |
|---|---|
| `rust` | `cargo fmt --check`, `cargo clippy -D warnings`, `cargo test`, crate layers, a build of the crates for `wasm32-unknown-unknown` with clippy for the wasm crate, `cargo deny check` (licenses and advisories, settings in `deny.toml`) |
| `js` | Biome lint and format, TypeScript type checks, the npm package's wasm build, tests (with the query and merge vectors), build, the download size of each wasm build and entry point against its limit (`bindings/js/scripts/check-size.ts`, limits in `bindings/js/size-limits.json`), the README quickstart run as written in Node ([`examples/readme`](../examples/readme/)), and the browser tests in Chromium, Firefox and WebKit (with the README quickstart and the to-do example app); then the documentation site ([`site/`](../site/)): its build, which fails on a broken link or anchor and type-checks the code samples, and the samples run in Node |
| `repo` | Spelling of every Markdown file (cSpell, British English; add words to `.cspell/project-words.txt`), the test vectors against their schemas, the tests of these scripts (`node --test`), a check that the npm package's third-party notices are current, `actionlint` for workflows, `shellcheck` for shell scripts |

## What you need

- Rust through rustup: the toolchain in `rust-toolchain.toml` installs itself.
- Node 22.18 or later, and pnpm through Corepack: run `corepack enable` once (it may need administrator rights). Without it, `check.sh` uses `corepack pnpm`.
- `pnpm install` once, for the JavaScript tools (the `repo` checks need them too). The `repo` group also runs `cargo tree` and `cargo metadata`, which download the crates' sources on the first run.
- For the wasm build: `rustup target add wasm32-unknown-unknown` and LLVM clang with the wasm32 target (on PATH, in `C:/Program Files/LLVM/bin`, or named by `CLANG_DIR`).
- For the npm package's wasm build, also `cargo install wasm-bindgen-cli --version 0.2.129 --locked`.
- For the browser tests: `pnpm --filter cairndb exec playwright install chromium-headless-shell firefox webkit`.
- Optional: `PACKED_INSTALL=1` adds the packed-install check, which needs the network (see `packed-install.ts` above).
- Optional: `cargo install cargo-deny --version 0.22.3 --locked`, `actionlint` and `shellcheck`. Checks whose tool is missing are skipped and listed at the end; CI always runs them (it sets `REQUIRE_WASM` and `REQUIRE_BROWSERS`, which turn those skips into failures).

The scripts are written in Bash and TypeScript. On Windows, run them from Git Bash.
