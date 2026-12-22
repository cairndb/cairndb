# cairndb (npm package)

CairnDB for JavaScript and TypeScript: the npm package `cairndb`. The Rust core runs as WebAssembly, the same build in browsers and in Node.

- **State:** alpha (`0.1.0-alpha.1`), **not published on npm yet**. Once it is, install it with `npm install cairndb@alpha`; until then, build it from this repository (see "Build and test" below), run `npm pack` in its folder, and install the `.tgz` file in your app with `npm install <path to the .tgz>`.
- **Depends on:** one package, `ws`, the WebSocket that sync uses in Node; browsers use their own. The wasm file and its glue are built from [`crates/cairndb-wasm/`](https://github.com/cairndb/cairndb/tree/main/crates/cairndb-wasm).
- **Runs in:** browsers with OPFS (the origin private file system) and Web Locks, and Node 22.18 or later. Chromium, Firefox and WebKit are tested through Playwright. WebKit on Windows is not Safari, and Safari itself is not tested yet.

## Use

Start with the [quickstart](https://github.com/cairndb/cairndb#quickstart): it opens a database, stores, queries and observes records, and resolves a conflict. A test runs it as written, in Node and in browsers.

The package has three add-ons and a tool for tests. An app downloads only what it imports:

| Import | What it gives |
|---|---|
| `cairndb` | The database: [collections](https://github.com/cairndb/cairndb/blob/main/site/docs/core/collections.md), [queries](https://github.com/cairndb/cairndb/blob/main/site/docs/core/queries.md), [live queries](https://github.com/cairndb/cairndb/blob/main/site/docs/core/live-queries.md), [transactions](https://github.com/cairndb/cairndb/blob/main/site/docs/core/transactions.md), [conflicts](https://github.com/cairndb/cairndb/blob/main/site/docs/core/conflicts.md), [migrations](https://github.com/cairndb/cairndb/blob/main/site/docs/core/schema-changes.md) |
| `cairndb/encryption` | [Encryption at rest](https://github.com/cairndb/cairndb/blob/main/site/docs/encryption-at-rest.md) |
| `cairndb/sync` | [End-to-end encrypted sync](https://github.com/cairndb/cairndb/blob/main/site/docs/sync.md) between one person's devices, through a relay you run |
| `cairndb/attachments` | [Attachments](https://github.com/cairndb/cairndb/blob/main/site/docs/attachments.md): files kept with records |
| `cairndb/testing` | [Test databases](https://github.com/cairndb/cairndb/blob/main/site/docs/core/testing.md) that merge in one process, with a clock the test sets |

The add-ons share one larger wasm build, about 560 KB more (gzipped). The encryption has **not been reviewed by an outside security expert**: see [Security](https://github.com/cairndb/cairndb/blob/main/site/docs/security.md).

Good to know:

- **Where data lives.** In browsers, the site's private storage (OPFS), shared by all its tabs. In Node, a file (`path`) or memory (the default). See [Web](https://github.com/cairndb/cairndb/blob/main/site/docs/platforms/web.md) and [Node](https://github.com/cairndb/cairndb/blob/main/site/docs/platforms/node.md).
- **One process at a time.** In Node, a lock file beside the database file keeps a second process out. If a lock is left behind that CairnDB cannot take over by itself, the error names the files to delete ([the lock file](https://github.com/cairndb/cairndb/blob/main/site/docs/platforms/node.md#the-lock-file)).
- **Types come from the schema.** Integers and dates are `bigint`. Counters are `bigint`, or decimal strings when they have a `scale`. Bytes are `Uint8Array`, and a field with no value is `undefined`. See [Schema](https://github.com/cairndb/cairndb/blob/main/site/docs/core/schema.md).
- **Errors are classes** that extend `CairnDBError`, each with a `code`, a `hint` on how to fix it, and its place on the [errors page](https://github.com/cairndb/cairndb/blob/main/site/errors.md).
- **Every option** of `createDatabase` is on [Database options](https://github.com/cairndb/cairndb/blob/main/site/docs/core/database-options.md), and every sync option on [Sync options and status](https://github.com/cairndb/cairndb/blob/main/site/docs/sync/options.md).

All the documentation is in [`site/docs/`](https://github.com/cairndb/cairndb/blob/main/site/docs/getting-started/overview.md); the documentation site is not online yet.

## Build and test

- `pnpm --filter cairndb run build:wasm` builds the wasm file into `src/wasm/`, and the build with encryption into `src/wasm/encryption/` (not committed). It needs the Rust target `wasm32-unknown-unknown`, LLVM clang and `wasm-bindgen-cli` 0.2.129; see [`scripts/README.md`](https://github.com/cairndb/cairndb/blob/main/scripts/README.md).
- `pnpm --filter cairndb build` writes `dist/` and prints the package's size.
- `pnpm --filter cairndb test` runs `test/**/*.test.ts` in Node: the API tests, and the query and merge vectors of [`spec/vectors/`](https://github.com/cairndb/cairndb/tree/main/spec/vectors) through the API. Without a wasm build they are skipped.
- `pnpm --filter cairndb run build:browser-test`, then `pnpm --filter cairndb run test:browser`, runs the vectors, the tab tests and the tests of migrations, export, import and deleting in headless Chromium, Firefox and WebKit ([`playwright.config.ts`](https://github.com/cairndb/cairndb/blob/main/bindings/js/playwright.config.ts)).
- Every check: `scripts/check.sh`.
