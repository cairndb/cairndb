/**
 * Attachments in browsers: files kept in OPFS across opens, put and read by a tab that does not
 * hold the database, in the page itself, and two browser contexts, two devices, moving a file
 * through the relay program on localhost.
 */
import { expect, type Page, test } from "@playwright/test";
import { ATTACHMENTS, hasOpfs, PACKAGE, PAGE, SYNC, storage, TESTING } from "./page.ts";
import { device, NO_RELAY, relayMissing, startRelay } from "./relay.ts";

// biome-ignore lint/suspicious/noExplicitAny: the package in the page, typed loosely in tests
type Any = any;

/**
 * Opens the database `shop` in `page` as `globalThis.db`, with sync through `relay` if given,
 * and defines `content(length)`, `hash(blob)` and `until(check)` there.
 */
async function open(
  page: Page,
  options: { storage: string; thread?: string; relay?: string },
): Promise<void> {
  await page.evaluate(
    async ({ PACKAGE, SYNC, ATTACHMENTS, options }) => {
      const { createDatabase } = await import(PACKAGE);
      const { sync } = await import(SYNC);
      const { attachments } = await import(ATTACHMENTS);
      const g = globalThis as Any;
      g.content = (length: number) =>
        Uint8Array.from({ length }, (_, i) => (i * 31 + (i >> 12)) & 0xff);
      g.hash = async (data: Blob | Uint8Array) => {
        const bytes = data instanceof Blob ? await data.arrayBuffer() : data;
        const digest = await crypto.subtle.digest("SHA-256", bytes as BufferSource);
        return Array.from(new Uint8Array(digest), (b) => b.toString(16).padStart(2, "0")).join("");
      };
      g.until = async (check: () => Promise<boolean>) => {
        const end = Date.now() + 60_000;
        while (!(await check())) {
          if (Date.now() > end) throw new Error("timed out");
          await new Promise((resolve) => setTimeout(resolve, 100));
        }
      };
      const { relay, ...rest } = options;
      g.db = await createDatabase({
        name: "shop",
        ...rest,
        collections: {
          products: {
            schema: {
              primaryKey: "id",
              attachments: true,
              fields: { id: { type: "string" }, name: { type: "string" } },
            },
          },
        },
        attachments: attachments(),
        ...(relay ? { encryption: false, sync: sync({ relay, batchWindow: 0 }) } : {}),
      });
    },
    { PACKAGE, SYNC, ATTACHMENTS, options },
  );
}

test("a file is put, listed, read and removed, and kept when the database opens again", async ({
  page,
}) => {
  const kept = await storage(page);
  await open(page, { storage: kept });
  const first = await page.evaluate(async () => {
    const { db, content, hash } = globalThis as Any;
    const products = db.collections.products;
    await products.insert({ id: "tea", name: "Tea" });
    const photo = new File([content(3_000_000)], "tea.jpg", { type: "image/jpeg" });
    await products.putAttachment("tea", "photo", photo);
    await products.putAttachment("tea", "notes", new Response("green").body, {
      size: 5,
      type: "text/plain",
    });
    const read = await products.readAttachment("tea", "photo", { as: "blob" });
    return {
      list: (await products.attachments("tea")).map((a: Any) => [a.id, a.type, a.size, a.state]),
      same: (await hash(read)) === (await hash(photo)),
      type: read.type,
      text: await new Response(await products.readAttachment("tea", "notes")).text(),
    };
  });
  expect(first).toEqual({
    list: [
      ["notes", "text/plain", 5, "local"],
      ["photo", "image/jpeg", 3_000_000, "local"],
    ],
    same: true,
    type: "image/jpeg",
    text: "green",
  });
  if (kept === "opfs") {
    await page.evaluate(() => (globalThis as Any).db.close());
    await open(page, { storage: kept });
  }
  const again = await page.evaluate(async () => {
    const { db, content, hash } = globalThis as Any;
    const tea = await db.collections.products.get("tea");
    const read = await tea.readAttachment("photo", { as: "blob" });
    const same = (await hash(read)) === (await hash(content(3_000_000)));
    await tea.removeAttachment("photo");
    const error = await tea.readAttachment("photo").catch((e: Any) => e.code);
    const left = (await tea.attachments()).map((a: Any) => a.id);
    await db.deleteDatabase();
    return { same, error, left };
  });
  expect(again).toEqual({ same: true, error: "notFound", left: ["notes"] });
});

