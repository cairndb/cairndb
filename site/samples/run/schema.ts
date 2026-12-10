// Samples of the page "Schema" (docs/core/schema.md). scripts/run-samples.ts runs it in Node.
import assert from "node:assert/strict"; // hide

// #region schema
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
          takings: { type: "counter", scale: 2 }, // exact amounts: "12.50"
          tags: { type: "array", items: "string", conflicts: "set" },
          added: { type: "date" },
          onSale: { type: "boolean", default: false },
          supplier: {
            type: "object",
            fields: { name: { type: "string" }, country: { type: "string" } },
          },
        },
        indexes: [["name"], ["price"]],
      },
    },
  },
});
// #endregion schema

// #region insert
await db.collections.products.insert({
  id: "tea",
  name: "Green tea",
  price: 4.5,
  stock: 12,
  tags: ["green", "loose"],
  added: new Date("2026-12-01T09:00:00Z"),
  supplier: { name: "Hill Farm", country: "JP" },
});

const tea = await db.collections.products.get("tea");
console.log(tea?.stock); // 12n: counters are bigint
console.log(tea?.takings); // "0.00": a scaled counter is a decimal string
console.log(tea?.added); // 1796115600000n: dates are milliseconds, as bigint
console.log(tea?.onSale); // false: the default
// #endregion insert
assert.equal(tea?.stock, 12n); // hide
assert.equal(tea?.takings, "0.00"); // hide
assert.equal(tea?.added, BigInt(Date.parse("2026-12-01T09:00:00Z"))); // hide
assert.equal(tea?.onSale, false); // hide
assert.equal(tea?.supplier?.country, "JP"); // hide

// #region rules
const orders = await createDatabase({
  name: "orders",
  collections: {
    orders: {
      schema: {
        primaryKey: "id",
        conflicts: "lastWins", // the default rule of this collection's fields
        onDelete: "editWins", // a change made while another device deleted keeps the order
        history: { days: 30 }, // how far back history reads go
        fields: {
          id: { type: "string" },
          product: { type: "string", conflicts: "keepBoth" }, // this field keeps both values
          note: { type: "string" }, // lastWins, from the collection
          amount: { type: "integer" },
        },
      },
    },
  },
});
// #endregion rules
await orders.close(); // hide
await db.close(); // hide
