/**
 * Sync in browsers: the Worker that holds the database runs it, with the device keys sealed
 * under a key the browser keeps; and two browser contexts, two devices, syncing through the
 * relay program on localhost, which lets the test page's origin in (CORS; `relay.ts`).
 */
import { expect, type Page, test } from "@playwright/test";
import { hasOpfs, PACKAGE, PAGE, SYNC } from "./page.ts";
import { device, NO_RELAY, relayMissing, startRelay } from "./relay.ts";

const NOTES = { notes: { schema: { primaryKey: "id", fields: { id: { type: "string" } } } } };

test("a database that syncs keeps its device keys across opens, sealed by the browser", async ({
  page,
  browserName,
}) => {
  await page.goto(PAGE);
  test.skip(!(await hasOpfs(page)), `${browserName} here has no OPFS sync access handles`);
  const result = await page.evaluate(
    async ({ PACKAGE, SYNC, NOTES }) => {
      const { createDatabase, deleteDatabase } = await import(PACKAGE);
      const { sync } = await import(SYNC);
      const options = {
        name: "synced",
        collections: NOTES,
        encryption: false,
        sync: sync({ relay: "http://127.0.0.1:9", start: false }),
      };
      const first = await createDatabase(options);
      const { recoveryWords: words } = await first.sync.create();
      const fingerprint: string = await first.sync.fingerprint();
      await first.close();
      const again = await createDatabase(options);
      const status = await again.sync.status();
      const same = (await again.sync.fingerprint()) === fingerprint;
      await again.close();
      // Nothing in the browser's key store under this database's name but a CryptoKey.
      const stored = await new Promise<unknown>((resolve, reject) => {
        const open = indexedDB.open("cairndb-keys");
        open.onerror = () => reject(open.error);
        open.onsuccess = () => {
          const read = open.result.transaction("keys").objectStore("keys").get("syncDeviceKeys");
          read.onsuccess = () => {
            resolve(read.result instanceof CryptoKey && !read.result.extractable);
            open.result.close();
          };
          read.onerror = () => reject(read.error);
        };
      });
      let mainThread = "";
      try {
        await createDatabase({ ...options, name: "page", storage: "memory", thread: "main" });
      } catch (error) {
        mainThread = (error as { code?: string }).code ?? "";
      }
      await deleteDatabase({ name: "synced" });
      return {
        words: words.split(" ").length,
        fingerprint: fingerprint.length,
        same,
        state: status.state,
        stored,
        mainThread,
      };
    },
    { PACKAGE, SYNC, NOTES },
  );
  expect(result).toEqual({
    words: 24,
    fingerprint: 64,
    same: true,
    state: "off",
    stored: true,
    mainThread: "invalidValue",
  });
});

test("device keys the browser sealed are sealed again once the app gives `deviceKeysKey`", async ({
  page,
  browserName,
}) => {
  await page.goto(PAGE);
  test.skip(!(await hasOpfs(page)), `${browserName} here has no OPFS sync access handles`);
  const result = await page.evaluate(
    async ({ PACKAGE, SYNC, NOTES }) => {
      const { createDatabase, deleteDatabase } = await import(PACKAGE);
      const { sync } = await import(SYNC);
      /** The fingerprint with this `deviceKeysKey` (none: the browser's own), or the error. */
      const fingerprint = async (byte: number | undefined, create = false): Promise<string> => {
        const deviceKeysKey = byte === undefined ? undefined : new Uint8Array(32).fill(byte);
        let db: Any;
        try {
          db = await createDatabase({
            name: "resealed",
            collections: NOTES,
            encryption: false,
            sync: sync({ relay: "http://127.0.0.1:9", start: false, deviceKeysKey }),
          });
          if (create) await db.sync.create();
          return await db.sync.fingerprint();
        } catch (error) {
          return (error as { code?: string }).code ?? String(error);
        } finally {
          await db?.close();
        }
      };
      const first = await fingerprint(undefined, true);
      const given = (await fingerprint(7)) === first;
      const again = (await fingerprint(7)) === first;
      const wrong = await fingerprint(8);
      const browsersOwn = await fingerprint(undefined);
      const after = (await fingerprint(7)) === first;
      await deleteDatabase({ name: "resealed" });
      return { length: first.length, given, again, wrong, browsersOwn, after };
    },
    { PACKAGE, SYNC, NOTES },
  );
  expect(result).toEqual({
    length: 64,
    given: true,
    again: true,
    wrong: "keyUnavailable",
    browsersOwn: "keyUnavailable",
    after: true,
  });
});

