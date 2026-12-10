// Samples of the pages "Node" (docs/platforms/node.md) and "Database" (docs/core/database.md).
// scripts/run-samples.ts runs it in Node, in a new empty folder.
// #region file
import { createDatabase } from "cairndb";

// Node: keep the database in a file; its folder must exist
const db = await createDatabase({
  name: "shop",
  path: "shop.cairndb",
  deviceFolder: "devices", // optional: where this device's write numbers are kept
  collections: {
    products: {
      schema: { primaryKey: "id", fields: { id: { type: "string" }, name: { type: "string" } } },
    },
  },
});
// #endregion file
await db.products.insert({ id: "tea", name: "Green tea" });

// #region delete
// closes the database, then deletes this device's copy
await db.deleteDatabase();

// #endregion delete

// #region delete-closed
import { deleteDatabase } from "cairndb";

// a database that is not open, by its location
await deleteDatabase({ name: "shop", path: "shop.cairndb", deviceFolder: "devices" });
// #endregion delete-closed
