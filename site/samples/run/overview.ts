// Sample of the page "Overview" (docs/getting-started/overview.md). Run in Node.
import assert from "node:assert/strict"; // hide

const printed: unknown[] = []; // hide
const console = { log: (names: unknown) => printed.push(names) }; // hide

// #region overview
import { createDatabase } from "cairndb";

// describe your data
const db = await createDatabase({
  name: "shop",
  collections: {
    products: {
      schema: {
        primaryKey: "id",
        fields: {
          id: { type: "string" },
          name: { type: "string" },
          stock: { type: "counter" },
        },
      },
    },
  },
});

// watch a query: your function runs now, and after each change to the result
db.collections.products
  .find({ where: { stock: { $lt: 5 } } })
  .subscribe((products) => console.log(products.map((p) => p.name)));

// write: the function above prints ["Matcha"]
await db.collections.products.insert({ id: "matcha", name: "Matcha", stock: 3 });
// #endregion overview

await new Promise((resolve) => setTimeout(resolve, 200)); // hide
assert.deepEqual(printed.at(-1), ["Matcha"]); // hide
await db.close(); // hide
