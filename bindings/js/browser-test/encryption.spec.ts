/**
 * Encryption at rest in browsers (`spec/encryption.md` sections 5 and 11): each way to unlock,
 * a wrong key, no readable content in OPFS, the copies, and a tab closed while it changes the
 * key. Needs OPFS: a database in memory is never encrypted.
 */
import { expect, type Page, test } from "@playwright/test";
import { hasOpfs, PACKAGE, PAGE } from "./page.ts";

// biome-ignore lint/suspicious/noExplicitAny: the package in the page, typed loosely in tests
type Any = any;

/** `cairndb/encryption` on the test server. */
const ENCRYPTION = "/bindings/js/dist/encryption-browser.js";

/** A title no byte in OPFS may show. */
const SECRET = "a title no disk byte may show";

async function opfsOrSkip(page: Page, browserName: string): Promise<void> {
  await page.goto(PAGE);
  test.skip(
    !(await hasOpfs(page)),
    `${browserName} here has no OPFS sync access handles; a database in memory is not encrypted`,
  );
}

/**
 * Defines in the page `unlock(way)`, which makes encryption options: `key`, `passphrase`,
 * `challenge` (a non-extractable WebCrypto HMAC key, as the web's platform key is), each with a
 * second, wrong, variant `wrong-<way>`; `write(name, way, title, count)`, `read(name, way)`,
 * and `opfsHolds(text)`, which says whether any file under OPFS holds `text`.
 */
async function setUp(page: Page): Promise<void> {
  await page.evaluate(
    async ({ PACKAGE, ENCRYPTION }) => {
      const cairndb = await import(PACKAGE);
      const enc = await import(ENCRYPTION);
      const hmac = (byte: number) =>
        crypto.subtle.importKey(
          "raw",
          new Uint8Array(32).fill(byte),
          { name: "HMAC", hash: "SHA-256" },
          false,
          ["sign"],
        );
      const keys = { right: await hmac(1), wrong: await hmac(2) };
      const options = (way: string, wrong: boolean): Any => {
        if (way === "key") return { key: new Uint8Array(32).fill(wrong ? 8 : 7) };
        if (way === "passphrase") return { passphrase: wrong ? "wrong horse" : "correct horse" };
        const key = wrong ? keys.wrong : keys.right;
        return {
          challenge: {
            id: "browser key",
            answer: async (challenge: Uint8Array<ArrayBuffer>) =>
              new Uint8Array(await crypto.subtle.sign("HMAC", key, challenge.slice())),
          },
        };
      };
      const collections = {
        notes: {
          schema: {
            primaryKey: "id",
            fields: { id: { type: "string" }, title: { type: "string" } },
          },
        },
      };
      const g = globalThis as Any;
      g.cairndb = cairndb;
      g.enc = enc;
      g.unlock = (way: string | undefined) =>
        way === undefined
          ? undefined
          : enc.encryption(options(way.replace("wrong-", ""), way.startsWith("wrong-")));
      g.open = (name: string, way: string | undefined) =>
        cairndb.createDatabase({
          name,
          collections,
          ...(way === undefined ? {} : { encryption: g.unlock(way) }),
        });
      g.write = async (name: string, way: string | undefined, title: string, count = 1) => {
        const db = await g.open(name, way);
        await db.collections.notes.bulkUpsert(
          Array.from({ length: count }, (_, i) => ({ id: `n${i}`, title })),
        );
        await db.close();
      };
      g.read = async (name: string, way: string | undefined) => {
        let db: Any;
        try {
          db = await g.open(name, way);
          return { title: (await db.collections.notes.get("n0"))?.title };
        } catch (error) {
          return { error: (error as Any).name };
        } finally {
          await db?.close();
        }
      };
      g.failure = async (name: string, way: string | undefined) => {
        try {
          const db = await g.open(name, way);
          await db.close();
          return "opened";
        } catch (error) {
          return (error as Any).name;
        }
      };
      g.opfsHolds = async (text: string) => {
        const needle = new TextEncoder().encode(text);
        const holds = (bytes: Uint8Array) => {
          outer: for (let i = 0; i + needle.length <= bytes.length; i++) {
            for (let j = 0; j < needle.length; j++) if (bytes[i + j] !== needle[j]) continue outer;
            return true;
          }
          return false;
        };
        const walk = async (dir: Any): Promise<boolean> => {
          for await (const entry of dir.values()) {
            if (entry.kind === "directory") {
              if (await walk(entry)) return true;
            } else if (holds(new Uint8Array(await (await entry.getFile()).arrayBuffer()))) {
              return true;
            }
          }
          return false;
        };
        return walk(await navigator.storage.getDirectory());
      };
    },
    { PACKAGE, ENCRYPTION },
  );
}

