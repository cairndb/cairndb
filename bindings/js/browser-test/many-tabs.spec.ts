/**
 * Many tabs at once: five tabs write to one database together while tabs close at random, the
 * leading one among them, and new tabs open. Every write a tab was told is stored is there, none
 * is stored twice, and no tab's live query gives the same result twice or adds a record it had.
 * Needs OPFS, so it is skipped where the browser lacks it (WebKit on Windows).
 */
import { expect, type Page, test } from "@playwright/test";
import { hasOpfs, PACKAGE, PAGE, TESTING } from "./page.ts";

// biome-ignore lint/suspicious/noExplicitAny: the page's database, typed loosely in tests
type Db = any;

/** What a tab's write loop and live query have seen so far. */
interface Seen {
  /** Counter additions the database answered as stored. */
  added: number;
  /** Records inserted and answered as stored. */
  inserted: string[];
  /** Errors the writes failed with; the loop stops at the first. */
  errors: string[];
  /** Each live update: the records' keys, and the keys its changes add. */
  updates: { records: string[]; added: string[] }[];
}

/** Waits `ms` milliseconds in the test, whichever tabs are open. */
function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

/** The name of the database every tab opens. */
const NAME = "many-tabs";

/** splitmix-like seeded choices, so that a failing run can be repeated. */
function seeded(seed: number): (n: number) => number {
  let state = seed >>> 0;
  return (n) => {
    state = (state + 0x9e3779b9) >>> 0;
    let z = state;
    z = Math.imul(z ^ (z >>> 16), 0x85ebca6b) >>> 0;
    z = Math.imul(z ^ (z >>> 13), 0xc2b2ae35) >>> 0;
    return ((z ^ (z >>> 16)) >>> 0) % n;
  };
}

/**
 * Opens the database in `page` as tab `tab`, adds its counter record, starts its live query on
 * the inserted records and its write loop: counter additions and inserts, one at a time.
 */
async function startTab(page: Page, tab: number): Promise<void> {
  await page.goto(PAGE);
  await page.evaluate(
    async ([PACKAGE, NAME, tab]) => {
      const { createDatabase } = await import(PACKAGE);
      const db = await createDatabase({
        name: NAME,
        collections: {
          notes: {
            schema: {
              primaryKey: "id",
              fields: { id: { type: "string" }, n: { type: "counter" } },
            },
          },
        },
      });
      const state = globalThis as unknown as {
        db: Db;
        seen: Seen;
        stop: boolean;
        loop: Promise<void>;
      };
      state.db = db;
      const seen: Seen = { added: 0, inserted: [], errors: [], updates: [] };
      state.seen = seen;
      state.stop = false;
      await db.collections.notes.insert({ id: `c${tab}` });
      db.collections.notes
        .find({ where: { id: { $startsWith: "t" } }, sort: [{ id: "asc" }] })
        .subscribe((r: { id: string }[], changes: { type: string; record?: { id: string } }[]) =>
          seen.updates.push({
            records: r.map((x) => x.id),
            added: changes.flatMap((c) => (c.type === "added" && c.record ? [c.record.id] : [])),
          }),
        );
      state.loop = (async () => {
        for (let i = 0; !state.stop; i++) {
          try {
            if (i % 2 === 0) {
              await db.collections.notes.add(`c${tab}`, "n", 1);
              seen.added++;
            } else {
              const id = `t${tab}-${String(i).padStart(5, "0")}`;
              await db.collections.notes.insert({ id });
              seen.inserted.push(id);
            }
          } catch (error) {
            seen.errors.push(String((error as { code?: string }).code ?? error));
            return;
          }
        }
      })();
    },
    [PACKAGE, NAME, tab] as const,
  );
}

async function seenIn(page: Page): Promise<Seen> {
  return page.evaluate(() => structuredClone((globalThis as unknown as { seen: Seen }).seen));
}

