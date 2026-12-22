// Samples of the page "Copied databases" (docs/core/copied-databases.md). Run in Node.
import assert from "node:assert/strict"; // hide
import { readdirSync } from "node:fs"; // hide
// #region open
import { copyFile, rm } from "node:fs/promises";
import { createDatabase } from "cairndb";
import { encryption } from "cairndb/encryption"; // hide

const collections = {
  products: {
    schema: { primaryKey: "id", fields: { id: { type: "string" }, name: { type: "string" } } },
  },
} as const;
const shop = { name: "shop", path: "shop.cairndb", deviceFolder: "devices", collections };

const db = await createDatabase(shop);
// #endregion open
await db.collections.products.insert({ id: "tea", name: "Green tea" });

// #region back-up
// close the database first, then copy its file, and only its file
await db.close();
await copyFile("shop.cairndb", "backup.cairndb");
// #endregion back-up

const later = await createDatabase(shop); // hide
await later.collections.products.update("tea", { name: "Sencha" }); // hide
const before = (await later.collections.products.history("tea")).at(-1)?.device; // hide
await copyFile("shop.cairndb-wal", "left-wal"); // hide
await later.close(); // hide
await copyFile("left-wal", "shop.cairndb-wal"); // hide
// #region restore
// with the database closed, remove what a crash may have left beside it
await rm("shop.cairndb-wal", { force: true });
await rm("shop.cairndb-shm", { force: true });
// put the copy back in its place, then open it as before
await copyFile("backup.cairndb", "shop.cairndb");
const restored = await createDatabase({
  ...shop,
  log: {
    level: "warn",
    callback: (entry) => {
      if (entry.event === "copied") console.log("this file is a copy, or was restored");
    },
  },
});
// #endregion restore
assert.equal((await restored.collections.products.get("tea"))?.name, "Green tea"); // hide
await restored.collections.products.update("tea", { name: "Loose green tea" }); // hide
const after = (await restored.collections.products.history("tea")).at(-1)?.device; // hide
assert.ok(before && after); // hide
assert.notEqual(after, before); // hide
await restored.close(); // hide

const locked = { name: "locked", path: "locked.cairndb", deviceFolder: "devices", collections }; // hide
const secret = encryption({ passphrase: "correct horse battery staple" }); // hide
await (await createDatabase({ ...locked, encryption: secret })).close(); // hide
// #region encrypted
// an encrypted database: its key file too, from the same moment
await copyFile("locked.cairndb", "locked-backup.cairndb");
await copyFile("locked.cairndb-key", "locked-backup.cairndb-key");
// #endregion encrypted
const place = { ...locked, path: "locked-backup.cairndb" }; // hide
await (await createDatabase({ ...place, encryption: secret })).close(); // hide
assert.ok(readdirSync(".").includes("locked-backup.cairndb-key")); // hide
