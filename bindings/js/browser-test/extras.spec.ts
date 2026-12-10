/**
 * The features bound after the first package, in a browser page: data migrations with functions
 * from a module the Worker imports, progress while opening, export and import, upserts and bulk
 * writes, local-only collections, logging, and deleting a database from OPFS.
 */
import { expect, type Page, test } from "@playwright/test";
import { hasOpfs, PAGE } from "./support.ts";

// biome-ignore lint/suspicious/noExplicitAny: the package in the page, typed loosely in tests
type Any = any;

/** Paths on the test server, so TypeScript must not resolve them. */
const PACKAGE = "/bindings/js/dist/browser.js";
const TESTING = "/bindings/js/dist/testing-browser.js";
const MIGRATIONS = "/bindings/js/browser-test/migrations.js";

async function storage(page: Page): Promise<"opfs" | "memory"> {
  await page.goto(PAGE);
  return (await hasOpfs(page)) ? "opfs" : "memory";
}

test("migrations run in the Worker with exact types, and report progress", async ({ page }) => {
  const where = await storage(page);
  const result = await page.evaluate(
    async ({ PACKAGE, MIGRATIONS, where }) => {
      const { createDatabase } = await import(PACKAGE);
      const v1 = {
        version: 1,
        collections: {
          people: {
            primaryKey: "id",
            fields: { id: { type: "string" }, name: { type: "string" }, age: { type: "integer" } },
          },
        },
      };
      const v2 = {
        version: 2,
        collections: {
          people: {
            primaryKey: "id",
            fields: {
              id: { type: "string" },
              first: { type: "string" },
              last: { type: "string" },
              age: { type: "integer" },
              next: { type: "integer" },
            },
            migrate: [
              {
                from: ["name"],
                to: ["first", "last"],
                run: "split",
                examples: [
                  { input: { name: "Zoë Émile" }, output: { first: "Zoë", last: "Émile" } },
                ],
              },
              {
                from: ["age"],
                to: ["next"],
                run: "older",
                examples: [
                  {
                    input: { age: 9_007_199_254_740_993n },
                    output: { next: 9_007_199_254_740_994n },
                  },
                ],
              },
            ],
          },
        },
      };
      const options = { name: "people", storage: where, migrations: MIGRATIONS };
      const progress: { translated: number; total: number }[] = [];
      const failed: unknown[] = [];
      let db: Any;
      if (where === "opfs") {
        const old = await createDatabase({ ...options, schemas: [v1] });
        await old.collection("people").insert({ id: "ada", name: "Ada Lovelace", age: 36 });
        await old.close();
        db = await createDatabase({
          ...options,
          schemas: [v1, v2],
          on: {
            migrationProgress: (p: Any) => progress.push(p),
            migrationFailed: (f: Any) => failed.push(f),
          },
        });
      } else {
        db = await createDatabase({
          ...options,
          schemas: [v1],
          on: {
            migrationProgress: (p: Any) => progress.push(p),
            migrationFailed: (f: Any) => failed.push(f),
          },
        });
        await db.collection("people").insert({ id: "ada", name: "Ada Lovelace", age: 36 });
        await db.addSchemaVersion(v2);
      }
      const ada = await db.collection("people").get("ada");
      const out = {
        first: ada.first,
        last: ada.last,
        next: typeof ada.next === "bigint" ? String(ada.next) : ada.next,
        version: await db.schemaVersion(),
        progress,
        failed,
      };
      await db.deleteDatabase();
      return out;
    },
    { PACKAGE, MIGRATIONS, where },
  );
  expect(result.first).toBe("Ada");
  expect(result.last).toBe("Lovelace");
  expect(result.next).toBe("37");
  expect(result.version).toBe(2);
  expect(result.failed).toEqual([]);
  const last = result.progress.at(-1);
  expect(last?.translated).toBe(last?.total);
});

