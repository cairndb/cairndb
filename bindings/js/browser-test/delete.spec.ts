/**
 * Deleting a database from OPFS in a browser page: refused while another tab has it, and waiting
 * for a tab that has closed. What a closing tab leaves for a moment is a Web Lock, so these tests
 * hold that lock themselves and let it go when the delete waits: no test depends on timing.
 */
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

/** Longer than any test: a delete given it that ends was not ended by its time limit. */
const LONG_WAIT = 600_000;

/**
 * Asks for the Web Lock `name` in a page, as `window.release` to let it go. Resolves once the
 * lock is held or, with `queued`, once it is next in line for it.
 */
async function takeLock(page: Page, name: string, queued = false): Promise<void> {
  await page.evaluate(
    async ([name, queued]) => {
      const held = new Promise<void>((resolve) => {
        navigator.locks.request(name, () => {
          resolve();
          return new Promise<void>((release) => {
            (globalThis as unknown as { release: () => void }).release = release;
          });
        });
      });
      if (!queued) return held;
      while (!(await navigator.locks.query()).pending?.some((lock) => lock.name === name)) {
        await new Promise((resolve) => setTimeout(resolve, 10));
      }
    },
    [name, queued] as const,
  );
}

/**
 * Starts deleting `doomed` in a page, as `window.deleting`: "deleted" or the error's code.
 * Resolves once the delete has asked the other tabs, or has ended.
 */
async function startDelete(page: Page, wait: number): Promise<void> {
  await page.evaluate(async (wait) => {
    const g = globalThis as unknown as { db: Any; deleting: Promise<string> };
    const channel = new BroadcastChannel("cairndb:doomed");
    const asked = new Promise<void>((resolve) => {
      channel.onmessage = (event) => {
        if (event.data.type === "whoIsOpen") resolve();
      };
    });
    g.deleting = g.db.deleteDatabase({ wait }).then(
      () => "deleted",
      (e: Any) => e.code,
    );
    await Promise.race([asked, g.deleting]);
    channel.close();
  }, wait);
}

function deleteEnded(page: Page): Promise<string> {
  return page.evaluate(() => (globalThis as unknown as { deleting: Promise<string> }).deleting);
}

function release(page: Page): Promise<void> {
  return page.evaluate(() => (globalThis as unknown as { release: () => void }).release());
}

test("a delete waits until a closed tab's lock is gone", async ({ context, page, browserName }) => {
  await page.goto(PAGE);
  test.skip(
    browserName === "webkit" && !(await hasOpfs(page)),
    "no OPFS sync access handles in this WebKit",
  );
  await openDoomed(page);
  const other = await context.newPage();
  await other.goto(PAGE);
  await takeLock(other, "cairndb:doomed:tab:closed");
  // The lock stays: refused at once with no `wait`, or once `wait` is over, and the database is still open.
  for (const wait of [0, 50]) {
    await startDelete(page, wait);
    expect(await deleteEnded(page)).toBe("databaseLocked");
  }
  const count = await page.evaluate(() =>
    (globalThis as unknown as { db: Any }).db.collections.notes.count().exec(),
  );
  expect(count).toBe(1);
  // The lock goes: deleted.
  await startDelete(page, LONG_WAIT);
  await release(other);
  expect(await deleteEnded(page)).toBe("deleted");
  expect(await hasDirectory(page)).toBe(false);
});

test("a tab that is alone deletes with no `wait`", async ({ page, browserName }) => {
  await page.goto(PAGE);
  test.skip(
    browserName === "webkit" && !(await hasOpfs(page)),
    "no OPFS sync access handles in this WebKit",
  );
  for (let round = 0; round < 5; round++) {
    await openDoomed(page);
    await startDelete(page, 0);
    expect(await deleteEnded(page)).toBe("deleted");
  }
});

