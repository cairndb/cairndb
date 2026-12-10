/**
 * Closing a database in a browser page while one of its calls still waits in the Worker: the
 * call fails with `DatabaseClosedError`. Needs OPFS (two tabs share the database).
 */
import { expect, type Page, test } from "@playwright/test";
import { hasOpfs, PACKAGE, PAGE } from "./page.ts";

// biome-ignore lint/suspicious/noExplicitAny: the package in the page, typed loosely in tests
type Any = any;

const MIGRATIONS = "/bindings/js/browser-test/migrations.js";

/** Version 1 of the `people` collection. */
const V1 = {
  version: 1,
  collections: {
    people: { primaryKey: "id", fields: { id: { type: "string" }, name: { type: "string" } } },
  },
};

/** Version 2: `first` copied from `name` by `slow`, which keeps the Worker busy. */
const V2 = {
  version: 2,
  collections: {
    people: {
      primaryKey: "id",
      fields: { id: { type: "string" }, first: { type: "string" } },
      migrate: [
        {
          from: ["name"],
          to: ["first"],
          run: "slow",
          examples: [{ input: { name: "Ada" }, output: { first: "Ada" } }],
        },
      ],
    },
  },
};

/** Opens the database `closing` at version 1 in a page, as `window.db`. */
async function open(page: Page): Promise<void> {
  await page.goto(PAGE);
  await page.evaluate(
    async ({ PACKAGE, MIGRATIONS, V1 }) => {
      const { createDatabase } = await import(PACKAGE);
      const db = await createDatabase({ name: "closing", schemas: [V1], migrations: MIGRATIONS });
      (globalThis as Any).db = db;
    },
    { PACKAGE, MIGRATIONS, V1 },
  );
}

test("a call waiting in the Worker when the database closes fails with DatabaseClosedError", async ({
  context,
  page,
  browserName,
}) => {
  await page.goto(PAGE);
  test.skip(
    browserName === "webkit" && !(await hasOpfs(page)),
    "no OPFS sync access handles in this WebKit",
  );
  const leader = page;
  const follower = await context.newPage();
  await open(leader);
  await open(follower);
  await leader.evaluate(async () => {
    await (globalThis as Any).db.collection("people").upsert({ id: "ada", name: "Ada Lovelace" });
  });
  // The leading tab moves to version 2; its Worker is busy with `slow` for some seconds.
  await leader.evaluate((V2) => {
    (globalThis as Any).moved = (globalThis as Any).db.addSchemaVersion(V2);
  }, V2);
  const failed = await follower.evaluate(async () => {
    const db = (globalThis as Any).db;
    await new Promise((resolve) => setTimeout(resolve, 300));
    // Forwarded to the busy leader: no answer yet when the database closes.
    const waiting = db.collection("people").get("ada");
    await new Promise((resolve) => setTimeout(resolve, 200));
    await db.close();
    return waiting.then(
      () => "answered",
      (error: Any) => `${error.name} ${error.code}`,
    );
  });
  expect(failed).toBe("DatabaseClosedError databaseClosed");
  await leader.evaluate(async () => {
    await (globalThis as Any).moved;
    await (globalThis as Any).db.close();
  });
});
