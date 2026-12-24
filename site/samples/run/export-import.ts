// Samples of the page "Export and import" (docs/core/export-import.md). Run in Node.
import assert from "node:assert/strict"; // hide
import { readFileSync } from "node:fs"; // hide
// #region open
import { createDatabase } from "cairndb";

const collections = {
  products: {
    schema: {
      primaryKey: "id",
      fields: { id: { type: "string" }, name: { type: "string" }, stock: { type: "counter" } },
    },
  },
} as const;
const db = await createDatabase({ name: "shop", collections });
await db.collections.products.insert({ id: "tea", name: "Green tea", stock: 12 });
// #endregion open

// #region export-text
const text = await new Response(db.export()).text();
console.log(text);
// {"cairndbExport":1,"collections":["products"],"database":"shop","schemaVersion":1}
// {"collection":"products","key":"tea","values":{"name":"Green tea","stock":"12"}}
// #endregion export-text
const lines = text.trim().split("\n"); // hide
assert.equal(
  lines[0],
  '{"cairndbExport":1,"collections":["products"],"database":"shop","schemaVersion":1}',
); // hide
assert.equal(
  lines[1],
  '{"collection":"products","key":"tea","values":{"name":"Green tea","stock":"12"}}',
); // hide

// #region export-file
// Node: stream an export of chosen collections into a file
import { createWriteStream } from "node:fs";
import { Writable } from "node:stream";

await db
  .export({ collections: ["products"] })
  .pipeTo(Writable.toWeb(createWriteStream("shop.jsonl")));
// #endregion export-file
assert.equal(readFileSync("shop.jsonl", "utf8"), text); // hide

// #region import
import { createReadStream } from "node:fs";

const copy = await createDatabase({ name: "shop-copy", collections });

const report = await copy.import(createReadStream("shop.jsonl")); // or a string, bytes, a Blob
console.log(report.records); // 1
// #endregion import
assert.equal(report.records, 1); // hide
assert.equal((await copy.collections.products.get("tea"))?.stock, 12n); // hide

// #region on-existing
await copy.collections.products.update("tea", { name: "Tea" });

// keep the copy's records as they are
const skipped = await copy.import(createReadStream("shop.jsonl"), { onExisting: "skip" });
console.log(skipped); // { records: 0, replaced: 0, skipped: 1 }

// make them show the export's values again
const replaced = await copy.import(createReadStream("shop.jsonl"), { onExisting: "replace" });
console.log(replaced); // { records: 0, replaced: 1, skipped: 0 }
// #endregion on-existing
assert.deepEqual(skipped, { records: 0, replaced: 0, skipped: 1 }); // hide
assert.deepEqual(replaced, { records: 0, replaced: 1, skipped: 0 }); // hide
assert.equal((await copy.collections.products.get("tea"))?.name, "Green tea"); // hide

// #region set-aside
const stream = db.export({ setAside: true });
const whole = await new Response(stream).text();
console.log(await stream.report); // { records: 1, setAside: 0 }
// #endregion set-aside
assert.equal(whole, text); // hide
assert.deepEqual(await stream.report, { records: 1, setAside: 0 }); // hide
await db.close(); // hide
await copy.close(); // hide
