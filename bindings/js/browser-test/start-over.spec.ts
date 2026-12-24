/**
 * Starting over in browsers (`spec/sync.md` section 7.11): two tabs on one database, whose person
 * agrees in both, start over once. With `CAIRNDB_START_OVER_TRANSACTIONS`, also a measurement: the
 * time for a database of that many transactions.
 */
import { expect, type Page, test } from "@playwright/test";
import { hasOpfs, PACKAGE, PAGE, SYNC } from "./page.ts";
import { NO_RELAY, relayMissing, startRelay } from "./relay.ts";

// biome-ignore lint/suspicious/noExplicitAny: the package in the page, typed loosely in tests
type Any = any;

/** Opens the database in a page and keeps it as `window.db`. */
async function open(page: Page, relay: string): Promise<void> {
  await page.goto(PAGE);
  await page.evaluate(
    async ({ PACKAGE, SYNC, relay }) => {
      const { createDatabase } = await import(PACKAGE);
      const { sync } = await import(SYNC);
      const g = globalThis as Any;
      g.db = await createDatabase({
        name: "start-over",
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
    { PACKAGE, SYNC, relay },
  );
}

test("two tabs start over once, and both go on with the new database", async ({
  context,
  baseURL,
  browserName,
}) => {
  test.skip(relayMissing(), NO_RELAY);
  const tabs = [await context.newPage(), await context.newPage()];
  const [first, second] = tabs as [Page, Page];
  await first.goto(PAGE);
  test.skip(!(await hasOpfs(first)), `${browserName} here has no OPFS sync access handles`);
  const relay = await startRelay(new URL(baseURL ?? "").origin);
  try {
    await open(first, relay.origin);
    await open(second, relay.origin);
    const before: string = await first.evaluate(async () => {
      const { db } = globalThis as Any;
      await db.collections.notes.insert({ id: "1", text: "kept" });
      await db.sync.create();
      return db.sync.syncId();
    });
    for (const tab of tabs) {
      await tab.evaluate(async () => {
        const g = globalThis as Any;
        g.steps = [];
        g.db.on("startOverProgress", (step: Any) => g.steps.push(step));
        g.preview = await g.db.sync.previewStartOver();
      });
    }
    const made = await Promise.all(
      tabs.map((tab) =>
        tab.evaluate(async () => {
          const { db, preview } = globalThis as Any;
          try {
            return (await db.sync.startOver(preview.token)).recoveryWords.split(" ").length;
          } catch (error) {
            return (error as { code?: string }).code;
          }
        }),
      ),
    );
    expect(made.sort()).toEqual([24, "invalidValue"]);
    const after = await Promise.all(
      tabs.map((tab) =>
        tab.evaluate(async () => {
          const { db, steps } = globalThis as Any;
          const text = (await db.collections.notes.get("1")).text;
          return { syncId: await db.sync.syncId(), text, last: steps.at(-1) };
        }),
      ),
    );
    expect(after[0]).toEqual(after[1]);
    expect(after[0]?.syncId).not.toBe(before);
    expect(after[0]?.text).toBe("kept");
    expect(after[0]?.last).toEqual({ done: 1, total: 1 });
    await expect
      .poll(() =>
        second.evaluate(async () => {
          const status = await (globalThis as Any).db.sync.status();
          return [status.state, status.pendingUp, status.devices.length];
        }),
      )
      .toEqual(["upToDate", 0, 1]);
  } finally {
    await relay.stop();
  }
});

const transactions = Number(process.env.CAIRNDB_START_OVER_TRANSACTIONS ?? 0);

test("measurement: a large database starts over", async ({ page, browserName }) => {
  test.skip(transactions === 0, "a measurement: set CAIRNDB_START_OVER_TRANSACTIONS");
  test.setTimeout(3_600_000);
  page.on("console", (message) => console.log(new Date().toISOString(), message.text()));
  await page.goto(PAGE);
  test.skip(!(await hasOpfs(page)), `${browserName} here has no OPFS sync access handles`);
  const result = await page.evaluate(
    async ({ PACKAGE, SYNC, transactions }) => {
      const { createDatabase } = await import(PACKAGE);
      const { sync } = await import(SYNC);
      const options = {
        name: "large",
        collections: {
          notes: {
            schema: {
              primaryKey: "id",
              fields: { id: { type: "string" }, text: { type: "string" } },
            },
          },
        },
        encryption: false,
      };
      const written = await createDatabase({ ...options, durability: "normal" });
      const { notes } = written.collections;
      for (let from = 0; from < transactions; from += 500) {
        const part = Array.from({ length: Math.min(500, transactions - from) }, (_, i) => from + i);
        await Promise.all(
          part.map((n) =>
            n < 20_000
              ? notes.insert({ id: `r${n}`, text: `text ${n}` })
              : notes.update(`r${n % 20_000}`, { text: `text ${n}` }),
          ),
        );
      }
      await written.close();
      const db = await createDatabase({
        ...options,
        sync: sync({ relay: "http://127.0.0.1:9", start: false }),
      });
      await db.sync.create();
      await db.sync.stop();
      let last: Any;
      db.on("startOverProgress", (step: Any) => {
        last = step;
      });
      console.log("written");
      const start = performance.now();
      const { token } = await db.sync.previewStartOver();
      const shown = performance.now();
      await db.sync.startOver(token);
      const end = performance.now();
      const seconds = (ms: number) => Math.round(ms / 100) / 10;
      return {
        preview: seconds(shown - start),
        startOver: seconds(end - shown),
        last,
      };
    },
    { PACKAGE, SYNC, transactions },
  );
  console.log(JSON.stringify({ transactions, ...result }));
  expect(result.last).toEqual({ done: transactions, total: transactions });
});