for (const way of ["key", "passphrase", "challenge"]) {
  test(`encryption with a ${way}: create, reopen, a wrong secret, nothing readable in OPFS`, async ({
    page,
    browserName,
  }) => {
    await opfsOrSkip(page, browserName);
    await setUp(page);
    const result = await page.evaluate(
      async ({ way, SECRET }) => {
        const g = globalThis as Any;
        await g.write("secret", way, SECRET);
        return {
          again: await g.read("secret", way),
          wrong: await g.failure("secret", `wrong-${way}`),
          plain: await g.failure("secret", undefined),
          inOpfs: await g.opfsHolds(SECRET),
        };
      },
      { way, SECRET },
    );
    expect(result).toEqual({
      again: { title: SECRET },
      wrong: "WrongKeyError",
      plain: "InvalidValueError",
      inOpfs: false,
    });
  });
}

test("options not made by `encryption` are refused, naming the import", async ({ page }) => {
  await page.goto(PAGE);
  const message = await page.evaluate(async (PACKAGE) => {
    const { createDatabase } = await import(PACKAGE);
    try {
      await createDatabase({ name: "plain", encryption: { passphrase: "x" } });
      return "opened";
    } catch (error) {
      return `${(error as Any).name}: ${(error as Any).message}`;
    }
  }, PACKAGE);
  expect(message).toContain("InvalidValueError");
  expect(message).toContain("cairndb/encryption");
});

test("copies turn encryption on, change the key and turn it off", async ({ page, browserName }) => {
  await opfsOrSkip(page, browserName);
  await setUp(page);
  const result = await page.evaluate(async (SECRET) => {
    const g = globalThis as Any;
    const where = { name: "copied" };
    await g.write("copied", undefined, SECRET);
    const plainInOpfs = await g.opfsHolds(SECRET);
    await g.enc.encryptDatabase(where, g.unlock("key"));
    const encrypted = { read: await g.read("copied", "key"), inOpfs: await g.opfsHolds(SECRET) };
    await g.enc.changeEncryptionKey(where, g.unlock("key"), g.unlock("challenge"));
    const changed = {
      old: await g.failure("copied", "key"),
      read: await g.read("copied", "challenge"),
    };
    await g.enc.decryptDatabase(where, g.unlock("challenge"));
    return { plainInOpfs, encrypted, changed, plain: await g.read("copied", undefined) };
  }, SECRET);
  expect(result).toEqual({
    plainInOpfs: true,
    encrypted: { read: { title: SECRET }, inOpfs: false },
    changed: { old: "WrongKeyError", read: { title: SECRET } },
    plain: { title: SECRET },
  });
});

test("a tab closed while it changes the key leaves the database under the old key or the new", async ({
  context,
  page,
  browserName,
}) => {
  await opfsOrSkip(page, browserName);
  await setUp(page);
  await page.evaluate(async (SECRET) => {
    await (globalThis as Any).write("changing", "key", SECRET, 3000);
  }, SECRET);
  await page.close();
  // Each round starts a change of key and closes its tab after a while, early or late in the
  // copy; the next tab finds the database whole under one of the two keys.
  let current = "key";
  const outcomes: string[] = [];
  for (const delay of [0, 150, 350, 450, 550, 650, 800]) {
    const next = current === "key" ? "passphrase" : "key";
    const changing = await context.newPage();
    await changing.goto(PAGE);
    await setUp(changing);
    // The tab may close before this call returns, which rejects it: that is the point of the test.
    void changing
      .evaluate(
        ({ current, next }) => {
          const g = globalThis as Any;
          g.enc
            .changeEncryptionKey({ name: "changing" }, g.unlock(current), g.unlock(next))
            .catch(() => {});
        },
        { current, next },
      )
      .catch(() => {});
    await changing.waitForTimeout(delay);
    await changing.close();

    const reader = await context.newPage();
    await reader.goto(PAGE);
    await setUp(reader);
    const result = await reader.evaluate(
      async ({ current, next }) => {
        const g = globalThis as Any;
        // The closed tab's Worker may hold the files for a moment.
        for (let attempt = 0; attempt < 30; attempt++) {
          for (const way of [current, next]) {
            const read = await g.read("changing", way);
            if (read.title !== undefined) return { way, title: read.title };
          }
          await new Promise((resolve) => setTimeout(resolve, 500));
        }
        return { way: "none" };
      },
      { current, next },
    );
    await reader.close();
    expect([current, next]).toContain(result.way);
    expect(result.title).toBe(SECRET);
    outcomes.push(`${delay} ms: ${result.way === current ? "old key" : "new key"}`);
    current = result.way as string;
  }
  test.info().annotations.push({ type: "outcomes", description: outcomes.join(", ") });
});

