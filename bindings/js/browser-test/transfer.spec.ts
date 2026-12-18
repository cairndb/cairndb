/**
 * Export and import, upserts and bulk writes, local-only collections and logging, in a browser
 * page.
 */
import { expect, test } from "@playwright/test";
import { PACKAGE, PAGE, storage, TESTING } from "./page.ts";

// biome-ignore lint/suspicious/noExplicitAny: the package in the page, typed loosely in tests
type Any = any;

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
      await db.collections.notes.upsert({ id: "a", text: "first" });
      await db.collections.notes.upsert({ id: "a", n: 9_007_199_254_740_993n });
      const bulk = await db.collections.notes.bulkInsert([
        { id: "a" },
        { id: "b", text: "second" },
      ]);
      await db.collections.drafts.insert({ id: "mine" });
      const exported = await new Response(db.export()).text();

      const copy = await createDatabase({ name: "extras", storage: "memory", collections });
      const blob = new Blob([exported]);
      const imported = await copy.import(blob.stream());
      const again = await new Response(copy.export()).text();
      const a = await copy.collections.notes.get("a");

      // Larger than one piece: staged in the database through the Worker.
      const big = [exported.split("\n")[0]];
      big.push(JSON.stringify({ collection: "notes", key: "a", values: { text: "replaced" } }));
      for (let i = 0; i < 1500; i += 1) {
        big.push(
          JSON.stringify({ collection: "notes", key: `k${i}`, values: { text: "x".repeat(1000) } }),
        );
      }
      const staged = await db.import(new Blob([`${big.join("\n")}\n`]), { onExisting: "replace" });
      const replaced = (await db.collections.notes.get("a")).text;

      const x = await createTestDatabase({ device: "X", collections });
      const y = await createTestDatabase({ device: "Y", collections });
      await x.collections.notes.insert({ id: "shared" });
      await x.collections.drafts.insert({ id: "local" });
      await sync(x, y);
      const out = {
        bulk: bulk.map((r: Any) => (r.ok ? r.key : r.error.code)),
        lines: exported.split("\n").length,
        same: again === exported,
        imported,
        staged,
        replaced,
        text: a.text,
        n: String(a.n),
        synced: (await y.collections.notes.get("shared")) !== undefined,
        local: (await y.collections.drafts.get("local")) !== undefined,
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
  expect(result.imported).toEqual({ records: 3, replaced: 0, skipped: 0 });
  expect(result.staged).toEqual({ records: 1500, replaced: 1, skipped: 0 });
  expect(result.replaced).toBe("replaced");
  expect(result.text).toBe("first");
  expect(result.n).toBe("9007199254740993");
  expect(result.synced).toBe(true);
  expect(result.local).toBe(false);
  expect(result.committed).toBe(true);
});

test("a value the Worker cannot be sent fails the one call", async ({ page }) => {
  await page.goto(PAGE);
  const result = await page.evaluate(async (PACKAGE) => {
    const { createDatabase } = await import(PACKAGE);
    const db = await createDatabase({
      name: "unsendable",
      storage: "memory",
      collections: { notes: { schema: { primaryKey: "id", fields: { id: { type: "string" } } } } },
    });
    const failed = await db.collections.notes.insert({ id: "a", text: () => {} }).then(
      () => "inserted",
      (e: Any) => `${e.name} ${e.code}`,
    );
    await db.collections.notes.insert({ id: "b" });
    const count = await db.collections.notes.count().exec();
    await db.close();
    return { failed, count };
  }, PACKAGE);
  expect(result).toEqual({ failed: "InvalidValueError invalidValue", count: 1 });
});
