/**
 * Data migrations in a browser page: functions from a module the Worker imports, with exact
 * types, and progress while opening.
 */
import { expect, test } from "@playwright/test";
import { PACKAGE, storage } from "./page.ts";

// biome-ignore lint/suspicious/noExplicitAny: the package in the page, typed loosely in tests
type Any = any;

const MIGRATIONS = "/bindings/js/browser-test/migrations.js";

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
