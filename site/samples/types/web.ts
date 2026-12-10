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

// #region delete
import { deleteDatabase } from "cairndb";

// a database that no tab has open, by its name: its storage in OPFS is removed
await deleteDatabase({ name: "old-shop" });

// #endregion delete

export { db, scratch };