/**
 * Defines in the page `counted(byte)`, a challenge key (a non-extractable HMAC key made from
 * `byte`) whose `asked` counts its answers, and `both(key)`, the options with a key and then that
 * challenge.
 */
async function setUpCounted(page: Page): Promise<void> {
  await page.evaluate(async () => {
    const g = globalThis as Any;
    g.counted = async (byte: number) => {
      const key = await crypto.subtle.importKey(
        "raw",
        new Uint8Array(32).fill(byte),
        { name: "HMAC", hash: "SHA-256" },
        false,
        ["sign"],
      );
      const counted = {
        id: "browser key",
        asked: 0,
        answer: async (challenge: Uint8Array<ArrayBuffer>) => {
          counted.asked++;
          return new Uint8Array(await crypto.subtle.sign("HMAC", key, challenge.slice()));
        },
      };
      return counted;
    };
  });
}

test("a tab that does not hold the database checks its own encryption", async ({
  context,
  page,
  browserName,
}) => {
  await opfsOrSkip(page, browserName);
  await setUp(page);
  await page.evaluate(async (SECRET) => {
    const g = globalThis as Any;
    await g.write("shared", "key", SECRET);
    g.held = await g.open("shared", "key");
  }, SECRET);
  const second = await context.newPage();
  await second.goto(PAGE);
  await setUp(second);
  const result = await second.evaluate(async () => {
    const g = globalThis as Any;
    return {
      wrong: await g.failure("shared", "wrong-key"),
      plain: await g.failure("shared", undefined),
      passphrase: await g.failure("shared", "passphrase"),
      right: await g.read("shared", "key"),
    };
  });
  expect(result).toEqual({
    wrong: "WrongKeyError",
    plain: "InvalidValueError",
    passphrase: "WrongKeyError",
    right: { title: SECRET },
  });
  // A plain database refuses a tab that gives `encryption`.
  await page.evaluate(async (SECRET) => {
    const g = globalThis as Any;
    await g.write("plain", undefined, SECRET);
    g.plain = await g.open("plain", undefined);
  }, SECRET);
  expect(await second.evaluate(() => (globalThis as Any).failure("plain", "key"))).toBe(
    "InvalidValueError",
  );
  await page.evaluate(async () => {
    const g = globalThis as Any;
    await g.held.close();
    await g.plain.close();
  });
  await second.close();
});

test("a tab checks its encryption even before the holding tab has made the database", async ({
  context,
  page,
  browserName,
}) => {
  await opfsOrSkip(page, browserName);
  await setUp(page);
  // The holding tab gives no collections, so it does not make the database itself.
  await page.evaluate(async () => {
    const g = globalThis as Any;
    g.held = await g.cairndb.createDatabase({ name: "early", encryption: g.unlock("key") });
  });
  const second = await context.newPage();
  await second.goto(PAGE);
  await setUp(second);
  const result = await second.evaluate(async (SECRET) => {
    const g = globalThis as Any;
    const wrong = await g.failure("early", "wrong-key");
    const plain = await g.failure("early", undefined);
    const db = await g.open("early", "key");
    await db.collections.notes.upsert({ id: "n0", title: SECRET });
    await db.close();
    return { wrong, plain, right: await g.read("early", "key") };
  }, SECRET);
  expect(result).toEqual({
    wrong: "WrongKeyError",
    plain: "InvalidValueError",
    right: { title: SECRET },
  });
  await page.evaluate(() => (globalThis as Any).held.close());
  await second.close();
});