test("a delete waits until this tab has taken over from a closed one", async ({
  context,
  page,
  browserName,
}) => {
  await page.goto(PAGE);
  test.skip(
    browserName === "webkit" && !(await hasOpfs(page)),
    "no OPFS sync access handles in this WebKit",
  );
  const leader = await context.newPage();
  await openDoomed(leader);
  // Next in line for the database's lock, so that the hand-over stops here until it is let go.
  const between = await context.newPage();
  await between.goto(PAGE);
  await takeLock(between, "cairndb:doomed", true);
  await openDoomed(page);
  await leader.evaluate(() => (globalThis as unknown as { db: Any }).db.close());
  await startDelete(page, LONG_WAIT);
  await release(between);
  expect(await deleteEnded(page)).toBe("deleted");
  expect(await hasDirectory(page)).toBe(false);
});

test("a delete is refused by a tab's answer, not after `wait`", async ({
  context,
  page,
  browserName,
}) => {
  await page.goto(PAGE);
  test.skip(
    browserName === "webkit" && !(await hasOpfs(page)),
    "no OPFS sync access handles in this WebKit",
  );
  const follower = await context.newPage();
  await openDoomed(page);
  await openDoomed(follower);
  // By the tab that holds the database, then by the other one.
  for (const tab of [page, follower]) {
    await startDelete(tab, LONG_WAIT);
    expect(await deleteEnded(tab)).toBe("databaseLocked");
    const count = await tab.evaluate(() =>
      (globalThis as unknown as { db: Any }).db.collections.notes.count().exec(),
    );
    expect(count).toBe(1);
  }
});

test("two tabs that delete at once are both refused", async ({ context, page, browserName }) => {
  await page.goto(PAGE);
  test.skip(
    browserName === "webkit" && !(await hasOpfs(page)),
    "no OPFS sync access handles in this WebKit",
  );
  const second = await context.newPage();
  await openDoomed(page);
  await openDoomed(second);
  await Promise.all([startDelete(page, LONG_WAIT), startDelete(second, LONG_WAIT)]);
  expect(await deleteEnded(page)).toBe("databaseLocked");
  expect(await deleteEnded(second)).toBe("databaseLocked");
  for (const tab of [page, second]) {
    const count = await tab.evaluate(() =>
      (globalThis as unknown as { db: Any }).db.collections.notes.count().exec(),
    );
    expect(count).toBe(1);
  }
});

test("closing the database while a delete waits keeps it", async ({
  context,
  page,
  browserName,
}) => {
  await page.goto(PAGE);
  test.skip(
    browserName === "webkit" && !(await hasOpfs(page)),
    "no OPFS sync access handles in this WebKit",
  );
  await openDoomed(page);
  const other = await context.newPage();
  await other.goto(PAGE);
  await takeLock(other, "cairndb:doomed:tab:closed");
  await startDelete(page, LONG_WAIT);
  await page.evaluate(() => (globalThis as unknown as { db: Any }).db.close());
  expect(await deleteEnded(page)).toBe("databaseClosed");
  await release(other);
  const kept = await page.evaluate(async (PACKAGE) => {
    const { createDatabase } = await import(PACKAGE);
    const db = await createDatabase({
      name: "doomed",
      collections: { notes: { schema: { primaryKey: "id", fields: { id: { type: "string" } } } } },
    });
    return db.collections.notes.count().exec();
  }, PACKAGE);
  expect(kept).toBe(1);
});

test("a tab that opens while a delete waits makes it fail", async ({
  context,
  page,
  browserName,
}) => {
  await page.goto(PAGE);
  test.skip(
    browserName === "webkit" && !(await hasOpfs(page)),
    "no OPFS sync access handles in this WebKit",
  );
  await openDoomed(page);
  const other = await context.newPage();
  await other.goto(PAGE);
  await takeLock(other, "cairndb:doomed:tab:closed");
  await startDelete(page, LONG_WAIT);
  const late = await context.newPage();
  await openDoomed(late);
  expect(await deleteEnded(page)).toBe("databaseLocked");
  for (const tab of [page, late]) {
    const count = await tab.evaluate(() =>
      (globalThis as unknown as { db: Any }).db.collections.notes.count().exec(),
    );
    expect(count).toBe(1);
  }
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
