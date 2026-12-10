// Samples of the page "Database" (docs/core/database.md). scripts/run-samples.ts runs it in Node,
// in a new empty folder.
import assert from "node:assert/strict"; // hide

// #region open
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
        },
      },
    },
  },
});

await db.collections.products.insert({ id: "tea", name: "Green tea", price: 4.5 });
// #endregion open
assert.equal((await db.collections.products.get("tea"))?.name, "Green tea"); // hide

// #region close
await db.close();
// #endregion close
