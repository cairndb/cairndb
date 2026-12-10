// Samples of the page "Queries" (docs/core/queries.md). scripts/run-samples.ts runs it in Node.
import assert from "node:assert/strict"; // hide
// #region open
import { createDatabase, NoIndexError } from "cairndb";

const db = await createDatabase({
  name: "shop",
  collections: {
    products: {
      schema: {
        primaryKey: "id",
        fields: {
          id: { type: "string" },
          name: { type: "string", required: true },
          category: { type: "string" },
          price: { type: "number" },
          stock: { type: "counter" },
          tags: { type: "array", items: "string", conflicts: "set" },
        },
        indexes: [["category", "price"], ["name"], ["stock"]],
      },
    },
  },
});

await db.collections.products.bulkInsert([
  { id: "tea", name: "Green tea", category: "tea", price: 4.5, stock: 12, tags: ["green"] },
  { id: "matcha", name: "Matcha", category: "tea", price: 9, stock: 3, tags: ["green"] },
  { id: "chai", name: "Chai", category: "tea", price: 6, stock: 0 },
  { id: "beans", name: "Coffee beans", category: "coffee", price: 11, stock: 7 },
  { id: "mug", name: "Mug", price: 8, stock: 20 },
]);
// #endregion open

// #region find
const cheapTeas = await db.collections.products
  .find({
    where: { category: "tea", price: { $lt: 8 } },
    sort: [{ price: "asc" }],
  })
  .exec();

console.log(cheapTeas.map((p) => p.name)); // [ 'Green tea', 'Chai' ]
// #endregion find
assert.deepEqual(
  cheapTeas.map((p) => p.name),
  ["Green tea", "Chai"],
); // hide

// #region find-one
const priciest = await db.collections.products.findOne({ sort: [{ price: "desc" }] }).exec();
console.log(priciest?.name); // "Coffee beans"
// #endregion find-one
assert.equal(priciest?.name, "Coffee beans"); // hide

// #region count
const lowStock = await db.collections.products.count({ where: { stock: { $lt: 5 } } }).exec();
console.log(lowStock); // 2
// #endregion count
assert.equal(lowStock, 2); // hide

// #region operators
await db.collections.products.find({ where: { category: { $in: ["tea", "coffee"] } } }).exec();
await db.collections.products.find({ where: { name: { $startsWith: "Green" } } }).exec();
await db.collections.products.find({ where: { tags: { $has: "green" } } }).exec();
await db.collections.products.find({ where: { category: null } }).exec(); // no category: the mug
await db.collections.products
  .find({ where: { $or: [{ category: "coffee" }, { price: { $gte: 9 } }] } })
  .exec();
// #endregion operators
assert.equal(
  (await db.collections.products.find({ where: { category: null } }).exec())[0]?.id,
  "mug",
); // hide

// #region sort
const byCategory = await db.collections.products
  .find({ sort: [{ category: { order: "asc", empty: "last" } }, { price: "desc" }] })
  .exec();
// #endregion sort
assert.equal(byCategory.at(-1)?.id, "mug"); // hide

// #region paging
const firstPage = await db.collections.products.find({ sort: [{ name: "asc" }], limit: 2 }).exec();
const nextPage = await db.collections.products
  .find({ sort: [{ name: "asc" }], limit: 2, after: firstPage.cursor })
  .exec();
console.log(nextPage.map((p) => p.name)); // [ 'Green tea', 'Matcha' ]
// #endregion paging
assert.deepEqual(
  nextPage.map((p) => p.name),
  ["Green tea", "Matcha"],
); // hide

// #region select
const names = await db.collections.products.find({ select: ["name"] }).exec();
console.log({ ...names[0] }); // { id: 'beans', name: 'Coffee beans' }
// #endregion select
assert.deepEqual({ ...names[0] }, { id: "beans", name: "Coffee beans" }); // hide

// #region require-index
await db.setQueryOptions({ requireIndex: true });
try {
  // no index starts with "tags"
  await db.collections.products.find({ where: { tags: { $has: "green" } } }).exec();
} catch (error) {
  if (error instanceof NoIndexError) console.log(error.hint);
}
// #endregion require-index
await assert.rejects(
  db.collections.products.find({ where: { tags: { $has: "x" } } }).exec(),
  NoIndexError,
); // hide
await db.close(); // hide
