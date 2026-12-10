// Samples of the page "Collections and writes" (docs/core/collections.md). Run in Node.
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
          stock: { type: "counter" },
          tags: { type: "array", items: "string", conflicts: "set" },
        },
      },
    },
  },
});
// #endregion open

// #region insert
// with a key you choose
await db.collections.products.insert({ id: "tea", name: "Green tea", price: 4.5 });

// with a key CairnDB makes: insert returns it
const key = await db.collections.products.insert({ name: "Matcha", price: 9 });
// #endregion insert
assert.match(key, /^[0-9a-f-]{36}$/); // hide

// #region get
const tea = await db.collections.products.get("tea"); // the record, or undefined
console.log(tea?.name); // "Green tea"
// #endregion get
assert.equal(tea?.name, "Green tea"); // hide

// #region update
await db.collections.products.update("tea", { price: 5 }); // other fields keep their values
await db.collections.products.update("tea", { price: null }); // null removes a value
// #endregion update
assert.equal((await db.collections.products.get("tea"))?.price, undefined); // hide

// #region counter
await db.collections.products.add("tea", "stock", 12); // a delivery
await db.collections.products.add("tea", "stock", -1); // a sale
// #endregion counter
assert.equal((await db.collections.products.get("tea"))?.stock, 11n); // hide

// #region set
await db.collections.products.setAdd("tea", "tags", "green");
await db.collections.products.setAdd("tea", "tags", "loose");
await db.collections.products.setRemove("tea", "tags", "loose");
// #endregion set
assert.deepEqual((await db.collections.products.get("tea"))?.tags, ["green"]); // hide

// #region upsert
// inserts "chai", or, if it exists, changes only the fields given
await db.collections.products.upsert({ id: "chai", name: "Chai", price: 6 });
// #endregion upsert
assert.equal((await db.collections.products.get("chai"))?.price, 6); // hide

// #region delete
await db.collections.products.delete("chai");
// #endregion delete
assert.equal(await db.collections.products.get("chai"), undefined); // hide

// #region bulk
const results = await db.collections.products.bulkInsert([
  { id: "oolong", name: "Oolong" },
  { id: "tea", name: "Green tea" }, // already exists: left out
  { id: "sencha", name: "Sencha" },
]);
for (const result of results) {
  if (result.ok) console.log("stored", result.key);
  else console.log("left out:", result.error.code); // "exists"
}
// #endregion bulk
assert.deepEqual(
  // hide
  results.map((r) => (r.ok ? r.key : r.error.code)), // hide
  ["oolong", "exists", "sencha"], // hide
); // hide
await db.close(); // hide
