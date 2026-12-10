// Samples of the page "Records" (docs/core/records.md). Run in Node.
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
        },
      },
    },
  },
});
// #endregion open

// #region read
await db.collections.products.insert({ id: "tea", name: "Green tea", stock: 12 });
const tea = await db.collections.products.get("tea");

if (tea) {
  console.log(tea.id, tea.name); // "tea" "Green tea"
  console.log(tea.price); // undefined: no value
  console.log(tea.stock); // 12n
  console.log({ ...tea }); // { id: 'tea', name: 'Green tea', stock: 12n }
  console.log(tea.inConflict); // false
}
// #endregion read
assert.deepEqual({ ...tea }, { id: "tea", name: "Green tea", stock: 12n }); // hide

// #region history
await db.collections.products.update("tea", { price: 4.5 });
await db.collections.products.add("tea", "stock", -1);

for (const entry of await db.collections.products.history("tea")) {
  console.log(entry.kind, new Date(entry.time), entry.changes);
}
// insert ... { name: { op: 'set', value: 'Green tea' }, price: { op: 'set', value: undefined },
//              stock: { op: 'add', value: 12n } }
// update ... { price: { op: 'set', value: 4.5 } }
// update ... { stock: { op: 'add', value: -1n } }
// #endregion history
const history = await db.collections.products.history("tea"); // hide
assert.deepEqual(
  history.map((e) => e.kind),
  ["insert", "update", "update"],
); // hide
assert.deepEqual(history[1]?.changes, { price: { op: "set", value: 4.5 } }); // hide
assert.deepEqual(history[2]?.changes, { stock: { op: "add", value: -1n } }); // hide

// #region restore
await db.collections.products.update("tea", { price: 5 });

// find the write that set the price to 4.5, and set that value again
const entries = await db.collections.products.history("tea");
const earlier = entries.find((entry) => entry.changes.price?.value === 4.5);
if (earlier) await db.collections.products.restore("tea", "price", earlier.write);

console.log((await db.collections.products.get("tea"))?.price); // 4.5
// #endregion restore
assert.equal((await db.collections.products.get("tea"))?.price, 4.5); // hide
const after = await db.collections.products.history("tea"); // hide
assert.equal(after.length, 5); // hide
assert.deepEqual(after[4]?.changes, { price: { op: "set", value: 4.5 } }); // hide
await db.close(); // hide
