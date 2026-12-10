// Samples of the page "Transactions" (docs/core/transactions.md). Run in Node.
import assert from "node:assert/strict"; // hide
// #region open
import { createDatabase, NotFoundError } from "cairndb";

const db = await createDatabase({
  name: "shop",
  collections: {
    products: {
      schema: {
        primaryKey: "id",
        fields: {
          id: { type: "string" },
          name: { type: "string", required: true },
          stock: { type: "counter" },
        },
      },
    },
    orders: {
      schema: {
        primaryKey: "id",
        fields: {
          id: { type: "string" },
          product: { type: "string", required: true },
          amount: { type: "integer", required: true },
        },
      },
    },
  },
});

await db.collections.products.insert({ id: "tea", name: "Green tea", stock: 12 });
// #endregion open

// #region transaction
const [orderKey] = await db.transaction((tx) => {
  tx.orders.insert({ product: "tea", amount: 2 });
  tx.products.add("tea", "stock", -2);
});
console.log("order", orderKey);
// #endregion transaction
assert.equal(typeof orderKey, "string"); // hide
assert.equal((await db.collections.products.get("tea"))?.stock, 10n); // hide

// #region typed
const [saleKey] = await db.transaction((tx) => {
  tx.products.add("tea", "stock", -1);
  return [tx.orders.insert({ product: "tea", amount: 1 })];
});
console.log("order", saleKey); // a string, the order's key: no check needed before using it
// #endregion typed
const typed: string = saleKey; // hide
assert.equal(typeof typed, "string"); // hide
assert.equal((await db.collections.products.get("tea"))?.stock, 9n); // hide

// #region all-or-nothing
try {
  await db.transaction((tx) => {
    tx.orders.insert({ product: "matcha", amount: 1 });
    tx.products.add("matcha", "stock", -1); // there is no "matcha": fails
  });
} catch (error) {
  if (error instanceof NotFoundError) console.log(error.message);
}
console.log(await db.collections.orders.count().exec()); // 2: the two orders above; the failed transaction stored none
// #endregion all-or-nothing
assert.equal(await db.collections.orders.count().exec(), 2); // hide
await db.close(); // hide
