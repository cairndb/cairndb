/**
 * The options of where and how a database runs, in a browser: `folder`, `opfsRetry`,
 * `thread: "main"`, `workerUrl` and `wasmUrl`, `timeout`, `onListenerError` and
 * `deleteDatabase({ wait })`.
 */
import { expect, type Page, test } from "@playwright/test";
import { hasOpfs, PACKAGE, PAGE } from "./page.ts";

// biome-ignore lint/suspicious/noExplicitAny: the package in the page, typed loosely in tests
type Any = any;

const NOTES = { notes: { schema: { primaryKey: "id", fields: { id: { type: "string" } } } } };

/** Whether the OPFS folder `path` (names separated by `/`) exists. */
function hasFolder(page: Page, path: string): Promise<boolean> {
  return page.evaluate(async (path) => {
    try {
      let folder = await navigator.storage.getDirectory();
      for (const name of path.split("/")) folder = await folder.getDirectoryHandle(name);
      return true;
    } catch {
      return false;
    }
  }, path);
}

test("folder keeps the databases in another OPFS folder, apart from the default", async ({
  page,
  browserName,
}) => {
  await page.goto(PAGE);
  test.skip(
    browserName === "webkit" && !(await hasOpfs(page)),
    "no OPFS sync access handles in this WebKit",
  );
  const counts = await page.evaluate(
    async ({ PACKAGE, NOTES }) => {
      const { createDatabase } = await import(PACKAGE);
      const mine = await createDatabase({
        name: "kept",
        folder: "myapp/data",
        opfsRetry: { tries: 2, delay: 100 },
        collections: NOTES,
      });
      await mine.collections.notes.insert({ id: "a" });
      // The same name in the default folder is another database, open at the same time.
      const other = await createDatabase({ name: "kept", collections: NOTES });
      const counts = [
        await mine.collections.notes.count().exec(),
        await other.collections.notes.count().exec(),
      ];
      await mine.close();
      await other.deleteDatabase();
      return counts;
    },
    { PACKAGE, NOTES },
  );
  expect(counts).toEqual([1, 0]);
  expect(await hasFolder(page, "myapp/data/kept")).toBe(true);
  expect(await hasFolder(page, "cairndb/kept")).toBe(false);

  // Reopened from the same folder, the record is there; deleted by name and folder, it is gone.
  const again = await page.evaluate(
    async ({ PACKAGE, NOTES }) => {
      const { createDatabase, deleteDatabase } = await import(PACKAGE);
      const db = await createDatabase({ name: "kept", folder: "myapp/data", collections: NOTES });
      const n = await db.collections.notes.count().exec();
      await db.close();
      await deleteDatabase({ name: "kept", folder: "myapp/data" });
      return n;
    },
    { PACKAGE, NOTES },
  );
  expect(again).toBe(1);
  expect(await hasFolder(page, "myapp/data/kept")).toBe(false);
});

test("deleting a database leaves another folder's databases inside its folder", async ({
  page,
  browserName,
}) => {
  await page.goto(PAGE);
  test.skip(
    browserName === "webkit" && !(await hasOpfs(page)),
    "no OPFS sync access handles in this WebKit",
  );
  const count = await page.evaluate(
    async ({ PACKAGE, NOTES }) => {
      const { createDatabase, deleteDatabase } = await import(PACKAGE);
      // "inner" lives in nest/outer/inner, inside the folder of "outer" (nest/outer).
      const outer = await createDatabase({ name: "outer", folder: "nest", collections: NOTES });
      await outer.close();
      const inner = await createDatabase({
        name: "inner",
        folder: "nest/outer",
        collections: NOTES,
      });
      await inner.collections.notes.insert({ id: "a" });
      await inner.close();
      await deleteDatabase({ name: "outer", folder: "nest" });
      const again = await createDatabase({
        name: "inner",
        folder: "nest/outer",
        collections: NOTES,
      });
      const n = await again.collections.notes.count().exec();
      await again.deleteDatabase();
      return n;
    },
    { PACKAGE, NOTES },
  );
  expect(count).toBe(1);
  expect(await hasFolder(page, "nest/outer/.opaque")).toBe(false);
});

