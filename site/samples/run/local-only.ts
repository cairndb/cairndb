// Samples of the page "Local-only collections" (docs/core/local-only.md). Run in Node.
import assert from "node:assert/strict"; // hide
// #region local
import { createDatabase } from "cairndb";
import { createTestDatabase, sync } from "cairndb/testing"; // hide

const db = await createDatabase({
  name: "shop",
  collections: {
    products: {
      schema: { primaryKey: "id", fields: { id: { type: "string" }, name: { type: "string" } } },
    },
    // this device's own settings: never sent to other devices
    settings: {
      schema: {
        primaryKey: "id",
        local: true,
        fields: { id: { type: "string" }, theme: { type: "string", default: "light" } },
      },
    },
  },
});

await db.collections.settings.upsert({ id: "display", theme: "dark" });
// #endregion local
assert.equal((await db.collections.settings.get("display"))?.theme, "dark"); // hide
await db.close(); // hide

// The claim of the page: local records stay on their device. // hide
const collections = {
  // hide
  settings: { schema: { primaryKey: "id", local: true, fields: { id: { type: "string" } } } }, // hide
} as const; // hide
const a = await createTestDatabase({ device: "A", collections }); // hide
const b = await createTestDatabase({ device: "B", collections }); // hide
await a.collections.settings.insert({ id: "display" }); // hide
await sync(a, b); // hide
assert.equal(await b.collections.settings.count().exec(), 0); // hide