test("five tabs write at once while tabs close, the leading one first", async ({
  context,
  page,
  browserName,
}) => {
  await page.goto(PAGE);
  test.skip(
    browserName === "webkit" && !(await hasOpfs(page)),
    "no OPFS sync access handles in this WebKit",
  );
  const pick = seeded(Number(process.env.CAIRNDB_TABS_SEED ?? 7));
  // The tabs open in order, so tab 0 leads first.
  const open = new Map<number, Page>([[0, page]]);
  for (let tab = 1; tab < 5; tab++) open.set(tab, await context.newPage());
  for (const [tab, tabPage] of open) await startTab(tabPage, tab);
  /** What each closed tab had been told was stored, read just before it closed. */
  const closed = new Map<number, Seen>();
  let next = 5;
  for (let round = 0; round < 6; round++) {
    await sleep(300 + pick(500));
    // The leader goes first; after that, any tab, which may be the one leading now.
    const tabs = [...open.keys()];
    const victim = round === 0 ? 0 : (tabs[pick(tabs.length)] as number);
    const victimPage = open.get(victim) as Page;
    closed.set(victim, await seenIn(victimPage));
    open.delete(victim);
    await victimPage.close({ runBeforeUnload: false });
    // A new tab takes its place, so five keep writing.
    const fresh = await context.newPage();
    open.set(next, fresh);
    await startTab(fresh, next);
    next++;
  }
  await sleep(500);

  // Stop the writes of the open tabs and let each finish the one it has in flight.
  const survivors = [...open.entries()];
  const hung: string[] = [];
  for (const [tab, tabPage] of survivors) {
    const finished = await tabPage.evaluate(async () => {
      const state = globalThis as unknown as { stop: boolean; loop: Promise<void>; db: Db };
      state.stop = true;
      const done = await Promise.race([
        state.loop.then(() => true),
        new Promise<boolean>((resolve) => setTimeout(() => resolve(false), 20_000)),
      ]);
      if (done) return "done";
      const count = await Promise.race([
        state.db.collections.notes
          .count()
          .exec()
          .then((n: number) => `count ${n}`),
        new Promise<string>((resolve) => setTimeout(() => resolve("no answer"), 5_000)),
      ]);
      return `hung; a new read: ${count}`;
    });
    if (finished !== "done") hung.push(`tab ${tab}: ${finished}`);
  }
  expect(hung, "writes that never settled").toEqual([]);
  const [, reader] = survivors[0] as [number, Page];
  const stored = await reader.evaluate(async (TESTING) => {
    const { checkDerivedTables } = await import(TESTING);
    const db = (globalThis as unknown as { db: Db }).db;
    await checkDerivedTables(db);
    const records: { id: string; n: bigint }[] = await db.collections.notes
      .find({ sort: [{ id: "asc" }] })
      .exec();
    return records.map((r) => ({ id: r.id, n: Number(r.n) }));
  }, TESTING);
  const ids = new Set(stored.map((r) => r.id));
  const counter = (tab: number) => stored.find((r) => r.id === `c${tab}`)?.n;

  // A tab that closed: what it was told was stored is there.
  for (const [tab, seen] of closed) {
    expect(counter(tab), `tab ${tab}'s additions`).toBeGreaterThanOrEqual(seen.added);
    for (const id of seen.inserted) expect(ids.has(id), `tab ${tab}'s ${id}`).toBe(true);
  }
  // An open tab: every write was answered, and each is stored exactly once.
  for (const [tab, tabPage] of survivors) {
    const seen = await seenIn(tabPage);
    expect(seen.errors, `tab ${tab}'s errors`).toEqual([]);
    expect(counter(tab), `tab ${tab}'s additions`).toBe(seen.added);
    const own = stored.map((r) => r.id).filter((id) => id.startsWith(`t${tab}-`));
    expect(own, `tab ${tab}'s inserts`).toEqual(seen.inserted);
    // No live update repeats the one before it or adds a record it had, and the last one shows
    // every inserted record.
    const inserted = stored.map((r) => r.id).filter((id) => id.startsWith("t"));
    await expect
      .poll(async () => (await seenIn(tabPage)).updates.at(-1)?.records, { timeout: 10_000 })
      .toEqual(inserted);
    const { updates } = await seenIn(tabPage);
    for (let i = 1; i < updates.length; i++) {
      const before = new Set((updates[i - 1] as Seen["updates"][number]).records);
      const update = updates[i] as Seen["updates"][number];
      expect(update.records, `tab ${tab}'s update ${i} repeats the one before`).not.toEqual([
        ...before,
      ]);
      for (const id of update.added) {
        expect(before.has(id), `tab ${tab}'s update ${i} adds ${id} again`).toBe(false);
      }
    }
  }
  for (const [, tabPage] of survivors.slice(1)) {
    await tabPage.evaluate(() => (globalThis as unknown as { db: Db }).db.close());
  }
  // A browser may keep the locks of a Worker it ended before it had closed for over 10 seconds.
  await reader.evaluate(() =>
    (globalThis as unknown as { db: Db }).db.deleteDatabase({ wait: 60_000 }),
  );
});

test("a tab that closes right after a request leaves nothing running in the leader", async ({
  context,
  page,
  browserName,
}) => {
  await page.goto(PAGE);
  test.skip(
    browserName === "webkit" && !(await hasOpfs(page)),
    "no OPFS sync access handles in this WebKit",
  );
  const name = "closing-tab";
  const follower = await context.newPage();
  for (const tabPage of [page, follower]) {
    await tabPage.goto(PAGE);
    await tabPage.evaluate(
      async ([PACKAGE, name]) => {
        const { createDatabase } = await import(PACKAGE);
        (globalThis as unknown as { db: Db }).db = await createDatabase({
          name,
          collections: {
            notes: { schema: { primaryKey: "id", fields: { id: { type: "string" } } } },
          },
        });
      },
      [PACKAGE, name] as const,
    );
  }
  // The leading tab listens on the tabs' channel, as a tab's Worker does.
  await page.evaluate((name) => {
    const heard: { type: string; from?: string; to?: string }[] = [];
    (globalThis as unknown as { heard: typeof heard }).heard = heard;
    new BroadcastChannel(`cairndb:${name}`).onmessage = (event) => heard.push(event.data);
  }, name);
  // The follower starts live queries and closes at once: its subscribes and its goodbye reach
  // the leader one after the other.
  await follower.evaluate(async () => {
    const db = (globalThis as unknown as { db: Db }).db;
    for (let i = 0; i < 20; i++) db.collections.notes.find().subscribe(() => {});
    await db.close();
  });
  // The leader may still answer the subscribe; what counts is what later writes cause.
  await sleep(300);
  const mark = await page.evaluate(
    () => (globalThis as unknown as { heard: unknown[] }).heard.length,
  );
  await page.evaluate(async () => {
    const db = (globalThis as unknown as { db: Db }).db;
    for (let i = 0; i < 5; i++) await db.collections.notes.insert({ id: `n${i}` });
  });
  await sleep(500);
  const heard = await page.evaluate(
    () =>
      (globalThis as unknown as { heard: { type: string; from?: string; to?: string }[] }).heard,
  );
  const gone = heard.find((m) => m.type === "closed")?.from;
  expect(gone, "the follower said goodbye").toBeDefined();
  const after = heard.slice(mark);
  // No live update goes to the closed tab: its live query is not running.
  expect(after.filter((m) => m.type === "event" && m.to === gone)).toEqual([]);
  await follower.close();
  await page.evaluate(() => (globalThis as unknown as { db: Db }).db.deleteDatabase());
});
