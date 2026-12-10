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
  await till1.products.insert({ id: "tea", name: "Green tea", stock: 10 });
  await sync(till1, till2);

  await setTime(till2, 5_000); // the clock moves only when the test says so
  await till1.products.add("tea", "stock", -1);
  await till2.products.add("tea", "stock", -2);
  await sync(till1, till2);

  assert.equal((await till1.products.get("tea"))?.stock, 7n);
  assert.equal((await till2.products.get("tea"))?.stock, 7n);
});
// #endregion test
