// Samples of the page "Schema changes and migrations" (docs/core/schema-changes.md). Run in
// Node, in a new empty folder: the first version writes a file, the later ones open it again.
import assert from "node:assert/strict"; // hide

// #region v1
import { createDatabase, type SchemaVersion } from "cairndb";

const v1: SchemaVersion = {
  version: 1,
  collections: {
    customers: {
      primaryKey: "id",
      fields: { id: { type: "string" }, name: { type: "string" } },
    },
  },
};

const db = await createDatabase({
  name: "shop",
  path: "shop.cairndb",
  deviceFolder: "devices", // hide
  schemas: [v1],
});
await db.collection("customers").insert({ id: "c1", name: "Ada Lovelace" });
await db.close();
// #endregion v1

// #region v2
// version 2 adds a field: no migration needed
const v2: SchemaVersion = {
  version: 2,
  collections: {
    customers: {
      primaryKey: "id",
      fields: {
        id: { type: "string" },
        name: { type: "string" },
        newsletter: { type: "boolean", default: false },
      },
    },
  },
};
// #endregion v2

// #region v3
// version 3 splits "name" into "first" and "last", with a built-in step
const v3: SchemaVersion = {
  version: 3,
  collections: {
    customers: {
      primaryKey: "id",
      fields: {
        id: { type: "string" },
        first: { type: "string" },
        last: { type: "string" },
        newsletter: { type: "boolean", default: false },
      },
      migrate: [
        {
          from: ["name"],
          set: {
            first: { split: "name", by: " ", part: 0 },
            last: { split: "name", by: " ", part: 1 },
          },
        },
      ],
    },
  },
};

// every version, oldest first, every time the app opens the database
const shop = await createDatabase({
  name: "shop",
  path: "shop.cairndb",
  deviceFolder: "devices", // hide
  schemas: [v1, v2, v3],
});
console.log(await shop.schemaVersion()); // 3
console.log({ ...(await shop.collection("customers").get("c1")) });
// { first: 'Ada', id: 'c1', last: 'Lovelace', newsletter: false }
// #endregion v3
assert.equal(await shop.schemaVersion(), 3); // hide
assert.deepEqual(
  // hide
  { ...(await shop.collection("customers").get("c1")) }, // hide
  { id: "c1", first: "Ada", last: "Lovelace", newsletter: false }, // hide
); // hide
await shop.close(); // hide

// #region custom
const v4: SchemaVersion = {
  version: 4,
  collections: {
    customers: {
      primaryKey: "id",
      fields: {
        id: { type: "string" },
        first: { type: "string" },
        last: { type: "string" },
        initials: { type: "string" },
        newsletter: { type: "boolean", default: false },
      },
      migrate: [
        {
          from: ["first", "last"],
          to: ["initials"],
          run: "initials",
          examples: [
            { input: { first: "Ada", last: "Lovelace" }, output: { initials: "AL" } },
            { input: { first: "Émile" }, output: { initials: "É" } },
          ],
        },
      ],
    },
  },
};

const withInitials = await createDatabase({
  name: "shop",
  path: "shop.cairndb",
  deviceFolder: "devices", // hide
  schemas: [v1, v2, v3, v4],
  migrations: {
    // the first code point of each part that has a value
    initials: ({ first, last }) => ({
      initials: [first, last]
        .filter((part): part is string => typeof part === "string")
        .map((part) => String.fromCodePoint(part.codePointAt(0) ?? 0))
        .join(""),
    }),
  },
  functionsBuild: "1", // change it whenever a migration function changes
  on: {
    migrationFailed: (failure) => console.log("not translated:", failure.key, failure.message),
  },
});
// #endregion custom
assert.equal((await withInitials.collection("customers").get("c1"))?.initials, "AL"); // hide
await withInitials.close(); // hide
