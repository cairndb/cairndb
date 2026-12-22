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
// a key of 32 random bytes, kept by your app, for example on your server
const key = crypto.getRandomValues(new Uint8Array(32));
const keyed = await createDatabase({
  name: "shop-keyed",
  path: "shop-keyed.cairndb",
  collections,
  encryption: encryption({ key, keyId: "app key" }),
});
// #endregion key
await keyed.close(); // hide

// #region keystore
// where your app keeps keys; here a Map, in a real app a store apart from the database
const kept = new Map<string, Uint8Array>();
const keyStore = {
  id: "shop",
  get: (id: string | Uint8Array) => kept.get(id.toString()),
  put: (id: string | Uint8Array, newKey: Uint8Array) => {
    kept.set(String(id), newKey);
  },
};
// a new database makes a random key and puts it in the store; later opens get it from there
const stored = await createDatabase({
  name: "shop-stored",
  path: "shop-stored.cairndb",
  collections,
  encryption: encryption({ keyStore }),
});
// #endregion keystore
await stored.close(); // hide
assert.equal(kept.get("shop")?.length, 32); // hide
const reopened = await createDatabase({
  name: "shop-stored",
  path: "shop-stored.cairndb",
  collections,
  encryption: encryption({ keyStore }),
}); // hide
await reopened.close(); // hide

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

// #region change
import { changeEncryptionKey } from "cairndb/encryption";

const where = { name: "shop", path: "shop.cairndb" };
const withPassphrase = encryption({ passphrase: "correct horse battery staple" });
const appKey = crypto.getRandomValues(new Uint8Array(32)); // keep it, for example on your server
// from now on, only the key opens it
await changeEncryptionKey(where, withPassphrase, encryption({ key: appKey }));

// #endregion change

// #region on-off
import { decryptDatabase, encryptDatabase } from "cairndb/encryption";

await decryptDatabase(where, encryption({ key: appKey })); // the file is plain now
await encryptDatabase(where, encryption({ key: appKey })); // and encrypted again
// #endregion on-off
const again = await createDatabase({
  ...where,
  collections,
  encryption: encryption({ key: appKey }),
}); // hide
assert.equal((await again.collections.products.get("tea"))?.name, "Green tea"); // hide
await again.close(); // hide
