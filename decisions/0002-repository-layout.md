# 0002. One repository for code, spec, decisions and docs

- **Status:** accepted
- **Date:** 2026-12-09
- **Decided by:** maintainers

## Context

CairnDB has a Rust core, three language bindings, a relay, a protocol spec, documentation and examples. If they live apart, docs and bindings drift from the code they describe.

## Decision

One repository holds everything:

```
crates/        Rust: the public facade crate `cairndb`, the core, and one crate per add-on
bindings/      js (npm `cairndb`), swift (`CairnDB`), kotlin (`cairndb`)
integrations/  framework helpers, such as React hooks
relay/         server/ (self-hosted) and cloudflare/
spec/          the rules, with test vectors every binding runs
decisions/     ADRs
site/          the documentation site
examples/      small complete apps, built in CI
bench/         benchmarks and recorded results
scripts/       release, checks, code generation
```

Rules:

- A behaviour change updates code, `spec/` and its vectors, and the docs page in the same pull request.
- Every crate and package has a README: what it does, what it depends on, how to test it.
- Crates depend only downwards: add-ons use the core, never the reverse.
- Folder names say what is inside. No `utils`, `misc` or `common`.
- Every entity has the same name on every platform: `Database`, `Schema`, `Collection`, `Record`, `Query`, `LiveQuery`, `Space`, `Member`, `Invite`, `File`. No product prefix in code.
- Add-ons switch on the same way everywhere: cargo features in Rust, subpath entry points in JavaScript (`cairndb/sync`), products in Swift, modules in Kotlin.

The documentation site is built from `site/` and deployed on every merge to `main`. Every code sample on it comes from a file that CI compiles or runs.

## Consequences

- One pull request can change the core, the bindings, the spec and the docs together.
- CI must build every language, which makes it slower; caching and per-folder triggers keep it reasonable.

## Options considered

- **A separate docs repository.** Docs drift from code and need a second review. Rejected.
- **One repository per language.** Bindings drift apart and the spec has no single home. Rejected.

## Amendments

### 2026-12-10: benchmarks, binding crates, the relay's server, integrations and attachments

Building phase 1 settled five things this decision left open or got wrong. The rest of it stands.

- **Benchmarks of the Rust crates live beside the facade**, as cargo benchmarks in `crates/cairndb/benches/`. They need the facade's native platform, and a separate crate in `bench/` would have only that one user. `bench/` stays for benchmarks across languages and their recorded results, once there are any.
- **The Rust crate of each binding lives in `crates/`** with the others: `cairndb-wasm` now, the FFI crates for Swift and Kotlin later. `bindings/` holds each language's package, which loads that crate (`bindings/js` loads `cairndb-wasm`).
- **The relay's server joins the cargo workspace and the crate layer check when it is created** (`relay/server`). The workspace takes only `crates/*` until then.
- **Framework helpers belong in `integrations/`.** The React hooks were built in `bindings/react`; they move to `integrations/react` in a later change, keeping the npm name `@cairndb/react`.
- **The `File` entity is now `Attachment`** ([ADR 0008](0008-attachments.md)).

### 2026-12-17: the relay's program

- **The relay's program is its own crate inside `relay/server/`**: `relay/server/program`, crate `cairndb-relay-server`, program `cairndb-relay`. It serves the relay's logic (crate `cairndb-relay`, `relay/server`) over HTTP and WebSocket, with its store in SQLite.
- **The logic stays a crate with no input or output**, which the sync crate's tests use without the network stack.
- **The program is a layer of its own above the relay's logic** in `scripts/crate-layers.json`; nothing depends on it.

### 2026-12-28: the relay on Cloudflare

- **It is in `relay/server/cloudflare/`, not `relay/cloudflare/`**: crate `cairndb-relay-cloudflare` and a Worker in JavaScript. It is a second server of the same relay, beside the program, and uses the same logic and store; a folder beside `server/` would read as another relay.
- **The relay's store is a crate of its own**, `relay/server/sqlite` (crate `cairndb-relay-sqlite`), since both servers keep their data with it. On Cloudflare it reaches the platform's SQLite through `relay/server/cloudflare/sqlite` (crate `cairndb-durable-sqlite`), which has the names of `rusqlite`.
- **What both servers must do the same is in the relay's logic** (crate `cairndb-relay`): the rules of sync, the operator's settings, and how HTTP requests are read and refused. A server moves bytes, and limits what only it can: its connections and memory.
- **In `scripts/crate-layers.json`** the store is above the logic, and both servers are above the store, in one layer.
