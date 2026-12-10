/** Deleting a database from OPFS in a browser page, and refusing while another tab has it. */
import { expect, type Page, test } from "@playwright/test";
import { hasOpfs, PACKAGE, PAGE } from "./page.ts";

// biome-ignore lint/suspicious/noExplicitAny: the package in the page, typed loosely in tests
type Any = any;

/** Opens the database `doomed` in OPFS in a page, as `window.db`. */
async function openDoomed(page: Page): Promise<void> {
  await page.goto(PAGE);
  await page.evaluate(async (PACKAGE) => {
    const { createDatabase } = await import(PACKAGE);
    const db = await createDatabase({
      name: "doomed",
      collections: { notes: { schema: { primaryKey: "id", fields: { id: { type: "string" } } } } },
    });
    await db.collections.notes.upsert({ id: "a" });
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
    codes.push(String(await db.collections.notes.count().exec()));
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
    const n = await db.collections.notes.count().exec();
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
    await db.collections.notes.insert({ id: "a" });
    await db.close();
    const again = await createDatabase({ name: "doomed" });
    await again.deleteDatabase();
    const fresh = await createDatabase({ name: "doomed", collections: notes });
    const n = await fresh.collections.notes.count().exec();
    await fresh.close();
    return n;
  }, PACKAGE);
  expect(bare).toBe(0);
});

test("a name that is not a database name is refused before anything is stored", async ({
  page,
}) => {
  await page.goto(PAGE);
  const result = await page.evaluate(async (PACKAGE) => {
    const { createDatabase, deleteDatabase } = await import(PACKAGE);
    const opened = await createDatabase({ name: "Shop" }).then(
      () => "opened",
      (e: Any) => e.name,
    );
    const deleted = await deleteDatabase({ name: "Shop", storage: "memory" }).then(
      () => "deleted",
      (e: Any) => e.name,
    );
    let stored = false;
    try {
      const root = await navigator.storage.getDirectory();
      await (await root.getDirectoryHandle("cairndb")).getDirectoryHandle("Shop");
      stored = true;
    } catch {
      // Nothing named after it.
    }
    return { opened, deleted, stored };
  }, PACKAGE);
  expect(result).toEqual({
    opened: "InvalidValueError",
    deleted: "InvalidValueError",
    stored: false,
  });
});
