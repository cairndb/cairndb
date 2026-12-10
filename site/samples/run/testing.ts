// Samples of the page "Test your app" (docs/core/testing.md). Run in Node.

// #region test
import assert from "node:assert/strict";
import { test } from "node:test";
import { createTestDatabase, setTime, sync } from "cairndb/testing";

const collections = {
  products: {
    schema: {
      primaryKey: "id",
      fields: { id: { type: "string" }, name: { type: "string" }, stock: { type: "counter" } },
    },
  },
} as const;

test("sales on two devices both count", async () => {
  const till1 = await createTestDatabase({ device: "A", collections, time: 1_000 });
  const till2 = await createTestDatabase({ device: "B", collections, time: 1_000 });
  await till1.collections.products.insert({ id: "tea", name: "Green tea", stock: 10 });
  await sync(till1, till2);

  await setTime(till2, 5_000); // the clock moves only when the test says so
  await till1.collections.products.add("tea", "stock", -1);
  await till2.collections.products.add("tea", "stock", -2);
  await sync(till1, till2);

  assert.equal((await till1.collections.products.get("tea"))?.stock, 7n);
  assert.equal((await till2.collections.products.get("tea"))?.stock, 7n);
});

// #endregion test

// #region tools
import { checkDerivedTables, deviceId, explain } from "cairndb/testing";

test("look inside a test database", async () => {
  const db = await createTestDatabase({ device: "A", collections });
  const id = await deviceId(db);
  console.log(id); // 32 hex digits, starting "41": the letter A in hex
  assert.match(id, /^41[0-9a-f]{30}$/); // hide

  const plan = await explain(db, "products", { where: { name: "Green tea" } });
  console.log(plan.indexUsable); // false: no index on name, so it reads the whole collection
  assert.equal(plan.needsIndex, true); // hide
  assert.equal(plan.indexUsable, false); // hide

  await db.collections.products.insert({ id: "tea", name: "Green tea", stock: 10 });
  await checkDerivedTables(db); // throws if the stored records differ from what the changes give
});
// #endregion tools
