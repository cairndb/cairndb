// Files kept with products (docs: attachments).
import assert from "node:assert/strict"; // hide
import { statSync, writeFileSync } from "node:fs"; // hide

writeFileSync("tea.jpg", new Uint8Array(300_000)); // hide
writeFileSync("manual.pdf", new Uint8Array(500_000)); // hide

// #region put
import { createDatabase } from "cairndb";
import { attachments } from "cairndb/attachments";

const db = await createDatabase({
  name: "shop",
  path: "shop.cairndb",
  attachments: attachments(),
  collections: {
    products: {
      schema: {
        primaryKey: "id",
        attachments: true,
        fields: { id: { type: "string" }, name: { type: "string" } },
      },
    },
  },
});
const products = db.collections.products;
await products.insert({ id: "tea", name: "Green tea" });

const photo = new Blob(["the photo's bytes"], { type: "image/jpeg" });
await products.putAttachment("tea", "photo", photo);
// #endregion put

// #region read
const blob = await products.readAttachment("tea", "photo", { as: "blob" });
// blob.type is "image/jpeg"
// #endregion read
assert.equal(blob.type, "image/jpeg"); // hide
assert.equal(await blob.text(), "the photo's bytes"); // hide

// #region stream
import { createReadStream, createWriteStream } from "node:fs";
import { stat } from "node:fs/promises";
import { Readable } from "node:stream";
import { pipeline } from "node:stream/promises";

const { size } = await stat("manual.pdf");
await products.putAttachment("tea", "manual", createReadStream("manual.pdf"), {
  size,
  type: "application/pdf",
});

const content = await products.readAttachment("tea", "manual");
await pipeline(Readable.from(content), createWriteStream("copy.pdf"));
// #endregion stream
assert.equal(statSync("copy.pdf").size, 500_000); // hide

// #region list
for (const { id, type, size, state } of await products.attachments("tea")) {
  console.log(id, type, size, state);
  // manual application/pdf 500000 local
  // photo image/jpeg 17 local
}
// #endregion list
// biome-ignore format: one hidden line // hide
assert.deepEqual((await products.attachments("tea")).map((a) => a.id), ["manual", "photo"]); // hide

// #region remove
await products.removeAttachment("tea", "manual");
// #endregion remove
assert.equal((await products.attachments("tea")).length, 1); // hide

// #region record
const tea = await products.get("tea");
await tea?.putAttachment("label", new Blob(["Best before May"], { type: "text/plain" }));
const label = await tea?.readAttachment("label", { as: "blob" });
// #endregion record
assert.equal(await label?.text(), "Best before May"); // hide

// #region transaction
const front = await products.prepareAttachment(new Blob(["front"], { type: "image/png" }));
const back = await products.prepareAttachment(new Blob(["back"], { type: "image/png" }));

await products.insert({ id: "rice", name: "Rice" }, { attachments: { front } });

await db.transaction((tx) => {
  tx.products.putAttachment("rice", "back", back);
  tx.products.update("rice", { name: "Rice, 1 kg" });
});
// #endregion transaction
assert.equal((await products.attachments("rice")).length, 2); // hide

await db.close(); // hide

import { createTestDatabase, sync } from "cairndb/testing"; // hide

const schema = {
  primaryKey: "id",
  attachments: true,
  fields: { id: { type: "string" } },
} as const; // hide
const options = { collections: { products: { schema } }, attachments: attachments() }; // hide
const laptop = await createTestDatabase({ ...options, device: "A" }); // hide
const phone = await createTestDatabase({ ...options, device: "B" }); // hide
await laptop.collections.products.insert({ id: "tea" }); // hide
await sync(laptop, phone); // hide
await laptop.collections.products.putAttachment("tea", "photo", new Blob(["from the laptop"])); // hide
await phone.collections.products.putAttachment("tea", "photo", new Blob(["from the phone"])); // hide
await sync(laptop, phone); // hide

// #region conflict
const conflicts = await laptop.collections.products.attachmentConflicts("tea");
const conflict = conflicts.photo;
if (conflict) {
  // both devices changed the photo: keep the earlier version, not the one shown
  const [first] = conflict.versions;
  if (first) await laptop.collections.products.resolveAttachment("tea", "photo", first);
}
// #endregion conflict
assert.deepEqual(await laptop.collections.products.attachmentConflicts("tea"), {}); // hide
await laptop.close(); // hide
await phone.close(); // hide
