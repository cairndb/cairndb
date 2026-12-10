// Samples of the page "Encryption at rest" (docs/encryption-at-rest.md). Run in Node.
import assert from "node:assert/strict"; // hide
import { existsSync, readFileSync } from "node:fs"; // hide
// #region open
import { createDatabase, WrongKeyError } from "cairndb";
import { encryption } from "cairndb/encryption";

const collections = {
  products: {
    schema: { primaryKey: "id", fields: { id: { type: "string" }, name: { type: "string" } } },
  },
} as const;

// the database and its key file are made with this passphrase, and opened with it after
const db = await createDatabase({
  name: "shop",
  path: "shop.cairndb",
  collections,
  encryption: encryption({ passphrase: "correct horse battery staple" }),
});
await db.collections.products.insert({ id: "tea", name: "Green tea" });
await db.close();
// #endregion open
assert.ok(existsSync("shop.cairndb-key")); // hide
assert.equal(readFileSync("shop.cairndb").includes("Green tea"), false); // hide

// #region key
// a key of 32 random bytes, kept by your app, for example in the system's key store
const key = crypto.getRandomValues(new Uint8Array(32));
const keyed = await createDatabase({
  name: "shop-keyed",
  path: "shop-keyed.cairndb",
  collections,
  encryption: encryption({ key, keyId: "app key" }),
});
// #endregion key
await keyed.close(); // hide

// #region wrong
try {
  await createDatabase({
    name: "shop",
    path: "shop.cairndb",
    collections,
    encryption: encryption({ passphrase: "wrong" }),
  });
} catch (error) {
  console.log(error instanceof WrongKeyError); // true
}
// #endregion wrong
await assert.rejects(
  // hide
  createDatabase({
    name: "shop",
    path: "shop.cairndb",
    collections,
    encryption: encryption({ passphrase: "wrong" }),
  }), // hide
  WrongKeyError, // hide
); // hide

// #region copies
import { changeEncryptionKey, decryptDatabase, encryptDatabase } from "cairndb/encryption";

const where = { name: "shop", path: "shop.cairndb" };
const withPassphrase = encryption({ passphrase: "correct horse battery staple" });
// encrypt under a new key, opened from now on by the key only
await changeEncryptionKey(where, withPassphrase, encryption({ key }));
// turn encryption off, then on again
await decryptDatabase(where, encryption({ key }));
await encryptDatabase(where, encryption({ key }));
// #endregion copies
const again = await createDatabase({ ...where, collections, encryption: encryption({ key }) }); // hide
assert.equal((await again.collections.products.get("tea"))?.name, "Green tea"); // hide
await again.close(); // hide
