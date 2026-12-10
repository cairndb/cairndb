# Architecture

How CairnDB's code is organised, and the rules every change keeps. The decisions behind it are in [`decisions/`](decisions/), mainly [0002](decisions/0002-repository-layout.md) (repository layout) and [0006](decisions/0006-records-and-queries-foundation.md) (the core on SQLite). Where this file and an accepted decision disagree, the decision wins and this file is fixed.

## 1. Layers

Code is in layers. A layer uses only the layers below it, never one above or beside it.

| Layer | What | Where |
|---|---|---|
| 0 | **The core**: schemas, records, transactions, the change log, merging, queries, live queries, migrations. Pure logic over SQLite. | `crates/cairndb-core` |
| 1 | **The facade** (`cairndb`): the public Rust API, and the platform for native programs. | `crates/cairndb` |
| 1 | **Add-ons**, one crate each: encryption, sync, direct sync, shared spaces, presence, attachments. Each uses the core, never the reverse. | `crates/cairndb-<add-on>` |
| 2 | **Bindings**: thin layers that give another language the facade's API. | `crates/cairndb-wasm` with `bindings/js`; later Swift and Kotlin |
| 3 | **Integrations**: helpers for one framework, built on a binding. | `bindings/react` |
| — | **The relay**: a server program, using the add-on crates. | `relay/` |

[`scripts/crate-layers.json`](scripts/crate-layers.json) lists every crate's layer, and `scripts/check.sh` fails if a crate depends upwards.

## 2. The core does no input or output of its own

The core reads no clock, random source, file, network or environment. A `Platform`, given by the facade or a binding, supplies them. This keeps the core the same on every platform (native and WebAssembly), and lets tests control time, randomness and failures.

Add-ons that talk to the network (sync) follow the same rule: the protocol logic is a state machine that takes messages in and gives messages out; the binding or the relay moves the bytes.

## 3. One behaviour, one place

- Rules live in the core, once. A binding converts types, errors and events; it does not re-implement a rule. If a binding needs logic, it goes into the core.
- The spec in [`spec/`](spec/) is the source of truth for behaviour. A behaviour change updates the spec, its test vectors and the docs in the same change, and every binding runs the vectors.
- One error type per crate, with the error names of [`spec/data-model.md` section 10](spec/data-model.md#10-errors), the same in every language.
- Every entity has the same name everywhere: `Database`, `Schema`, `Collection`, `Record`, `Query`, `LiveQuery`, and so on.

## 4. Files and modules

- **One concern per module.** A module (a file, or a folder with `mod.rs` or `index.ts`) is named for what it does: `merge/conflicts.rs`, `query/compile.rs`, `live/changes.rs`. No `utils`, `misc`, `helpers` or `common`.
- **A folder per area, a file per part.** An area that grows past a few files becomes a folder (`merge/`, `query/`, `live/`, `migrate/`). Its `mod.rs` says what the area does and holds little code.
- **Size is a signal.** A file past about 800 lines, or one that mixes two concerns, is a candidate to split along its concerns. Splitting is its own change, with no behaviour change.
- **Public surface stays small.** Items are private unless another module needs them; crate-public (`pub(crate)`) before public. The facade decides what is public.
- **Order inside a file:** the main type or function first, then what it uses, then tests at the end (`#[cfg(test)] mod tests`). Rust tests that use only the public API go in `tests/`.
- **TypeScript:** one module per concern in `src/`; Node tests in `test/` (`*.test.ts`); browser tests in `browser-test/`.

## 5. Add-ons switch on the same way everywhere

Cargo features in Rust, subpath entry points in JavaScript (`cairndb/sync-relay`), products in Swift, modules in Kotlin. An app that does not use an add-on does not ship it.

## 6. A library, not an app

CairnDB returns data and helpers; it never decides an app's screens or behaviour. A trade-off for the app is an option with a sensible default and a stated trade-off. Only safety floors are fixed.

## 7. Where else things go

| Folder | What |
|---|---|
| `spec/` | the rules and their test vectors |
| `decisions/` | the architecture decision records |
| `site/` | the documentation site |
| `examples/` | small complete apps, built and tested |
| `scripts/` | checks, release and code generation |
| `crates/cairndb/benches/` | benchmarks (they need the native platform of the facade) |

## 8. Known differences from ADR 0002

ADR 0002 places framework helpers in `integrations/` and benchmarks in `bench/`. The React hooks are in `bindings/react` and the benchmarks in `crates/cairndb/benches/`. This is to be settled one way or the other (move the code, or amend the ADR).
