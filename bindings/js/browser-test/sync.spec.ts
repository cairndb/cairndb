/**
 * Sync in browsers: the Worker that holds the database runs it, with the device keys sealed
 * under a key the browser keeps; and two browser contexts, two devices, syncing through the
 * relay program on localhost, which lets the test page's origin in (CORS). The relay program
 * is the workspace's `cairndb-relay` binary (`cargo build -p cairndb-relay-server`); without
 * it that test is skipped, unless `REQUIRE_RELAY` is set.
 */
import { type ChildProcess, spawn } from "node:child_process";
import { existsSync, mkdtempSync, rmSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { type Browser, expect, type Page, test } from "@playwright/test";
import { hasOpfs, PACKAGE, PAGE } from "./page.ts";

const RELAY = fileURLToPath(
  new URL(
    `../../../target/debug/cairndb-relay${process.platform === "win32" ? ".exe" : ""}`,
    import.meta.url,
  ),
);

/** `cairndb/sync` on the test server. */
const SYNC = "/bindings/js/dist/sync-setup.js";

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

/** A free port on localhost. */
function freePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const server = createServer();
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const port = (server.address() as { port: number }).port;
      server.close(() => resolve(port));
    });
  });
}

/** The relay program on a free port, letting pages of `allowed` in; its origin. */
async function startRelay(allowed: string, store: string): Promise<[ChildProcess, string]> {
  const port = await freePort();
  const origin = `http://127.0.0.1:${port}`;
  const relay = spawn(RELAY, [], {
    env: {
      ...process.env,
      CAIRNDB_RELAY_LISTEN: `127.0.0.1:${port}`,
      CAIRNDB_RELAY_ORIGIN: origin,
      CAIRNDB_RELAY_ADMISSION: "open",
      CAIRNDB_RELAY_STORE: join(store, "relay.sqlite3"),
      CAIRNDB_RELAY_ALLOWED_ORIGINS: allowed,
    },
    stdio: "ignore",
  });
  const end = Date.now() + 30_000;
  for (;;) {
    try {
      if ((await fetch(`${origin}/v1/health`)).ok) return [relay, origin];
    } catch {
      // Not listening yet.
    }
    if (Date.now() > end) throw new Error("the relay never answered");
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
}

/** A page in a context of its own (its own OPFS and IndexedDB): one device. */
async function device(browser: Browser, baseURL: string): Promise<Page> {
  const context = await browser.newContext({ baseURL });
  const page = await context.newPage();
  await page.goto(PAGE);
  return page;
}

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
  test.skip(
    !existsSync(RELAY) && !process.env.REQUIRE_RELAY,
    "no relay program (run `cargo build -p cairndb-relay-server`)",
  );
  const site = new URL(baseURL ?? "").origin;
  await page.goto(PAGE);
  const opfs = await hasOpfs(page);
  const store = mkdtempSync(join(tmpdir(), "cairndb-browser-relay-"));
  const [relay, origin] = await startRelay(site, store);
  const a = await device(browser, site);
  const b = await device(browser, site);
  try {
    await open(a, origin, opfs);
    await open(b, origin, opfs);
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
    if (relay.exitCode === null) {
      const exited = new Promise((resolve) => relay.once("exit", resolve));
      relay.kill();
      await exited;
    }
    rmSync(store, { recursive: true, force: true });
  }
});
