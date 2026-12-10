// Samples of the page "Live queries" (docs/core/live-queries.md). Run in Node.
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
          stock: { type: "counter" },
        },
        indexes: [["stock"]],
      },
    },
  },
});
// #endregion open
// Waits until the updates so far are delivered. // hide
const settled = () => db.schemaVersion(); // hide
const ended: string[] = []; // hide
const seen: string[][] = []; // hide
const counts: number[] = []; // hide

// #region subscribe
const reorder = db.collections.products
  .find({ where: { stock: { $lt: 5 } }, sort: [{ name: "asc" }] })
  .subscribe((products) => {
    console.log(
      "reorder:",
      products.map((p) => p.name),
    );
    seen.push(products.map((p) => p.name)); // hide
  });

await db.collections.products.insert({ id: "tea", name: "Green tea", stock: 12 }); // no update: not in the result
await db.collections.products.insert({ id: "matcha", name: "Matcha", stock: 3 }); // reorder: [ 'Matcha' ]
// #endregion subscribe
await settled(); // hide
assert.deepEqual(seen, [[], ["Matcha"]]); // hide

// #region changes
const changesSub = db.collections.products
  .find({ sort: [{ name: "asc" }] })
  .subscribe((_products, changes) => {
    for (const change of changes) {
      if (change.type === "added") console.log("added", change.record.name, "at", change.index);
      if (change.type === "removed") console.log("removed", change.key);
      if (change.type === "moved") console.log("moved", change.key, change.from, "→", change.to);
      if (change.type === "changed") console.log("changed", change.record.name);
    }
  });
// #endregion changes

// #region count
const countSub = db.collections.products.count().subscribe((n) => {
  console.log(n, "products");
  counts.push(n); // hide
});
// #endregion count
await settled(); // hide
assert.deepEqual(counts, [2]); // hide

// #region error
const broken = db.collections.products.find({ where: { colour: "green" } }).subscribe(
  () => {},
  (error) => {
    console.log("the live query ended:", error.code); // "invalidQuery"
    ended.push(error.code); // hide
  },
);
// #endregion error
await settled(); // hide
assert.deepEqual(ended, ["invalidQuery"]); // hide

// #region unsubscribe
reorder.unsubscribe();
// #endregion unsubscribe
changesSub.unsubscribe(); // hide
countSub.unsubscribe(); // hide
broken.unsubscribe(); // hide
const closing: string[] = []; // hide
const onClose = (error: { code: string }) => closing.push(error.code); // hide
db.collections.products.count().subscribe(() => {}, onClose); // hide
await db.close(); // hide
assert.deepEqual(closing, ["databaseClosed"]); // hide
