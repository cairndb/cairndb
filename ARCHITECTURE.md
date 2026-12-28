# Architecture

How CairnDB's code is organised, and the rules every change keeps. The decisions behind it are in [`decisions/`](decisions/), mainly [0002](decisions/0002-repository-layout.md) (repository layout) and [0006](decisions/0006-records-and-queries-foundation.md) (the core on SQLite). Where this file and an accepted decision disagree, the decision wins and this file is fixed.

## 1. Layers

Code is in layers. A layer uses only the layers below it, never one above or beside it. The one exception: an add-on may use the add-ons listed before it in the add-on layer.

| Layer | What | Where |
|---|---|---|
| 0 | **The core**: schemas, records, transactions, the change log, merging, queries, live queries, migrations. Pure logic over SQLite. | `crates/cairndb-core` |
| 1 | **Add-ons**, one crate each: sync, direct sync, shared spaces, presence. Encryption at rest and attachments are modules of the facade instead (layer 2). Each may use the core (the sync crate does not), never the reverse. They are listed in order in `scripts/crate-layers.json`, and one may use the add-ons listed before it (sync uses the cryptography crate). A crate that add-ons share but that is not an add-on itself, such as the cryptography crate, is listed among them, before its users. The list starts with the first add-on. | `crates/cairndb-<add-on>` |
| 2 | **The facade** (`cairndb`): the public Rust API, the platform for native programs, and the add-ons, each behind a cargo feature. Encryption at rest is the facade's `encryption` module (feature `encryption`), the same on native targets and in WebAssembly: its SQLite file layer and key file handling, over the cryptography crate's sealing ([ADR 0011](decisions/0011-encryption.md#2026-12-10-encryption-at-rest-on-the-web)). Sync's host is the facade's `sync` module (feature `sync`): it joins the core and the sync crate's state machine, which do not know each other, keeps the device keys in the encryption module's `KeyStore`, and moves bytes through a `Transport` the program or binding gives. With the `attachments` feature too, the host also uploads the attachment content this device put and downloads the content reads ask for, through the same `Transport`'s blob requests, one part at a time, and deletes from the relay content no record can show again once the writes that named it are stable (its `attachments` module); the core keeps what the running host tells it (its `paddingMinimum`, which the attachments module's prepare reads there rather than reaching into the sync module, and whether the host still lives, so reads say `downloading` only while it does); the core makes a download whole only once its bytes match its address. The core's calls that only the host makes (what sync keeps in the file, the device ids it gives, the transactions it sets aside) are behind the core's `sync` feature, which the facade's `sync` feature turns on. The core's part of attachments (the schema setting, the attachment changes in the change log, their merge, and the calls the attachments add-on builds on, in the core's `attachments` module) is behind the core's `attachments` feature; the facade does not re-export that module, since its calls carry attachment keys and addresses, which no app-facing call gives. The attachments add-on is the facade's `attachments` module (feature `attachments`), as encryption at rest is a module rather than a crate of its own: it seals content with the cryptography crate's stream cipher into the core's device store (`cairn_contents` and its parts, which the core keeps as bytes it never decrypts, with the accounting of what is in use), and opens it again checked against its hash; its calls take and give only what the app may see. The raw change log (`entries_since`, `entries_page`, `apply`, `export_snapshot`, `load_snapshot`) holds attachment keys and addresses too, so it is behind the core's `raw-entries` feature, and the facade's `raw-entries` feature for tests. The core's `sync` feature turns it on for the host, so a native build with the facade's `sync` has these calls on `Database` too, unstable, beside the host's other calls (`write_sync` and the like), as no call an app is meant to use. The WebAssembly crate serves the raw log to `cairndb/testing` only for a test database that `createTestDatabase` made in that open (`Database::created_on_open`), never for an app's database or one that already existed. | `crates/cairndb` |
| 3 | **Bindings**: thin layers that give another language the facade's API. Each is a Rust crate and a package for its language. | `crates/cairndb-wasm` with `bindings/js`; later Swift and Kotlin |
| 3 | **The relay's server**: the relay's logic (crate `cairndb-relay`), as a state machine with no input or output, with the operator's settings and the rules for reading HTTP requests that every server of it shares; it uses the add-on crates, and nothing but tests, the relay's store and the servers that run it (layers 4 and 5) depends on it. | `relay/server` |
| 4 | **The relay's store** (crate `cairndb-relay-sqlite`): what the relay keeps, in one SQLite file, behind the store trait of layer 3. | `relay/server/sqlite` |
| 5 | **The relay's program** (crate `cairndb-relay-server`, program `cairndb-relay`): the relay's logic served over HTTP and WebSocket, with its store in SQLite and, if the operator wants, attachment content in an object storage. Nothing depends on it. | `relay/server/program` |
| 5 | **The relay on Cloudflare** (crate `cairndb-relay-cloudflare`, and a Worker in JavaScript): the same logic and store in a Durable Object. The store reaches the object's SQLite through `cairndb-durable-sqlite`, a crate below it with the names of `rusqlite`. Nothing depends on it. | `relay/server/cloudflare` |
| 4 | **Integrations**: helpers for one framework, built on a binding. | `integrations/react` (npm `@cairndb/react`) |

[`scripts/crate-layers.json`](scripts/crate-layers.json) lists every Rust crate by layer, the add-ons in their order. `scripts/check.sh` fails if a crate depends on a crate in its own layer or above (except that an add-on may use the add-ons listed before it), or has no README. The relay's logic, its store and its two servers are in the cargo workspace and this list ([ADR 0002](decisions/0002-repository-layout.md), amended 2026-12-10, 2026-12-17 and 2026-12-28). Tests may use a crate of a higher layer as a native-only development dependency (the sync crate's protocol test runs its devices through the relay's logic); the layer check leaves development dependencies out.

## 2. The core does no input or output of its own

The core reads no clock, random source, network or environment, and opens no file but its database's own: the database and SQLite's WAL and journal files beside it. It opens them through SQLite, whose file layer the facade or binding installs (SQLite's own natively; OPFS or Node's file system in WebAssembly). A `Platform`, given by the facade or a binding, supplies the clock and the random bytes of ids that are not secret (key material never comes from it: encryption at rest draws its own from the operating system), keeps the write-number record outside the database, and removes a deleted database's files. For encrypted databases it also reads, writes, renames, syncs and locks the files beside the database file (the key file, the swap marker, the lock file); the core uses these only to finish or clean up a change of the files at open (`spec/encryption.md` section 5.8), and to delete a closed encrypted database, which it recognises by its key file's form (length and magic, never its contents); the facade's encryption uses them for its key file. The core does no cryptography: encryption reaches it as a file layer the facade gives at open. The one key it holds is an attachment's, which is part of the attachment change the change log stores (`spec/storage.md` section 15.2); the core keeps it, gives it through no app-facing call but the add-on's, and never uses it. To check a received attachment's stream length it restates the stream's sizes and `padme` (`attachment/stream_length.rs`), and a facade test checks them against the cryptography crate. This keeps the core the same on every platform (native and WebAssembly), and lets tests control time, randomness and failures.

Add-ons that talk to the network (sync) follow the same rule: the protocol logic is a state machine that takes messages in and gives messages out. On a device, the facade's sync host carries out its actions against the core, and the program or binding moves the bytes through the host's `Transport`; the one exception is the transfer of attachment content, whose rules (the order of requests, what each answer means, when to try again, when content is deleted) are in the host's `attachments` module, since every step reads or writes the device store and none changes the protocol's state ([ADR 0008](decisions/0008-attachments.md#2026-12-19-attachment-transfers-in-the-sync-host)); the relay's program, or its Worker on Cloudflare, moves the relay's.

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
- **Order inside a Rust file:** the main type or function first, then what it uses, then tests at the end (`#[cfg(test)] mod tests`). Rust tests that use only the public API go in `tests/`.
- **TypeScript:** one module per concern in `src/`. Inside a file: the exported types first, then the code. A value used while the module loads (a constant, or a class that top-level code uses) is defined before that use; past that, keep each main item near the private code it uses. Node tests go in `test/` (`*.test.ts`), browser tests in `browser-test/`. The repository's own scripts are the exception: a script's tests sit beside it in `scripts/` (`*.test.ts`).

## 5. Add-ons switch on the same way everywhere

Cargo features in Rust, subpath entry points in JavaScript (`cairndb/encryption`, `cairndb/sync`, `cairndb/attachments`), products in Swift, modules in Kotlin. An app that uses no add-on ships none.

In JavaScript, the core and SQLite are one WebAssembly file, and an add-on must be compiled into that same file: encryption at rest is a file layer inside SQLite, and sync reads the core's change log in the same memory. The Rust toolchain cannot yet link separate WebAssembly files together at run time with one shared memory. So add-ons reach JavaScript as builds of that one file:

- The package ships a few prebuilt builds: the core alone, and the sets of add-ons most apps use.
- An app names the add-ons it uses when it opens a database, and the Worker loads the smallest prebuilt build that holds them. A browser downloads only that build.
- An app that wants exactly its own set builds the file with the package's build script and gives the package its address.

The package's files still hold every prebuilt build, so a service worker that caches every file of an app would fetch them all; an app that cares uses its own build. The list of prebuilt builds, and this choice, are recorded in [ADR 0011](decisions/0011-encryption.md#2026-12-10-encryption-at-rest-on-the-web), with the first add-on: for now the core alone, and the core with encryption at rest, sync and attachments, which an app opts into by importing `cairndb/encryption`, `cairndb/sync` or `cairndb/attachments`.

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
| `crates/cairndb/benches/` | benchmarks of the Rust crates (they need the native platform of the facade) |
| `bench/` | benchmarks across languages and their recorded results, once there are any |