test('thread: "main" keeps a database in memory in the page, with rules as functions', async ({
  page,
}) => {
  await page.goto(PAGE);
  const result = await page.evaluate(async (PACKAGE) => {
    const { createDatabase } = await import(PACKAGE);
    const workers: string[] = [];
    const Original = globalThis.Worker;
    // Counts the Workers made while the database opens.
    globalThis.Worker = class extends Original {
      constructor(url: string | URL, options?: WorkerOptions) {
        super(url, options);
        workers.push(String(url));
      }
    };
    try {
      const db = await createDatabase({
        name: "page",
        storage: "memory",
        thread: "main",
        rules: { longest: (input: Any) => input.versions.at(-1)?.value },
        collections: {
          notes: {
            schema: {
              primaryKey: "id",
              fields: {
                id: { type: "string" },
                title: { type: "string", conflicts: "custom:longest" },
              },
            },
          },
        },
      });
      await db.collections.notes.insert({ id: "a", title: "tea" });
      const title = (await db.collections.notes.get("a"))?.title;
      await db.close();
      const refused = await createDatabase({ name: "page", thread: "main" }).catch(
        (e: Any) => e.code,
      );
      return { title, workers: workers.length, refused };
    } finally {
      globalThis.Worker = Original;
    }
  }, PACKAGE);
  expect(result).toEqual({ title: "tea", workers: 0, refused: "invalidValue" });
});

test("workerUrl and wasmUrl name the files the package loads", async ({ page }) => {
  await page.goto(PAGE);
  const result = await page.evaluate(
    async ({ PACKAGE, NOTES }) => {
      const { createDatabase } = await import(PACKAGE);
      const base = new URL(PACKAGE, location.href);
      const db = await createDatabase({
        name: "addressed",
        storage: "memory",
        workerUrl: new URL("./worker.js", base),
        wasmUrl: new URL("./wasm/cairndb_wasm_bg.wasm", base).href,
        collections: NOTES,
      });
      await db.collections.notes.insert({ id: "a" });
      const count = await db.collections.notes.count().exec();
      await db.close();
      const missing = await createDatabase({
        name: "addressed",
        storage: "memory",
        wasmUrl: new URL("./wasm/no-such-file.wasm", base),
      }).catch((e: Any) => e.code);
      return { count, missing };
    },
    { PACKAGE, NOTES },
  );
  expect(result).toEqual({ count: 1, missing: "storage" });
});

test("timeout: an open that waits for a tab that never answers fails with databaseLocked", async ({
  page,
  browserName,
}) => {
  await page.goto(PAGE);
  test.skip(
    browserName === "webkit" && !(await hasOpfs(page)),
    "no OPFS sync access handles in this WebKit",
  );
  const result = await page.evaluate(
    async ({ PACKAGE, NOTES }) => {
      const { createDatabase } = await import(PACKAGE);
      // The page holds the database's lock, as a frozen tab would: no Worker leads.
      let release = () => {};
      const held = new Promise<void>((resolve) => {
        navigator.locks.request("cairndb:stuck", () => {
          resolve();
          return new Promise<void>((r) => {
            release = r;
          });
        });
      });
      await held;
      const started = performance.now();
      const code = await createDatabase({ name: "stuck", timeout: 300, collections: NOTES }).catch(
        (e: Any) => e.code,
      );
      const took = performance.now() - started;
      release();
      // With the lock free, the name opens again, and the given-up Worker holds nothing.
      const db = await createDatabase({ name: "stuck", timeout: 30_000, collections: NOTES });
      await db.deleteDatabase({ wait: 100 });
      return { code, quick: took < 5_000 };
    },
    { PACKAGE, NOTES },
  );
  expect(result).toEqual({ code: "databaseLocked", quick: true });
});

test("onListenerError gets what an app's listener throws", async ({ page }) => {
  await page.goto(PAGE);
  const caught = await page.evaluate(
    async ({ PACKAGE, NOTES }) => {
      const { createDatabase } = await import(PACKAGE);
      const caught: string[] = [];
      const db = await createDatabase({
        name: "listeners",
        storage: "memory",
        collections: NOTES,
        onListenerError: (error: Any) => caught.push(error.message),
      });
      const live = db.collections.notes.find().subscribe((results: Any[]) => {
        if (results.length > 0) throw new Error("from a live query");
      });
      await db.collections.notes.insert({ id: "a" });
      await new Promise((resolve) => setTimeout(resolve, 100));
      live.unsubscribe();
      await db.close();
      return caught;
    },
    { PACKAGE, NOTES },
  );
  expect(caught).toEqual(["from a live query"]);
});
