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

// #region signals
// close the database when the process is told to stop, so that its lock file is removed
const stop = () => {
  db.close().finally(() => process.exit());
};
process.once("SIGTERM", stop);
process.once("SIGINT", stop);
// #endregion signals
process.off("SIGTERM", stop); // hide
process.off("SIGINT", stop); // hide
await db.collections.products.insert({ id: "tea", name: "Green tea" });

// #region delete
// closes the database, then deletes this device's copy
await db.deleteDatabase();

// #endregion delete

// #region delete-closed
import { deleteDatabase } from "cairndb";

// a database that is not open, by its location
await deleteDatabase({ name: "shop", path: "shop.cairndb", deviceFolder: "devices" });
// #endregion delete-closed
