/**
 * Several tabs on one database: one tab's Worker leads and the others forward to it; when the
 * leading tab closes another takes over, and nothing written is lost or stored twice. A follower
 * tab that closes is let go; a leading tab that closes in the middle of its writes leaves a whole
 * database; a tab that opens while another deletes the database loses nothing. Needs OPFS, so it
 * is skipped where the browser lacks it (WebKit on Windows).
 */
import { expect, type Page, test } from "@playwright/test";
import { hasOpfs, PACKAGE, PAGE, TESTING } from "./page.ts";

/** Opens the database `name` (`tabs` by default) in a page and keeps it as `window.db`. */
async function open(page: Page, name = "tabs"): Promise<void> {
  await page.goto(PAGE);
  await page.evaluate(
    async ([PACKAGE, name]) => {
      const { createDatabase } = await import(PACKAGE);
      const db = await createDatabase({
        name,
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
    },
    [PACKAGE, name] as const,
  );
}

// biome-ignore lint/suspicious/noExplicitAny: the page's database, typed loosely in tests
type Db = any;

/** One update of a live query: its records' keys, and the keys its changes add. */
interface Update {
  records: string[];
  added: string[];
}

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
    db.collections.notes
      .find({ sort: [{ id: "asc" }] })
      .subscribe((r: { id: string }[]) => seen.push(r.map((x) => x.id)));
  });
  await first.evaluate(async () => {
    const db = (globalThis as unknown as { db: Db }).db;
    await db.collections.notes.insert({ id: "a", text: "from the first tab" });
  });
  await expect
    .poll(() => second.evaluate(() => (globalThis as unknown as { seen: string[][] }).seen.at(-1)))
    .toEqual(["a"]);

  // The second tab writes while the first, which leads, closes: the write is stored once.
  await second.evaluate(() => {
    const db = (globalThis as unknown as { db: Db }).db;
    (globalThis as unknown as { pending: Promise<unknown> }).pending = Promise.all(
      Array.from({ length: 20 }, () => db.collections.notes.add("a", "n", 1)),
    );
  });
  await first.close();
  await second.evaluate(() => (globalThis as unknown as { pending: Promise<unknown> }).pending);
  const after = await second.evaluate(async () => {
    const db = (globalThis as unknown as { db: Db }).db;
    await db.collections.notes.insert({ id: "b", text: "after the hand-over" });
    const a = await db.collections.notes.get("a");
    return { n: String(a.n), count: await db.collections.notes.count().exec() };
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
    return (await db.collections.notes.find({ sort: [{ id: "asc" }] }).exec()).map(
      (r: { id: string; n: bigint }) => `${r.id}:${r.n}`,
    );
  });
  expect(reloaded).toEqual(["a:20", "b:0"]);
});

test("a following tab's live query repeats nothing after a hand-over", async ({
  context,
  page,
  browserName,
}) => {
  await page.goto(PAGE);
  test.skip(
    browserName === "webkit" && !(await hasOpfs(page)),
    "no OPFS sync access handles in this WebKit",
  );
  // Three tabs in this order: the first leads, the second takes over when it closes, and the
  // third follows both, with a live query.
  const second = await context.newPage();
  const third = await context.newPage();
  await open(page, "follow");
  await open(second, "follow");
  await open(third, "follow");
  await third.evaluate(() => {
    const db = (globalThis as unknown as { db: Db }).db;
    const seen: Update[] = [];
    (globalThis as unknown as { seen: Update[] }).seen = seen;
    db.collections.notes
      .find({ sort: [{ id: "asc" }] })
      .subscribe((r: { id: string }[], changes: { type: string; record?: { id: string } }[]) =>
        seen.push({
          records: r.map((x) => x.id),
          added: changes.flatMap((c) => (c.type === "added" && c.record ? [c.record.id] : [])),
        }),
      );
  });
  await page.evaluate(() =>
    (globalThis as unknown as { db: Db }).db.collections.notes.insert({ id: "a", text: "first" }),
  );
  const last = () =>
    third.evaluate(() => (globalThis as unknown as { seen: Update[] }).seen.at(-1)?.records);
  await expect.poll(last).toEqual(["a"]);
  await page.close();
  // The second tab leads now; the third sends it its live query again.
  await second.evaluate(() =>
    (globalThis as unknown as { db: Db }).db.collections.notes.insert({ id: "b", text: "second" }),
  );
  await expect.poll(last).toEqual(["a", "b"]);
  await third.evaluate(() =>
    (globalThis as unknown as { db: Db }).db.collections.notes.insert({ id: "c", text: "third" }),
  );
  await expect.poll(last).toEqual(["a", "b", "c"]);
  // No update repeats the one before it, or adds a record the one before it had
  // (`spec/query.md` section 11).
  const updates = await third.evaluate(() => (globalThis as unknown as { seen: Update[] }).seen);
  expect(updates.map((u) => u.records)).toEqual([[], ["a"], ["a", "b"], ["a", "b", "c"]]);
  expect(updates.map((u) => u.added)).toEqual([[], ["a"], ["b"], ["c"]]);
  await third.evaluate(() => (globalThis as unknown as { db: Db }).db.close());
  await second.evaluate(() => (globalThis as unknown as { db: Db }).db.close());
});