test("a tab that takes over opens with what its check unlocked, asking nothing again", async ({
  context,
  page,
  browserName,
}) => {
  await opfsOrSkip(page, browserName);
  await setUp(page);
  await setUpCounted(page);
  await page.evaluate(async (SECRET) => {
    const g = globalThis as Any;
    const challenge = await g.counted(1);
    const unlock = g.enc.encryption({ challenge });
    const db = await g.cairndb.createDatabase({
      name: "handed",
      encryption: unlock,
      collections: {
        notes: {
          schema: {
            primaryKey: "id",
            fields: { id: { type: "string" }, title: { type: "string" } },
          },
        },
      },
    });
    await db.collections.notes.upsert({ id: "n0", title: SECRET });
    g.held = db;
  }, SECRET);
  const second = await context.newPage();
  await second.goto(PAGE);
  await setUp(second);
  await setUpCounted(second);
  await second.evaluate(async () => {
    const g = globalThis as Any;
    // Seen in the background first: the challenge waits until the page is shown.
    let hidden = true;
    Object.defineProperty(document, "visibilityState", {
      configurable: true,
      get: () => (hidden ? "hidden" : "visible"),
    });
    g.challenge = await g.counted(1);
    g.opening = g.cairndb.createDatabase({
      name: "handed",
      encryption: g.enc.encryption({ key: new Uint8Array(32).fill(9), challenge: g.challenge }),
      collections: {
        notes: {
          schema: {
            primaryKey: "id",
            fields: { id: { type: "string" }, title: { type: "string" } },
          },
        },
      },
    });
    await new Promise((resolve) => setTimeout(resolve, 1000));
    g.askedWhileHidden = g.challenge.asked;
    hidden = false;
    document.dispatchEvent(new Event("visibilitychange"));
    g.db = await g.opening;
  });
  await page.evaluate(() => (globalThis as Any).held.close());
  const after = await second.evaluate(async () => {
    const g = globalThis as Any;
    // The first tab closed: this one takes over, with no new prompt.
    const title = (await g.db.collections.notes.get("n0"))?.title;
    await g.db.close();
    return { askedWhileHidden: g.askedWhileHidden, asked: g.challenge.asked, title };
  });
  expect(after).toEqual({ askedWhileHidden: 0, asked: 1, title: SECRET });
});

test("a challenge that shows no prompt may be answered in a tab in the background", async ({
  page,
  browserName,
}) => {
  await opfsOrSkip(page, browserName);
  await setUp(page);
  await setUpCounted(page);
  const asked = await page.evaluate(async () => {
    const g = globalThis as Any;
    Object.defineProperty(document, "visibilityState", { configurable: true, get: () => "hidden" });
    const challenge = await g.counted(1);
    const db = await g.cairndb.createDatabase({
      name: "hidden",
      encryption: g.enc.encryption({ challenge: { ...challenge, answerWhenHidden: true } }),
    });
    await db.close();
    return challenge.asked;
  });
  expect(asked).toBe(1);
});

test("a closed encrypted database is deleted by its name", async ({ page, browserName }) => {
  await opfsOrSkip(page, browserName);
  await setUp(page);
  const result = await page.evaluate(async (SECRET) => {
    const g = globalThis as Any;
    await g.write("gone", "passphrase", SECRET);
    await g.cairndb.deleteDatabase({ name: "gone" });
    return { inOpfs: await g.opfsHolds(SECRET), reopened: await g.read("gone", "key") };
  }, SECRET);
  // Made again, empty, with the new key.
  expect(result).toEqual({ inOpfs: false, reopened: {} });
});

test("an open that timed out while the tab was hidden shows no prompt once it is shown", async ({
  page,
  browserName,
}) => {
  await opfsOrSkip(page, browserName);
  await setUp(page);
  await setUpCounted(page);
  const result = await page.evaluate(async () => {
    const g = globalThis as Any;
    let state = "hidden";
    Object.defineProperty(document, "visibilityState", { configurable: true, get: () => state });
    const challenge = await g.counted(1);
    let error = "";
    try {
      await g.cairndb.createDatabase({
        name: "late-prompt",
        timeout: 1_000,
        encryption: g.enc.encryption({ challenge }),
      });
    } catch (thrown) {
      error = (thrown as { code: string }).code;
    }
    // Shown after the open timed out: the challenge is not asked.
    state = "visible";
    document.dispatchEvent(new Event("visibilitychange"));
    await new Promise((resolve) => setTimeout(resolve, 500));
    return { error, asked: challenge.asked };
  });
  expect(result).toEqual({ error: "databaseLocked", asked: 0 });
});
