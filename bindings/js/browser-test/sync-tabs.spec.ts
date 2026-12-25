/**
 * Sync in several tabs on one database: what the app chose by `stop`, `start` and `setAppToken`
 * in any tab holds when the tab that holds the database closes and another takes over, also in a
 * tab that opened after the choice. Needs OPFS and the relay program (`relay.ts`).
 */
import { expect, type Page, test } from "@playwright/test";
import { ATTACHMENTS, hasOpfs, PACKAGE, PAGE, SYNC } from "./page.ts";
import { NO_RELAY, relayMissing, startRelay } from "./relay.ts";

// biome-ignore lint/suspicious/noExplicitAny: the package in the page, typed loosely in tests
type Any = any;

/** Opens the database in `page` as `globalThis.db`, with these options of `sync`. */
async function open(page: Page, options: { relay: string; appToken: string }): Promise<void> {
  await page.goto(PAGE);
  await page.evaluate(
    async ({ PACKAGE, SYNC, ATTACHMENTS, options }) => {
      const { createDatabase } = await import(PACKAGE);
      const { sync } = await import(SYNC);
      const { attachments } = await import(ATTACHMENTS);
      (globalThis as Any).db = await createDatabase({
        name: "choices",
        collections: {
          notes: {
            schema: {
              primaryKey: "id",
              attachments: true,
              fields: { id: { type: "string" } },
            },
          },
        },
        attachments: attachments(),
        encryption: false,
        sync: sync({ ...options, batchWindow: 0 }),
      });
    },
    { PACKAGE, SYNC, ATTACHMENTS, options },
  );
}

const state = (page: Page): Promise<string> =>
  page.evaluate(async () => (await (globalThis as Any).db.sync.status()).state);

test("what the app chose about sync holds when other tabs take over", async ({
  context,
  page,
  baseURL,
}) => {
  test.skip(relayMissing(), NO_RELAY);
  await page.goto(PAGE);
  test.skip(!(await hasOpfs(page)), "no OPFS sync access handles");
  const relay = await startRelay(new URL(baseURL ?? "").origin);
  try {
    // The relay's answers do not depend on the token: the test reads it from the requests.
    const tokens: (string | undefined)[] = [];
    context.on("request", (request) => {
      if (request.method() === "PUT") tokens.push(request.headers()["cairndb-app-token"]);
    });
    const [second, third] = [await context.newPage(), await context.newPage()];
    await open(page, { relay: relay.origin, appToken: "first" });
    await open(second, { relay: relay.origin, appToken: "second" });
    await page.evaluate(() => (globalThis as Any).db.sync.create());
    await expect.poll(() => state(page)).toBe("upToDate");
    await second.evaluate(async () => {
      const { sync } = (globalThis as Any).db;
      await sync.setAppToken("fresh");
      await sync.stop();
    });
    // Opened after both choices: its own options change nothing.
    await open(third, { relay: relay.origin, appToken: "third" });
    await page.close();
    expect(await state(second)).toBe("off");
    await second.close();
    expect(await state(third)).toBe("off");
    await third.evaluate(async () => {
      const { db } = globalThis as Any;
      await db.sync.start();
      await db.collections.notes.insert({ id: "1" });
      await db.collections.notes.putAttachment("1", "file", new Blob(["content"]));
    });
    await expect.poll(() => tokens, { timeout: 30_000 }).toEqual(["fresh"]);
    // Every tab closed the database: the next open follows its own options.
    await third.evaluate(() => (globalThis as Any).db.close());
    await open(third, { relay: relay.origin, appToken: "third" });
    await expect.poll(() => state(third)).toBe("upToDate");
    await third.evaluate(() => (globalThis as Any).db.deleteDatabase());
  } finally {
    await relay.stop();
  }
});
