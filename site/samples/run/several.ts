// Samples of the page "Several databases" (docs/core/several-databases.md). Run in Node.
import assert from "node:assert/strict"; // hide

// #region several
import { createDatabase } from "cairndb";

const products = {
  schema: { primaryKey: "id", fields: { id: { type: "string" }, name: { type: "string" } } },
} as const;

// the shop's own products, and a supplier's catalogue kept apart
const shop = await createDatabase({ name: "shop", collections: { products } });
const catalogue = await createDatabase({ name: "catalogue", collections: { products } });

await shop.collections.products.insert({ id: "tea", name: "Green tea" });
console.log(await catalogue.collections.products.count().exec()); // 0: each database has its own records
// #endregion several
assert.equal(await catalogue.collections.products.count().exec(), 0);
await shop.close();
await catalogue.close();
