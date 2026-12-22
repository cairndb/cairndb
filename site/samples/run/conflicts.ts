// Samples of the page "Conflicts" (docs/core/conflicts.md). Run in Node.
// Two databases in one process stand for two devices; `sync` from `cairndb/testing` exchanges
// their changes, as sync between devices does.
import assert from "node:assert/strict"; // hide

// #region setup
import { createTestDatabase, sync } from "cairndb/testing";

const collections = {
  products: {
    schema: {
      primaryKey: "id",
      fields: {
        id: { type: "string" },
        name: { type: "string", required: true }, // keepBoth: the default rule
        price: { type: "number", conflicts: "lastWins" },
        stock: { type: "counter" },
      },
    },
  },
} as const;

const laptop = await createTestDatabase({ device: "A", collections });
const phone = await createTestDatabase({ device: "B", collections });

await laptop.collections.products.insert({ id: "tea", name: "Green tea", price: 4.5, stock: 10 });
await sync(laptop, phone);
// #endregion setup

// #region edit-apart
// while apart, both devices change the same record
await laptop.collections.products.update("tea", { name: "Sencha", price: 5 });
await phone.collections.products.update("tea", { name: "Green tea (loose)", price: 6 });
await laptop.collections.products.add("tea", "stock", -1);
await phone.collections.products.add("tea", "stock", -2);

await sync(laptop, phone);

const tea = await laptop.collections.products.get("tea");
console.log(tea?.stock); // 7n: both sales count
console.log(tea?.price); // 6: lastWins kept the later change
console.log(tea?.inConflict); // true: "name" keeps both values
console.log(tea?.name); // "Green tea (loose)": the later value, shown meanwhile
// #endregion edit-apart
assert.equal(tea?.stock, 7n); // hide
assert.equal(tea?.price, 6); // hide
assert.equal(tea?.inConflict, true); // hide
assert.equal(tea?.name, "Green tea (loose)"); // hide

// #region read-conflict
const conflict = tea?.conflicts.name;
if (conflict) {
  console.log(conflict.base); // "Green tea": the value before both changes
  for (const version of conflict.versions) {
    console.log(version.value, "from device", version.device);
  }
}
// #endregion read-conflict
assert.equal(conflict?.base, "Green tea"); // hide
assert.deepEqual(
  conflict?.versions.map((v) => v.value),
  ["Sencha", "Green tea (loose)"],
); // hide

// #region find-conflicts
const inConflict = await laptop.collections.products.find({ hasConflicts: true }).exec();
// #endregion find-conflicts
assert.equal(inConflict.length, 1); // hide

// #region resolve
await tea?.resolve("name", "Sencha");
await sync(laptop, phone);
console.log((await phone.collections.products.get("tea"))?.inConflict); // false, on both devices
// #endregion resolve
assert.equal((await phone.collections.products.get("tea"))?.inConflict, false); // hide
assert.equal((await phone.collections.products.get("tea"))?.name, "Sencha"); // hide

// #region delete-conflict
await laptop.collections.products.delete("tea");
await phone.collections.products.update("tea", { price: 7 });
await sync(laptop, phone);

const kept = await phone.collections.products.get("tea"); // still there: an edit the delete did not see
if (kept?.deleteConflict) {
  await kept.resolveDelete(false); // false: delete it after all; true: keep it
}
// #endregion delete-conflict
assert.ok(kept?.deleteConflict); // hide
await sync(laptop, phone); // hide
assert.equal(await laptop.collections.products.get("tea"), undefined); // hide
await laptop.close(); // hide
await phone.close(); // hide
