# scripts

Repository scripts: checks now; release and code generation later.

| File | What it does |
|---|---|
| `check.sh` | Runs every check. `scripts/check.sh` runs all; `scripts/check.sh rust`, `js` or `repo` runs one group. CI runs the same script. |
| `prepack.ts` | First step of each npm package's `prepack`: removes `dist/`, which the package then builds again, and copies the license files in. |
| `check-crate-layers.ts` | Fails if a crate depends on a crate in the same or a higher layer. |
| `crate-layers.json` | The workspace crates by layer, lowest first. Add each new crate here. |
| `bench-compare.sh` | Runs the benchmarks at two commits and prints each change: `scripts/bench-compare.sh main` compares the working tree with `main`. Not part of the checks ([`crates/cairndb/benches/README.md`](../crates/cairndb/benches/README.md)). |

## The checks

| Group | Checks |
|---|---|
| `rust` | `cargo fmt --check`, `cargo clippy -D warnings`, `cargo test`, crate layers, a build of the crates for `wasm32-unknown-unknown` with clippy for the wasm crate, `cargo deny check` (licenses and advisories, settings in `deny.toml`) |
| `js` | Biome lint and format, TypeScript type checks, the npm package's wasm build, tests (with the query and merge vectors), build, the README quickstart run as written in Node ([`examples/readme`](../examples/readme/)), and the browser tests in Chromium, Firefox and WebKit (with the README quickstart and the to-do example app) |
| `repo` | Spelling of every Markdown file (cSpell, British English; add words to `.cspell/project-words.txt`), `actionlint` for workflows, `shellcheck` for shell scripts |

## What you need

- Rust through rustup: the toolchain in `rust-toolchain.toml` installs itself.
- Node 22.18 or later, and pnpm through Corepack: run `corepack enable` once (it may need administrator rights). Without it, `check.sh` uses `corepack pnpm`.
- `pnpm install` once, for the JavaScript tools.
- For the wasm build: `rustup target add wasm32-unknown-unknown` and LLVM clang with the wasm32 target (on PATH, in `C:/Program Files/LLVM/bin`, or named by `CLANG_DIR`).
- For the npm package's wasm build, also `cargo install wasm-bindgen-cli --version 0.2.129 --locked`.
- For the browser tests: `pnpm --filter cairndb exec playwright install chromium-headless-shell firefox webkit`.
- Optional: `cargo install cargo-deny --locked`, `actionlint` and `shellcheck`. Checks whose tool is missing are skipped and listed at the end; CI always runs them (it sets `REQUIRE_WASM` and `REQUIRE_BROWSERS`, which turn those skips into failures).

The scripts are written in Bash and TypeScript. On Windows, run them from Git Bash.