test("each tab's query options apply to its own reads", async ({ context, page, browserName }) => {
  await page.goto(PAGE);
  test.skip(
    browserName === "webkit" && !(await hasOpfs(page)),
    "no OPFS sync access handles in this WebKit",
  );
  const second = await context.newPage();
  // The first tab leads, with requireIndex on; the second follows, with it off.
  for (const [tab, requireIndex] of [
    [page, true],
    [second, false],
  ] as const) {
    await tab.goto(PAGE);
    await tab.evaluate(
      async ([PACKAGE, requireIndex]) => {
        const { createDatabase } = await import(PACKAGE);
        (globalThis as unknown as { db: Db }).db = await createDatabase({
          name: "options",
          requireIndex,
          collections: {
            notes: {
              schema: {
                primaryKey: "id",
                fields: { id: { type: "string" }, text: { type: "string" } },
              },
            },
          },
        });
      },
      [PACKAGE, requireIndex] as const,
    );
  }
  /** What an unindexed count gives in `tab`: the count, or the error's code. */
  const count = (tab: Page) =>
    tab.evaluate(async () => {
      const db = (globalThis as unknown as { db: Db }).db;
      try {
        return await db.collections.notes.count({ where: { text: "x" } }).exec();
      } catch (error) {
        return (error as { code?: string }).code;
      }
    });
  expect(await count(page)).toBe("noIndex");
  expect(await count(second)).toBe(0);
  await second.evaluate(() =>
    (globalThis as unknown as { db: Db }).db.setQueryOptions({ requireIndex: true }),
  );
  await page.evaluate(() =>
    (globalThis as unknown as { db: Db }).db.setQueryOptions({ requireIndex: false }),
  );
  expect(await count(page)).toBe(0);
  expect(await count(second)).toBe("noIndex");
  // The second tab leads now, and keeps its own options.
  await page.close();
  expect(await count(second)).toBe("noIndex");
  await second.evaluate(() => (globalThis as unknown as { db: Db }).db.close());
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

test("a follower tab that closes without closing its database is let go", async ({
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
  await open(page, "follower");
  await open(follower, "follower");
  // The follower has a live query and a write served by the leader, then its tab closes.
  await follower.evaluate(async () => {
    const db = (globalThis as unknown as { db: Db }).db;
    db.collections.notes.find().subscribe(() => {});
    await db.collections.notes.insert({ id: "f", text: "from the follower" });
  });
  await follower.close();
  // The leader goes on, and once the follower's tab lock is gone it may delete the database.
  const result = await page.evaluate(async () => {
    const db = (globalThis as unknown as { db: Db }).db;
    await db.collections.notes.insert({ id: "l", text: "from the leader" });
    const count = await db.collections.notes.count().exec();
    for (let attempt = 0; ; attempt++) {
      try {
        await db.deleteDatabase();
        return { count, deleted: true };
      } catch (error) {
        if ((error as { code?: string }).code !== "databaseLocked" || attempt === 50) {
          return { count, deleted: false, error: String(error) };
        }
        await new Promise((resolve) => setTimeout(resolve, 200));
      }
    }
  });
  expect(result).toEqual({ count: 2, deleted: true });
});

test("a leading tab that closes during its writes leaves a whole database", async ({
  context,
  page,
  browserName,
}) => {
  await page.goto(PAGE);
  test.skip(
    browserName === "webkit" && !(await hasOpfs(page)),
    "no OPFS sync access handles in this WebKit",
  );
  const survivor = await context.newPage();
  await open(page, "crash");
  await open(survivor, "crash");
  // The leader writes one record at a time, in order, and its tab closes in the middle.
  await page.evaluate(() => {
    const db = (globalThis as unknown as { db: Db }).db;
    (async () => {
      for (let i = 0; i < 2000; i++) {
        await db.collections.notes.insert({
          id: String(i).padStart(4, "0"),
          text: "x".repeat(500),
        });
      }
    })().catch(() => {});
  });
  await expect
    .poll(() =>
      survivor.evaluate(() =>
        (globalThis as unknown as { db: Db }).db.collections.notes.count().exec(),
      ),
    )
    .toBeGreaterThan(20);
  await page.close({ runBeforeUnload: false });
  // The other tab takes over: every write before the close is there, in order, and the record
  // tables agree with the change log.
  const result = await survivor.evaluate(async (TESTING) => {
    const { checkDerivedTables } = await import(TESTING);
    const db = (globalThis as unknown as { db: Db }).db;
    await db.collections.notes.insert({ id: "after", text: "after the close" });
    const ids = (await db.collections.notes.find({ sort: [{ id: "asc" }] }).exec()).map(
      (r: { id: string }) => r.id,
    );
    await checkDerivedTables(db);
    await db.deleteDatabase();
    return ids;
  }, TESTING);
  expect(result.at(-1)).toBe("after");
  const written = result.slice(0, -1);
  expect(written.length).toBeGreaterThan(20);
  expect(written).toEqual(written.map((_: string, i: number) => String(i).padStart(4, "0")));
});

test("a tab that opens while another deletes the database loses nothing", async ({
  context,
  page,
  browserName,
}) => {
  await page.goto(PAGE);
  test.skip(
    browserName === "webkit" && !(await hasOpfs(page)),
    "no OPFS sync access handles in this WebKit",
  );
  for (let round = 0; round < 3; round++) {
    const name = `race-${round}`;
    await open(page, name);
    await page.evaluate(() =>
      (globalThis as unknown as { db: Db }).db.collections.notes.insert({
        id: "old",
        text: "before",
      }),
    );
    const late = await context.newPage();
    await late.goto(PAGE);
    // The new tab opens and writes while the first deletes: either the delete is refused, or
    // the new tab gets a new database; its own write is never lost.
    const [deleted, written] = await Promise.all([
      page.evaluate(async () => {
        try {
          await (globalThis as unknown as { db: Db }).db.deleteDatabase();
          return "deleted";
        } catch (error) {
          return (error as { code?: string }).code ?? String(error);
        }
      }),
      (async () => {
        await open(late, name);
        return late.evaluate(async () => {
          const db = (globalThis as unknown as { db: Db }).db;
          await db.collections.notes.insert({ id: "new", text: "while deleting" });
          return (await db.collections.notes.find({ sort: [{ id: "asc" }] }).exec()).map(
            (r: { id: string }) => r.id,
          );
        });
      })(),
    ]);
    expect(["deleted", "databaseLocked"]).toContain(deleted);
    expect(written).toContain("new");
    // Still there a moment later, after the delete has finished either way.
    await page.waitForTimeout(500);
    const later = await late.evaluate(async () =>
      (globalThis as unknown as { db: Db }).db.collections.notes.get("new"),
    );
    expect(later?.id).toBe("new");
    if (deleted === "deleted") expect(written).toEqual(["new"]);
    else await page.evaluate(() => (globalThis as unknown as { db: Db }).db.close());
    await late.evaluate(() => (globalThis as unknown as { db: Db }).db.deleteDatabase());
    await late.close();
  }
});
