# cairndb (npm package)

CairnDB for JavaScript and TypeScript: the npm package `cairndb`. The Rust core runs as WebAssembly, the same build in browsers and in Node.

- **State:** alpha work in progress. Not published.
- **Depends on:** nothing at run time. The wasm file and its glue are built from [`crates/cairndb-wasm/`](../../crates/cairndb-wasm/).
- **Runs in:** browsers with OPFS (the origin private file system) and Web Locks, and Node 22.18 or later. Chromium, Firefox and WebKit are tested through Playwright. WebKit on Windows is not Safari, and Safari itself is not tested yet.

## Use

```ts
import { createDatabase } from "cairndb";

const db = await createDatabase({
  name: "shop",
  collections: {
    products: {
      schema: {
        primaryKey: "id",
        fields: {
          id: { type: "string" },
          name: { type: "string", required: true },
          price: { type: "number" },
          stock: { type: "counter" },
        },
        indexes: [["name"]],
      },
    },
  },
});

await db.products.insert({ id: "tea", name: "Green tea", price: 4.5 });
await db.products.add("tea", "stock", 12);
const cheap = await db.products.find({ where: { price: { $lt: 5 } }, sort: [{ name: "asc" }] }).exec();
const live = db.products.count().subscribe((n) => console.log(n, "products"));
```

- **Where data lives.** In browsers, OPFS (`storage: "opfs"`, the default) or memory. In Node, a file (`path`) or memory (the default). Node keeps each device's write-number record in a per-user folder (`deviceFolder`), outside the database file, so a copied database file is never taken for the same device.
- **Types.** The record, insert and update types come from the schema; `as const` is not needed. Integers and dates are `bigint`. Counters are `bigint`, or decimal strings when they have a `scale`. Bytes are `Uint8Array`. A field with no value is `undefined`. A date can be given as a `Date`.
- **Queries** take the form of [`spec/query.md`](../../spec/query.md): `find`, `findOne` and `count`, each with `.exec()` and `.subscribe()`. A live query gets one update per transaction that changes its result, with the changes from the result before.
- **Writes:** `insert`, `update`, `delete`, `add` (counters), `setAdd` and `setRemove`, and `transaction(tx => { ... })` for several at once. A transaction's body lists its writes synchronously; reads inside a transaction are not supported yet.
- **Conflicts:** a record that is read shows `inConflict`, `conflicts` and `deleteConflict`, and has `resolve` and `resolveDelete`. `find({ hasConflicts: true })` finds such records. Custom merge rules are JavaScript functions (`rules`). In Node, give an object of functions; in browsers, the URL of a module that exports `rules`, since the rules run in the database's Worker.
- **Errors** are classes named for the spec's errors, all extending `CairnDBError` with its `code`: `NotFoundError` (`notFound`), `NoIndexError` (`noIndex`) and the others of [`spec/data-model.md`](../../spec/data-model.md).
- **Tabs.** The tabs of a site share a database: one tab's Worker holds it and the others forward to it, through Web Locks and a BroadcastChannel. When that tab closes, another takes over without losing or repeating a write, and live queries carry on.
- **Tests:** `cairndb/testing` has `createTestDatabase` (a clock the test sets) and `sync`, which syncs databases in the same process. Tests can show merging without a network.

## Build and test

- `pnpm --filter cairndb run build:wasm` builds the wasm file into `src/wasm/` (not committed). It needs the Rust target `wasm32-unknown-unknown`, LLVM clang and `wasm-bindgen-cli` 0.2.129; see [`scripts/README.md`](../../scripts/README.md).
- `pnpm --filter cairndb build` writes `dist/` and prints the package's size.
- `pnpm --filter cairndb test` runs `test/**/*.test.ts` in Node: the API tests, and the query and merge vectors of [`spec/vectors/`](../../spec/vectors/) through the API. Without a wasm build they are skipped.
- `pnpm --filter cairndb run build:browser-test`, then `pnpm --filter cairndb run test:browser`, runs the vectors and the tab tests in headless Chromium, Firefox and WebKit ([`playwright.config.ts`](playwright.config.ts)).
- Every check: `scripts/check.sh`.
