/** In a browser's Worker: the key that seals a database's device keys for sync. */

/**
 * The key the device keys' seeds are sealed with in the write-number record
 * (`spec/storage.md` section 15.1), unless the app gives one: HMAC-SHA-256 of a label naming
 * the database's directory, under a non-extractable WebCrypto key that this origin's IndexedDB
 * keeps. Script cannot read that
 * key's bytes, so a copy of the database's OPFS files alone holds no usable device key.
 *
 * With `make` false, a browser that keeps no such key is given none, and the result is
 * `undefined`.
 */
export async function deviceKeyWrap(directory: string, make: true): Promise<Uint8Array>;
export async function deviceKeyWrap(
  directory: string,
  make: boolean,
): Promise<Uint8Array | undefined>;
export async function deviceKeyWrap(
  directory: string,
  make: boolean,
): Promise<Uint8Array | undefined> {
  const made = make
    ? await crypto.subtle.generateKey({ name: "HMAC", hash: "SHA-256" }, false, ["sign"])
    : undefined;
  const db = await new Promise<IDBDatabase>((resolve, reject) => {
    const open = indexedDB.open("cairndb-keys", 1);
    open.onupgradeneeded = () => open.result.createObjectStore("keys");
    open.onsuccess = () => resolve(open.result);
    open.onerror = () => reject(open.error);
  });
  try {
    // One transaction reads and, if none is kept, keeps the key made above: another tab that
    // makes one at the same time reads this one.
    const key = await new Promise<CryptoKey | undefined>((resolve, reject) => {
      const tx = db.transaction("keys", make ? "readwrite" : "readonly");
      const store = tx.objectStore("keys");
      const read = store.get("syncDeviceKeys");
      let kept = made;
      read.onsuccess = () => {
        if (read.result instanceof CryptoKey) kept = read.result;
        else if (made) store.put(made, "syncDeviceKeys");
      };
      tx.oncomplete = () => resolve(kept);
      tx.onerror = () => reject(tx.error);
      tx.onabort = () => reject(tx.error);
    });
    if (!key) return undefined;
    // One key for each database: its OPFS directory, after the label and a zero byte.
    const label = new TextEncoder().encode(`cairndb/sync-device-keys\0${directory}`);
    return new Uint8Array(await crypto.subtle.sign("HMAC", key, label));
  } finally {
    db.close();
  }
}
