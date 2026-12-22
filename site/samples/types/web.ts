// Samples of the pages "Web" (docs/platforms/web.md) and "Database" (docs/core/database.md). Type-checked by the site's build; the
// browser behaviour is tested in bindings/js (Playwright, three browsers).

// #region rules
import { createDatabase } from "cairndb";

const collections = {
  products: {
    schema: {
      primaryKey: "id",
      fields: { id: { type: "string" }, price: { type: "number", conflicts: "custom:highest" } },
    },
  },
} as const;

// the database's Worker imports the custom rules from this module
const db = await createDatabase({ name: "shop", collections, rules: "/rules.js" });
// #endregion rules

// #region memory
// kept in this tab's memory only, gone when the tab closes: for previews and tests
const scratch = await createDatabase({ name: "scratch", storage: "memory", collections });

// #endregion memory

// #region open
// kept in the browser's storage for your site
const shop = await createDatabase({ name: "shop", collections });
// #endregion open

// #region persist
const kept = await navigator.storage.persist(); // true if the browser agreed
// #endregion persist
console.log(kept);

// #region place
// your bundler moved the package's files: say where they are
const placed = await createDatabase({
  name: "shop",
  collections, // your collections, as in any other open
  workerUrl: "/assets/cairndb/worker.js", // the whole dist folder is served at /assets/cairndb/
  wasmUrl: "https://cdn.example.com/cairndb/cairndb_wasm_bg.wasm",
  folder: "myapp/databases", // an OPFS folder kept for CairnDB's databases
});
// #endregion place

// #region main-thread
// no Worker: the database runs in the page itself, in memory only
const preview = await createDatabase({
  name: "preview",
  storage: "memory",
  thread: "main",
  collections,
});

// #endregion main-thread

// #region delete
import { deleteDatabase } from "cairndb";

// a database that no tab has open, by its name: its storage in OPFS is removed
await deleteDatabase({ name: "old-shop" });

// #endregion delete

export { db, placed, preview, scratch, shop };