test("the garbage collector never ends a read that goes on", async ({ page }) => {
  await open(page, { storage: await storage(page) });
  const results = await page.evaluate(async () => {
    const { db, content } = globalThis as Any;
    const products = db.collections.products;
    await products.insert({ id: "tea", name: "Tea" });
    await products.putAttachment("tea", "photo", new Blob([content(3_000_000)]));
    // Nothing here holds the stream while it is read, and each read makes garbage.
    const reads: Record<string, () => Promise<number>> = {
      blob: async () => (await products.readAttachment("tea", "photo", { as: "blob" })).size,
      response: async () =>
        (await new Response(await products.readAttachment("tea", "photo")).arrayBuffer())
          .byteLength,
    };
    const results = new Set<string>();
    for (let i = 0; i < 12; i++) {
      for (const [way, read] of Object.entries(reads)) {
        results.add(`${way}: ${await read().catch(String)}`);
      }
    }
    await db.deleteDatabase();
    return [...results].sort();
  });
  expect(results).toEqual(["blob: 3000000", "response: 3000000"]);
});

test("attachments in a database of the page itself", async ({ page }) => {
  await page.goto(PAGE);
  await open(page, { storage: "memory", thread: "main" });
  const size = await page.evaluate(async () => {
    const { db, content } = globalThis as Any;
    await db.collections.products.insert({ id: "tea", name: "Tea" });
    await db.collections.products.putAttachment("tea", "photo", content(500_000));
    const read = await db.collections.products.readAttachment("tea", "photo", { as: "blob" });
    await db.close();
    return read.size;
  });
  expect(size).toBe(500_000);
});

