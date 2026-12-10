// Samples of the page "Events and logs" (docs/core/events-and-logs.md). Run in Node.
import assert from "node:assert/strict"; // hide

const events: string[] = []; // hide
const slow: string[][] = []; // hide

// #region log
import { createDatabase } from "cairndb";

const db = await createDatabase({
  name: "shop",
  log: {
    level: "info", // "error", "warn", "info" or "debug"
    callback: (entry) => {
      console.log(`[${entry.level}] ${entry.database}: ${entry.event}: ${entry.message}`);
      events.push(entry.event); // hide
    },
  },
  development: true, // warns about slow queries; never in release builds
  collections: {
    products: {
      schema: {
        primaryKey: "id",
        fields: { id: { type: "string" }, name: { type: "string" }, price: { type: "number" } },
      },
    },
  },
});
// #endregion log
assert.ok(events.includes("opened"), events.join()); // hide

// #region on
const stop = db.on("slowQuery", (warning) => {
  console.log(warning.message);
  console.log("add an index on", warning.suggestedIndex); // [ 'price' ]
  slow.push(warning.suggestedIndex); // hide
});

await db.collections.products.find({ where: { price: { $lt: 5 } } }).exec(); // no index on price
stop(); // stops listening
// #endregion on
await db.schemaVersion(); // hide
assert.deepEqual(slow, [["price"]]); // hide
await db.close(); // hide
