/**
 * Several tabs on one database: one tab's Worker leads and the others forward to it; when the
 * leading tab closes another takes over, and nothing written is lost or stored twice. Needs OPFS,
 * so it is skipped where the browser lacks it (WebKit on Windows).
 */
import { expect, type Page, test } from "@playwright/test";
import { hasOpfs, PAGE } from "./support.ts";

/** Opens the database `tabs` in a page and keeps it as `window.db`. */
async function open(page: Page): Promise<void> {
  await page.goto(PAGE);
  await page.evaluate(async () => {
    // A path on the test server, so TypeScript must not resolve it.
    const path = "/bindings/js/dist/browser.js";
    const { createDatabase } = await import(path);
    const db = await createDatabase({
      name: "tabs",
      collections: {
        notes: {
          schema: {
            primaryKey: "id",
            fields: { id: { type: "string" }, text: { type: "string" }, n: { type: "counter" } },
          },
        },
      },
    });
    (globalThis as unknown as { db: unknown }).db = db;
  });
}

// biome-ignore lint/suspicious/noExplicitAny: the page's database, typed loosely in tests
type Db = any;

test("tabs share a database and hand it over", async ({ context, page, browserName }) => {
  await page.goto(PAGE);
  // Only Playwright's WebKit on Windows may lack OPFS; every other browser must have it.
  test.skip(
    browserName === "webkit" && !(await hasOpfs(page)),
    "no OPFS sync access handles in this WebKit",
  );

  const first = page;
  const second = await context.newPage();
  await open(first);
  await open(second);

  // A write in the first tab is seen by the second, and live in it.
  await second.evaluate(() => {
    const db = (globalThis as unknown as { db: Db }).db;
    const seen: string[][] = [];
    (globalThis as unknown as { seen: string[][] }).seen = seen;
    db.notes
      .find({ sort: [{ id: "asc" }] })
      .subscribe((r: { id: string }[]) => seen.push(r.map((x) => x.id)));
  });
  await first.evaluate(async () => {
    const db = (globalThis as unknown as { db: Db }).db;
    await db.notes.insert({ id: "a", text: "from the first tab" });
  });
  await expect
    .poll(() => second.evaluate(() => (globalThis as unknown as { seen: string[][] }).seen.at(-1)))
    .toEqual(["a"]);

  // The second tab writes while the first, which leads, closes: the write is stored once.
  await second.evaluate(() => {
    const db = (globalThis as unknown as { db: Db }).db;
    (globalThis as unknown as { pending: Promise<unknown> }).pending = Promise.all(
      Array.from({ length: 20 }, () => db.notes.add("a", "n", 1)),
    );
  });
  await first.close();
  await second.evaluate(() => (globalThis as unknown as { pending: Promise<unknown> }).pending);
  const after = await second.evaluate(async () => {
    const db = (globalThis as unknown as { db: Db }).db;
    await db.notes.insert({ id: "b", text: "after the hand-over" });
    const a = await db.notes.get("a");
    return { n: String(a.n), count: await db.notes.count().exec() };
  });
  expect(after).toEqual({ n: "20", count: 2 });
  // The live query kept going across the hand-over.
  await expect
    .poll(() => second.evaluate(() => (globalThis as unknown as { seen: string[][] }).seen.at(-1)))
    .toEqual(["a", "b"]);

  // The records outlive the tab: reload and read them again.
  await second.evaluate(() => (globalThis as unknown as { db: Db }).db.close());
  await second.reload();
  await open(second);
  const reloaded = await second.evaluate(async () => {
    const db = (globalThis as unknown as { db: Db }).db;
    return (await db.notes.find({ sort: [{ id: "asc" }] }).exec()).map(
      (r: { id: string; n: bigint }) => `${r.id}:${r.n}`,
    );
  });
  expect(reloaded).toEqual(["a:20", "b:0"]);
});

test("an invalid schema is refused in OPFS too", async ({ page, browserName }) => {
  await page.goto(PAGE);
  test.skip(
    browserName === "webkit" && !(await hasOpfs(page)),
    "no OPFS sync access handles in this WebKit",
  );
  const code = await page.evaluate(async () => {
    const path = "/bindings/js/dist/browser.js";
    const { createDatabase } = await import(path);
    const db = await createDatabase({ name: "invalid" });
    try {
      await db.addCollections({ notes: { schema: { primaryKey: "missing", fields: {} } } });
      return "accepted";
    } catch (error) {
      return (error as { code?: string }).code;
    } finally {
      await db.close();
    }
  });
  expect(code).toBe("invalidSchema");
});