/**
 * Opens the database `notes` in `page` as `globalThis.db`, syncing through `relay`, and
 * defines `globalThis.until(check)`, which waits up to 60 seconds for `check()` to be true.
 */
async function open(page: Page, relay: string, opfs: boolean): Promise<void> {
  await page.evaluate(
    async ({ PACKAGE, SYNC, relay, opfs }) => {
      const { createDatabase } = await import(PACKAGE);
      const { sync } = await import(SYNC);
      const g = globalThis as Any;
      g.until = async (check: () => Promise<boolean>) => {
        const end = Date.now() + 60_000;
        while (!(await check())) {
          if (Date.now() > end) throw new Error("timed out");
          await new Promise((resolve) => setTimeout(resolve, 100));
        }
      };
      g.db = await createDatabase({
        name: "notes",
        storage: opfs ? "opfs" : "memory",
        collections: {
          notes: {
            schema: {
              primaryKey: "id",
              fields: { id: { type: "string" }, text: { type: "string" } },
            },
          },
        },
        encryption: false,
        sync: sync({ relay, batchWindow: 0 }),
      });
    },
    { PACKAGE, SYNC, relay, opfs },
  );
}

// biome-ignore lint/suspicious/noExplicitAny: the package in the page, typed loosely in tests
type Any = any;

test("two browsers pair through the relay and their writes go both ways", async ({
  browser,
  baseURL,
  page,
}) => {
  test.skip(relayMissing(), NO_RELAY);
  const site = new URL(baseURL ?? "").origin;
  await page.goto(PAGE);
  const opfs = await hasOpfs(page);
  const relay = await startRelay(site);
  const a = await device(browser, site);
  const b = await device(browser, site);
  try {
    await open(a, relay.origin, opfs);
    await open(b, relay.origin, opfs);
    const code: number[] = await a.evaluate(async () => {
      const g = globalThis as Any;
      await g.db.collections.notes.insert({ id: "1", text: "from a" });
      await g.db.sync.create();
      await g.until(async () => (await g.db.sync.status())?.state === "upToDate");
      g.db.on("pairing", (event: Any) => {
        if (event.kind === "asksToJoin") g.db.sync.confirmPairing(event.pairing);
      });
      const made = await g.db.sync.pairingCode("scanned");
      return Array.from(made.code as Uint8Array);
    });
    const same = await b.evaluate(async (code) => {
      const g = globalThis as Any;
      const joined = await g.db.sync.pairWithCode(new Uint8Array(code));
      await g.until(async () => (await g.db.collections.notes.get("1")) !== undefined);
      await g.db.collections.notes.insert({ id: "2", text: "from b" });
      return joined.fingerprint === (await g.db.sync.fingerprint());
    }, code);
    expect(same).toBe(true);
    const fromB = await a.evaluate(async () => {
      const g = globalThis as Any;
      await g.until(async () => (await g.db.collections.notes.get("2")) !== undefined);
      return (await g.db.collections.notes.get("2")).text;
    });
    expect(fromB).toBe("from b");
    for (const p of [a, b]) {
      await p.evaluate(async () => {
        const g = globalThis as Any;
        await g.db.deleteDatabase();
      });
    }
  } finally {
    await a.context().close();
    await b.context().close();
    await relay.stop();
  }
});