test("export, import, upserts, bulk writes, local-only collections and logs", async ({ page }) => {
  const where = await storage(page);
  const result = await page.evaluate(
    async ({ PACKAGE, TESTING, where }) => {
      const { createDatabase } = await import(PACKAGE);
      const { createTestDatabase, sync } = await import(TESTING);
      const collections = {
        notes: {
          schema: {
            primaryKey: "id",
            fields: { id: { type: "string" }, text: { type: "string" }, n: { type: "integer" } },
          },
        },
        drafts: { schema: { primaryKey: "id", local: true, fields: { id: { type: "string" } } } },
      };
      const entries: Any[] = [];
      const db = await createDatabase({
        name: "extras",
        storage: where,
        collections,
        log: { level: "debug", callback: (e: Any) => entries.push(e) },
      });
      await db.notes.upsert({ id: "a", text: "first" });
      await db.notes.upsert({ id: "a", n: 9_007_199_254_740_993n });
      const bulk = await db.notes.bulkInsert([{ id: "a" }, { id: "b", text: "second" }]);
      await db.drafts.insert({ id: "mine" });
      const exported = await new Response(db.export()).text();

      const copy = await createDatabase({ name: "extras", storage: "memory", collections });
      const blob = new Blob([exported]);
      const imported = await copy.import(blob.stream());
      const again = await new Response(copy.export()).text();
      const a = await copy.notes.get("a");

      const x = await createTestDatabase({ device: "X", collections });
      const y = await createTestDatabase({ device: "Y", collections });
      await x.notes.insert({ id: "shared" });
      await x.drafts.insert({ id: "local" });
      await sync(x, y);
      const out = {
        bulk: bulk.map((r: Any) => (r.ok ? r.key : r.error.code)),
        lines: exported.split("\n").length,
        same: again === exported,
        imported,
        text: a.text,
        n: String(a.n),
        synced: (await y.notes.get("shared")) !== undefined,
        local: (await y.drafts.get("local")) !== undefined,
        committed: entries.some((e) => e.event === "committed" && e.database === "extras"),
      };
      for (const d of [copy, x, y]) await d.close();
      await db.deleteDatabase();
      return out;
    },
    { PACKAGE, TESTING, where },
  );
  expect(result.bulk).toEqual(["exists", "b"]);
  expect(result.lines).toBe(5);
  expect(result.same).toBe(true);
  expect(result.imported).toEqual({ records: 3 });
  expect(result.text).toBe("first");
  expect(result.n).toBe("9007199254740993");
  expect(result.synced).toBe(true);
  expect(result.local).toBe(false);
  expect(result.committed).toBe(true);
});

/** Opens the database `doomed` in OPFS in a page, as `window.db`. */
async function openDoomed(page: Page): Promise<void> {
  await page.goto(PAGE);
  await page.evaluate(async (PACKAGE) => {
    const { createDatabase } = await import(PACKAGE);
    const db = await createDatabase({
      name: "doomed",
      collections: { notes: { schema: { primaryKey: "id", fields: { id: { type: "string" } } } } },
    });
    await db.notes.upsert({ id: "a" });
    (globalThis as unknown as { db: unknown }).db = db;
  }, PACKAGE);
}

/** Whether the OPFS directory of the database `doomed` exists. */
function hasDirectory(page: Page): Promise<boolean> {
  return page.evaluate(async () => {
    try {
      const root = await navigator.storage.getDirectory();
      await (await root.getDirectoryHandle("cairndb")).getDirectoryHandle("doomed");
      return true;
    } catch {
      return false;
    }
  });
}

test("deleting a database in OPFS, and refusing while another tab has it", async ({
  context,
  page,
  browserName,
}) => {
  await page.goto(PAGE);
  test.skip(
    browserName === "webkit" && !(await hasOpfs(page)),
    "no OPFS sync access handles in this WebKit",
  );
  const second = await context.newPage();
  await openDoomed(page);
  await openDoomed(second);
  expect(await hasDirectory(page)).toBe(true);

  // Open in two tabs: neither may delete it, by its handle or by name.
  const refused = await page.evaluate(async (PACKAGE) => {
    const { deleteDatabase } = await import(PACKAGE);
    const db = (globalThis as unknown as { db: Any }).db;
    const codes: string[] = [];
    await db.deleteDatabase().catch((e: Any) => codes.push(e.code));
    await deleteDatabase({ name: "doomed" }).catch((e: Any) => codes.push(e.code));
    codes.push(String(await db.notes.count().exec()));
    return codes;
  }, PACKAGE);
  expect(refused).toEqual(["databaseLocked", "databaseLocked", "1"]);

  // Alone, the tab deletes it.
  await second.evaluate(async () => {
    await (globalThis as unknown as { db: Any }).db.close();
  });
  await second.close();
  await page.evaluate(async () => {
    await (globalThis as unknown as { db: Any }).db.deleteDatabase();
  });
  expect(await hasDirectory(page)).toBe(false);

  // Opened again, it is new and empty; closed, it is deleted by name.
  const count = await page.evaluate(async (PACKAGE) => {
    const { createDatabase, deleteDatabase } = await import(PACKAGE);
    const db = await createDatabase({
      name: "doomed",
      collections: { notes: { schema: { primaryKey: "id", fields: { id: { type: "string" } } } } },
    });
    const n = await db.notes.count().exec();
    await db.close();
    await deleteDatabase({ name: "doomed" });
    return n;
  }, PACKAGE);
  expect(count).toBe(0);
  expect(await hasDirectory(page)).toBe(false);

  // Opened without collections, it is deleted all the same, also at once after opening.
  const bare = await page.evaluate(async (PACKAGE) => {
    const { createDatabase } = await import(PACKAGE);
    const notes = { notes: { schema: { primaryKey: "id", fields: { id: { type: "string" } } } } };
    const db = await createDatabase({ name: "doomed", collections: notes });
    await db.notes.insert({ id: "a" });
    await db.close();
    const again = await createDatabase({ name: "doomed" });
    await again.deleteDatabase();
    const fresh = await createDatabase({ name: "doomed", collections: notes });
    const n = await fresh.notes.count().exec();
    await fresh.close();
    return n;
  }, PACKAGE);
  expect(bare).toBe(0);
});
