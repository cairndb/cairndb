# scripts

Repository scripts: checks now; release and code generation later.

| File | What it does |
|---|---|
| `check.sh` | Runs every check. `scripts/check.sh` runs all; `scripts/check.sh rust`, `js` or `repo` runs one group. CI runs the same script. |
| `check-crate-layers.ts` | Fails if a crate depends on a crate in the same or a higher layer. |
| `crate-layers.json` | The workspace crates by layer, lowest first. Add each new crate here. |

## The checks

| Group | Checks |
|---|---|
| `rust` | `cargo fmt --check`, `cargo clippy -D warnings`, `cargo test`, crate layers, a build of the core for `wasm32-unknown-unknown`, `cargo deny check` (licenses and advisories, settings in `deny.toml`) |
| `js` | Biome lint and format, TypeScript type checks, tests, build |
| `repo` | Spelling of every Markdown file (cSpell, British English; add words to `.cspell/project-words.txt`), `actionlint` for workflows, `shellcheck` for shell scripts |

## What you need

- Rust through rustup: the toolchain in `rust-toolchain.toml` installs itself.
- Node 22.18 or later, and pnpm through Corepack: run `corepack enable` once (it may need administrator rights). Without it, `check.sh` uses `corepack pnpm`.
- `pnpm install` once, for the JavaScript tools.
- For the wasm build: `rustup target add wasm32-unknown-unknown` and LLVM clang with the wasm32 target (on PATH, in `C:/Program Files/LLVM/bin`, or named by `CLANG_DIR`).
- Optional: `cargo install cargo-deny --locked`, `actionlint` and `shellcheck`. Checks whose tool is missing are skipped and listed at the end; CI always runs them.

The scripts are written in Bash and TypeScript. On Windows, run them from Git Bash.
