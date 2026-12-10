# cairndb (npm package)

CairnDB for JavaScript and TypeScript: the npm package `cairndb`. The Rust core runs as WebAssembly, the same build in browsers and in Node.

- **State:** alpha (`0.1.0-alpha.1`), on npm under the `alpha` tag: `npm install cairndb@alpha`.
- **Depends on:** nothing at run time. The wasm file and its glue are built from [`crates/cairndb-wasm/`](https://github.com/cairndb/cairndb/tree/main/crates/cairndb-wasm).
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
- **Types.** The record, insert, update and upsert types come from the schema; `as const` is not needed. An upsert needs the key. A collection's (and a transaction's) `add` takes only counters' paths, `setAdd` and `setRemove` only sets' paths with their item type, and `resolve` only the schema's field paths; a schema TypeScript knows only in general takes any path. Integers and dates are `bigint`. Counters are `bigint`, or decimal strings when they have a `scale`. Bytes are `Uint8Array`. A field with no value is `undefined`. A date can be given as a `Date`.
- **Queries** take the form of [`spec/query.md`](https://github.com/cairndb/cairndb/blob/main/spec/query.md): `find`, `findOne` and `count`, each with `.exec()` and `.subscribe()`. A live query gets one update per transaction that changes its result, with the changes from the result before.
- **Writes:** `insert`, `update`, `delete`, `add` (counters), `setAdd` and `setRemove`, and `transaction(tx => { ... })` for several at once. A transaction's body lists its writes synchronously; reads inside a transaction are not supported yet. The transaction resolves with every write's result in order (a key, a bulk write's results, or `undefined`); a body that returns a list of its writes, such as `return [tx.orders.insert(order)]`, gets just their results instead, typed.
- **Upsert and bulk writes** ([`spec/data-model.md`](https://github.com/cairndb/cairndb/blob/main/spec/data-model.md) section 11): `upsert` inserts a record or changes the fields it gives. `bulkInsert`, `bulkUpsert` and `bulkDelete` write a list in one transaction and give one result per item, `{ ok: true, key }` or `{ ok: false, error }`; an item that fails a check is left out and the others are stored. Transactions take the same writes.
- **Local-only collections:** `local: true` in a collection's schema keeps its records on this device; they never sync.
- **Export and import** (section 12): `db.export({ collections? })` gives a `ReadableStream` of JSON Lines text, written in chunks as the database writes it. `db.import(input)` reads one back as one transaction, from a string, bytes, a `Blob`, a `ReadableStream` or an async iterable (such as a Node file stream).
- **Data migrations** ([`spec/migrations.md`](https://github.com/cairndb/cairndb/blob/main/spec/migrations.md)): schema versions may have `migrate` steps. Custom steps call the functions given in `migrations`: in Node an object of functions or a module URL, in browsers the URL of a module exporting `migrations`, which the database's Worker imports. They get exact values (`bigint` for integers and dates) and must return them so; their examples run when the database opens. `functionsBuild` names the version of the functions; changing it tries failed translations again, as `db.retryMigrations()` does. In `development` mode a failing function makes opening fail with `MigrationFailedError`.
- **Events:** `db.on(type, listener)`, or `on: { ... }` in `createDatabase` to miss none while opening: `migrationProgress` (in browsers while the database opens, in Node once it has opened), `migrationFailed`, `quarantine`, `ruleFailure` and `slowQuery`.
- **Logs** (section 13): `log: { callback, level, recordData }` in `createDatabase`. Entries hold no keys or values unless `recordData` is on.
- **Deleting a database:** `db.deleteDatabase()` closes it and deletes this device's copy and its write-number record; `deleteDatabase({ name, path? })` deletes one that is not open. In browsers a tab can delete a database only while no other tab has it open (`DatabaseLockedError`).
- **Conflicts:** a record that is read shows `inConflict`, `conflicts` and `deleteConflict`, and has `resolve` and `resolveDelete`. `find({ hasConflicts: true })` finds such records. Custom merge rules are JavaScript functions (`rules`). In Node, give an object of functions; in browsers, the URL of a module that exports `rules`, since the rules run in the database's Worker.
- **Errors** are classes named for the spec's errors, all extending `CairnDBError` with its `code`, a short `hint` on how to fix it and its `docsAnchor` on the [errors page](https://github.com/cairndb/cairndb/blob/main/site/errors.md) (`errors#not-found`): `NotFoundError` (`notFound`), `NoIndexError` (`noIndex`), `DatabaseLockedError` (`databaseLocked`, the database is open in another process or tab), `StorageFullError` (`storageFull`, nothing was written and the database stays usable) and the others of [`spec/data-model.md`](https://github.com/cairndb/cairndb/blob/main/spec/data-model.md).
- **Tabs.** The tabs of a site share a database: one tab's Worker holds it and the others forward to it, through Web Locks and a BroadcastChannel. When that tab closes, another takes over without losing or repeating a write, and live queries carry on.
- **Tests:** `cairndb/testing` has `createTestDatabase` (a clock the test sets) and `sync`, which syncs databases in the same process. Tests can show merging without a network.

## Build and test

- `pnpm --filter cairndb run build:wasm` builds the wasm file into `src/wasm/` (not committed). It needs the Rust target `wasm32-unknown-unknown`, LLVM clang and `wasm-bindgen-cli` 0.2.129; see [`scripts/README.md`](https://github.com/cairndb/cairndb/blob/main/scripts/README.md).
- `pnpm --filter cairndb build` writes `dist/` and prints the package's size.
- `pnpm --filter cairndb test` runs `test/**/*.test.ts` in Node: the API tests, and the query and merge vectors of [`spec/vectors/`](https://github.com/cairndb/cairndb/tree/main/spec/vectors) through the API. Without a wasm build they are skipped.
- `pnpm --filter cairndb run build:browser-test`, then `pnpm --filter cairndb run test:browser`, runs the vectors, the tab tests and the tests of migrations, export, import and deleting in headless Chromium, Firefox and WebKit ([`playwright.config.ts`](https://github.com/cairndb/cairndb/blob/main/bindings/js/playwright.config.ts)).
- Every check: `scripts/check.sh`.
