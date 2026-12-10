// Samples of the page "Conflicts" (docs/core/conflicts.md), section on custom rules. Run in Node.
import assert from "node:assert/strict"; // hide
// #region custom
import type { RuleInput } from "cairndb";
import { createTestDatabase, sync } from "cairndb/testing";

const rules = {
  // the highest price wins; the function must give the same result on every device
  highest: ({ versions }: RuleInput) => {
    const prices = versions.map((v) => v.value).filter((v): v is number => typeof v === "number");
    return prices.length > 0 ? Math.max(...prices) : null; // null: no value
  },
};

const collections = {
  products: {
    schema: {
      primaryKey: "id",
      fields: {
        id: { type: "string" },
        price: { type: "number", conflicts: "custom:highest" },
      },
    },
  },
} as const;

const laptop = await createTestDatabase({ device: "A", collections, rules });
const phone = await createTestDatabase({ device: "B", collections, rules });
// #endregion custom

await laptop.collections.products.insert({ id: "tea", price: 4.5 }); // hide
await sync(laptop, phone); // hide
await laptop.collections.products.update("tea", { price: 6 }); // hide
await phone.collections.products.update("tea", { price: 5 }); // hide
await sync(laptop, phone); // hide
const tea = await phone.collections.products.get("tea"); // hide
assert.equal(tea?.price, 6); // hide
assert.equal(tea?.inConflict, false); // hide
