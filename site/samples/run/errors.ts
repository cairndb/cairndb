// Samples of the page "Errors and hints" (docs/core/errors.md). Run in Node.
import assert from "node:assert/strict"; // hide

const caught: string[] = []; // hide

// #region catch
import { CairnDBError, createDatabase, ExistsError } from "cairndb";

const db = await createDatabase({
  name: "shop",
  collections: {
    products: {
      schema: { primaryKey: "id", fields: { id: { type: "string" }, name: { type: "string" } } },
    },
  },
});
await db.collections.products.insert({ id: "tea", name: "Green tea" });

try {
  await db.collections.products.insert({ id: "tea", name: "Matcha" });
} catch (error) {
  if (error instanceof ExistsError) {
    console.log("a product with this key exists");
  } else if (error instanceof CairnDBError) {
    console.log(error.code); // the error's name, the same in every language
    console.log(error.message); // what was wrong and where
    console.log(error.hint); // how to fix it
    console.log(error.docsAnchor); // its section on the errors page: "errors#exists"
  } else {
    throw error;
  }
  caught.push((error as CairnDBError).docsAnchor); // hide
}
// #endregion catch
assert.deepEqual(caught, ["errors#exists"]); // hide
await db.close(); // hide
