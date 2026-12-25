/**
 * The option `admissionToken` in browsers: the app's function runs in the page, sync in a Worker.
 * Of two tabs on one database, either may answer. Needs OPFS and the relay program (`relay.ts`).
 */
import { expect, type Page, test } from "@playwright/test";
import { ADMISSION_KEY, admissionToken } from "../test/admission-token.ts";
import { hasOpfs, PACKAGE, PAGE, SYNC } from "./page.ts";
import { NO_RELAY, relayMissing, startRelay } from "./relay.ts";

// biome-ignore lint/suspicious/noExplicitAny: the package in the page, typed loosely in tests
type Any = any;

/** Opens the database in `page` as `globalThis.db`; its function asks `serve` for the token. */
async function open(
  page: Page,
  relay: string,
  serve: (syncId: string) => number[] | undefined,
): Promise<void> {
  await page.exposeFunction("serve", serve);
  await page.goto(PAGE);
  await page.evaluate(
    async ({ PACKAGE, SYNC, relay }) => {
      const { createDatabase } = await import(PACKAGE);
      const { sync } = await import(SYNC);
      (globalThis as Any).db = await createDatabase({
        name: "admitted",
        collections: {
          notes: { schema: { primaryKey: "id", fields: { id: { type: "string" } } } },
        },
        encryption: false,
        onListenerError: () => {},
        sync: sync({
          relay,
          admissionToken: async (syncId: string) => {
            const token = await (globalThis as Any).serve(syncId);
            if (!token) throw new Error("signed out");
            return new Uint8Array(token);
          },
        }),
      });
    },
    { PACKAGE, SYNC, relay },
  );
}

test("a tab gives the relay's admission token, though another tab has none", async ({
  context,
  page,
  baseURL,
}) => {
  test.skip(relayMissing(), NO_RELAY);
  await page.goto(PAGE);
  test.skip(!(await hasOpfs(page)), "no OPFS sync access handles");
  const relay = await startRelay(new URL(baseURL ?? "").origin, {
    CAIRNDB_RELAY_ADMISSION: "token",
    CAIRNDB_RELAY_ADMISSION_KEYS: ADMISSION_KEY.toString("hex"),
  });
  try {
    const asked: string[] = [];
    // The tab that holds the database is signed out.
    await open(page, relay.origin, (syncId) => {
      asked.push(syncId);
      return undefined;
    });
    const second = await context.newPage();
    await open(second, relay.origin, (syncId) => {
      asked.push(syncId);
      return [...admissionToken(syncId)];
    });
    await page.evaluate(() => (globalThis as Any).db.sync.create());
    const status = () =>
      second.evaluate(async () => (await (globalThis as Any).db.sync.status()).state);
    await expect.poll(status, { timeout: 30_000 }).toBe("upToDate");
    const syncId = await page.evaluate(() => (globalThis as Any).db.sync.syncId());
    expect(asked).toEqual([syncId, syncId]);
    await page.close();
    await second.evaluate(() => (globalThis as Any).db.deleteDatabase());
  } finally {
    await relay.stop();
  }
});