test("a tab that does not hold the database puts and reads, and is told when the other closes", async ({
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
  await second.goto(PAGE);
  await open(page, { storage: "opfs" });
  await open(second, { storage: "opfs" });
  const same = await second.evaluate(async () => {
    const g = globalThis as Any;
    const products = g.db.collections.products;
    await products.insert({ id: "tea", name: "Tea" });
    await products.putAttachment("tea", "photo", g.content(2_000_000));
    const read = await products.readAttachment("tea", "photo", { as: "blob" });
    // A read and a prepared attachment under way while the other tab closes.
    g.reader = (await products.readAttachment("tea", "photo")).getReader();
    await g.reader.read();
    g.prepared = await products.prepareAttachment(g.content(10));
    return (await g.hash(read)) === (await g.hash(g.content(2_000_000)));
  });
  expect(same).toBe(true);
  await page.close();
  const after = await second.evaluate(async () => {
    const g = globalThis as Any;
    const products = g.db.collections.products;
    const read = await products.readAttachment("tea", "photo", { as: "blob" });
    const errors = [];
    try {
      for (;;) if ((await g.reader.read()).done) break;
      errors.push("none");
    } catch (error) {
      errors.push((error as Any).code);
    }
    errors.push(await products.putAttachment("tea", "x", g.prepared).catch((e: Any) => e.code));
    await g.db.deleteDatabase();
    return { size: read.size, errors };
  });
  expect(after).toEqual({ size: 2_000_000, errors: ["storage", "invalidValue"] });
});

test("two browsers move a file through the relay", async ({ browser, baseURL, page }) => {
  test.skip(relayMissing(), NO_RELAY);
  const site = new URL(baseURL ?? "").origin;
  const kept = await storage(page);
  const relay = await startRelay(site);
  const a = await device(browser, site);
  const b = await device(browser, site);
  try {
    await open(a, { storage: kept, relay: relay.origin });
    await open(b, { storage: kept, relay: relay.origin });
    const code: number[] = await a.evaluate(async () => {
      const g = globalThis as Any;
      const products = g.db.collections.products;
      await products.insert({ id: "tea", name: "Tea" });
      await products.putAttachment("tea", "photo", new Blob([g.content(3_000_000)]));
      await g.db.sync.create();
      await g.until(async () => {
        const status = await g.db.sync.status();
        return status?.state === "upToDate" && status.pendingAttachments.streams === 0;
      });
      g.db.on("pairing", (event: Any) => {
        if (event.kind === "asksToJoin") g.db.sync.confirmPairing(event.pairing);
      });
      return Array.from((await g.db.sync.pairingCode("scanned")).code as Uint8Array);
    });
    const got = await b.evaluate(async (code) => {
      const g = globalThis as Any;
      const products = g.db.collections.products;
      await g.db.sync.pairWithCode(new Uint8Array(code));
      await g.until(async () => (await products.get("tea")) !== undefined);
      const [before] = await products.attachments("tea");
      const read = await products.readAttachment("tea", "photo", { as: "blob" });
      const [after] = await products.attachments("tea");
      return {
        states: [before.state, after.state],
        same: (await g.hash(read)) === (await g.hash(g.content(3_000_000))),
      };
    }, code);
    expect(got).toEqual({ states: ["remote", "local"], same: true });
  } finally {
    await a.context().close();
    await b.context().close();
    await relay.stop();
  }
});

test("a file on its way to the relay goes on from the next tab when the page is left", async ({
  browser,
  baseURL,
  page,
  browserName,
}) => {
  test.skip(relayMissing(), NO_RELAY);
  await page.goto(PAGE);
  test.skip(
    browserName === "webkit" && !(await hasOpfs(page)),
    "no OPFS sync access handles in this WebKit",
  );
  const site = new URL(baseURL ?? "").origin;
  const relay = await startRelay(site);
  const a = await device(browser, site);
  const b = await device(browser, site);
  try {
    await open(a, { storage: "opfs", relay: relay.origin });
    await open(b, { storage: "opfs", relay: relay.origin });
    await a.evaluate(async () => {
      const g = globalThis as Any;
      await g.db.sync.create();
      await g.until(async () => (await g.db.sync.status())?.state === "upToDate");
    });
    const second = await a.context().newPage();
    await second.goto(PAGE);
    await open(second, { storage: "opfs", relay: relay.origin });
    const waiting = await a.evaluate(async () => {
      const g = globalThis as Any;
      const products = g.db.collections.products;
      await products.insert({ id: "tea", name: "Tea" });
      await products.putAttachment("tea", "photo", g.content(12_000_000));
      return (await g.db.sync.status()).pendingAttachments.streams;
    });
    await a.goto("about:blank");
    expect(waiting, "the file is on its way").toBeGreaterThan(0);
    const code: number[] = await second.evaluate(async (TESTING) => {
      const g = globalThis as Any;
      await g.until(async () => {
        const status = await g.db.sync.status();
        return status?.state === "upToDate" && status.pendingAttachments.streams === 0;
      });
      const { checkDerivedTables } = await import(TESTING);
      await checkDerivedTables(g.db);
      g.db.on("pairing", (event: Any) => {
        if (event.kind === "asksToJoin") g.db.sync.confirmPairing(event.pairing);
      });
      return Array.from((await g.db.sync.pairingCode("scanned")).code as Uint8Array);
    }, TESTING);
    const same = await b.evaluate(async (code) => {
      const g = globalThis as Any;
      const products = g.db.collections.products;
      await g.db.sync.pairWithCode(new Uint8Array(code));
      await g.until(async () => (await products.get("tea")) !== undefined);
      const read = await products.readAttachment("tea", "photo", { as: "blob" });
      return (await g.hash(read)) === (await g.hash(g.content(12_000_000)));
    }, code);
    expect(same).toBe(true);
  } finally {
    await a.context().close();
    await b.context().close();
    await relay.stop();
  }
});

test("a read that waits for a file goes on when the tab that downloads it closes", async ({
  browser,
  baseURL,
  page,
  browserName,
}) => {
  test.skip(relayMissing(), NO_RELAY);
  await page.goto(PAGE);
  test.skip(
    browserName === "webkit" && !(await hasOpfs(page)),
    "no OPFS sync access handles in this WebKit",
  );
  const site = new URL(baseURL ?? "").origin;
  const relay = await startRelay(site);
  const a = await device(browser, site);
  const b = await device(browser, site);
  try {
    await open(a, { storage: "opfs", relay: relay.origin });
    await open(b, { storage: "opfs", relay: relay.origin });
    const code: number[] = await a.evaluate(async () => {
      const g = globalThis as Any;
      const products = g.db.collections.products;
      await products.insert({ id: "tea", name: "Tea" });
      await products.putAttachment("tea", "photo", new Blob([g.content(5_000_000)]));
      await g.db.sync.create();
      await g.until(async () => {
        const status = await g.db.sync.status();
        return status?.state === "upToDate" && status.pendingAttachments.streams === 0;
      });
      g.db.on("pairing", (event: Any) => {
        if (event.kind === "asksToJoin") g.db.sync.confirmPairing(event.pairing);
      });
      return Array.from((await g.db.sync.pairingCode("scanned")).code as Uint8Array);
    });
    await b.evaluate(async (code) => {
      const g = globalThis as Any;
      await g.db.sync.pairWithCode(new Uint8Array(code));
      await g.until(async () => (await g.db.collections.products.get("tea")) !== undefined);
    }, code);
    const second = await b.context().newPage();
    await second.goto(PAGE);
    await open(second, { storage: "opfs", relay: relay.origin });
    await second.evaluate(() => {
      const g = globalThis as Any;
      const products = g.db.collections.products;
      g.read = products.readAttachment("tea", "photo", { as: "blob" }).then((r: Blob) => r.size);
    });
    await b.close();
    expect(await second.evaluate(() => (globalThis as Any).read)).toBe(5_000_000);
  } finally {
    await a.context().close();
    await b.context().close();
    await relay.stop();
  }
});
