// Samples of the pages "Node" (docs/platforms/node.md) and "Database" (docs/core/database.md).
// scripts/run-samples.ts runs it in Node, in a new empty folder.
import assert from "node:assert/strict"; // hide
import { existsSync } from "node:fs"; // hide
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

// #region worker
// the database runs in a worker thread: opening it and large writes do not hold up your app
const orders = await createDatabase({
  name: "orders",
  path: "orders.cairndb",
  deviceFolder: "devices",
  thread: "worker",
  timeout: 10_000, // fail instead of waiting longer than 10 seconds
  collections: {
    orders: {
      schema: {
        primaryKey: "id",
        fields: {
          id: { type: "string" },
          product: { type: "string" },
          amount: { type: "integer" },
        },
      },
    },
  },
});
await orders.collections.orders.insert({ id: "o1", product: "tea", amount: 2n });
await orders.close();
// #endregion worker
assert.equal(existsSync("orders.cairndb.lock"), false); // hide

// #region delete-closed
import { deleteDatabase } from "cairndb";

// a database that is not open, by its location
await deleteDatabase({ name: "shop", path: "shop.cairndb", deviceFolder: "devices" });
// #endregion delete-closed
