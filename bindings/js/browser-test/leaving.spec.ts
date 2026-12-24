/**
 * A page that goes away without closing its database: its Worker closes it at once, so another
 * tab takes over without waiting for the browser to free a dead Worker's locks. A page the
 * browser may bring back keeps its database. Most tests send the page's `pagehide` themselves,
 * so the page lives on and shows what it is left with. Needs OPFS, so they are skipped where the
 * browser lacks it (WebKit on Windows).
 */
import { expect, type Page, test } from "@playwright/test";
import { hasOpfs, PACKAGE, PAGE, TESTING } from "./page.ts";

// biome-ignore lint/suspicious/noExplicitAny: the package in the page, typed loosely in tests
type Any = any;

test.beforeEach(async ({ page, browserName }) => {
  await page.goto(PAGE);
  await defineLeave(page);
  test.skip(
    browserName === "webkit" && !(await hasOpfs(page)),
    "no OPFS sync access handles in this WebKit",
  );
});

/** Opens the database `leaving` in a page, as `window.db`. */
async function open(page: Page, options: object = {}): Promise<void> {
  await page.goto(PAGE);
  await defineLeave(page);
  await openHere(page, options);
}

/** As `open`, in the page as it is. */
async function openHere(page: Page, options: object = {}): Promise<void> {
  await page.evaluate(
    async ({ PACKAGE, options }) => {
      const { createDatabase } = await import(PACKAGE);
      (globalThis as Any).db = await createDatabase({
        ...options,
        name: "leaving",
        collections: {
          notes: {
            schema: {
              primaryKey: "id",
              fields: { id: { type: "string" }, n: { type: "counter" } },
            },
          },
        },
      });
    },
    { PACKAGE, options },
  );
}

/**
 * Defines in the page `leave(persisted)`, which sends it the events of a page that goes away
 * while it is shown, in the browsers' order.
 */
async function defineLeave(page: Page): Promise<void> {
  await page.evaluate(() => {
    (globalThis as Any).leave = (persisted: boolean) => {
      dispatchEvent(new PageTransitionEvent("pagehide", { persisted }));
      document.dispatchEvent(new Event("visibilitychange", { bubbles: true }));
    };
  });
}

/** Tells the page that it goes away; `persisted`: it may come back from the browser's cache. */
async function hide(page: Page, persisted: boolean): Promise<void> {
  await page.evaluate((persisted) => (globalThis as Any).leave(persisted), persisted);
}

function insert(page: Page, id: string): Promise<void> {
  return page.evaluate((id) => (globalThis as Any).db.collections.notes.insert({ id }), id);
}

function count(page: Page): Promise<number> {
  return page.evaluate(() => (globalThis as Any).db.collections.notes.count().exec());
}

test("another tab takes over soon after the leading tab closes", async ({ context, page }) => {
  await open(page);
  let leader = page;
  const times: number[] = [];
  for (let i = 0; i < 7; i++) {
    const next = await context.newPage();
    await open(next);
    await insert(leader, `a${i}`);
    await leader.close();
    const closed = performance.now();
    await insert(next, `b${i}`);
    times.push(performance.now() - closed);
    leader = next;
  }
  expect(await count(leader)).toBe(14);
  // The median, as a busy computer may end one Worker too soon: that one waits, as in a crash.
  // Without the page's word, the median is about two seconds in Chromium.
  const median = times.sort((a, b) => a - b)[3];
  expect(median, `hand-overs in ms: ${times.map(Math.round)}`).toBeLessThan(1000);
});

for (const role of ["leading", "following"] as const) {
  test(`writes sent just before the ${role} tab goes are stored once`, async ({
    context,
    page,
  }) => {
    const other = await context.newPage();
    const [first, second] = role === "leading" ? [page, other] : [other, page];
    await open(first);
    await open(second);
    await insert(other, "c");
    await page.evaluate(async () => {
      const { notes } = (globalThis as Any).db.collections;
      for (let i = 0; i < 20; i++) notes.add("c", "n", 1).catch(() => {});
      // The writes have gone to the Worker; none is answered to this page yet, or few.
      await new Promise((resolve) => setTimeout(resolve, 0));
      (globalThis as Any).leave(false);
    });
    const added = () =>
      other.evaluate(async () =>
        Number((await (globalThis as Any).db.collections.notes.get("c")).n),
      );
    await expect.poll(added).toBe(20);
    await insert(other, "after");
    expect(await added()).toBe(20);
    await other.evaluate(async (TESTING) => {
      const { checkDerivedTables } = await import(TESTING);
      await checkDerivedTables((globalThis as Any).db);
    }, TESTING);
  });
}

test("a page that lives on is told that its database closed", async ({ page }) => {
  await open(page);
  await insert(page, "a");
  const after = await page.evaluate(async (PACKAGE) => {
    const { createDatabase } = await import(PACKAGE);
    const db = (globalThis as Any).db;
    const live = new Promise<string>((resolve) => {
      db.collections.notes.find().subscribe(
        () => {},
        (error: Any) => resolve(error.code),
      );
    });
    await db.collections.notes.count().exec();
    (globalThis as Any).leave(false);
    const read = await db.collections.notes
      .count()
      .exec()
      .catch((error: Any) => error.code);
    const ended = await live;
    await db.close();
    const again = await createDatabase({ name: "leaving" });
    await again.deleteDatabase();
    return { read, ended };
  }, PACKAGE);
  expect(after).toEqual({ read: "databaseClosed", ended: "databaseClosed" });
});

test("a page that may come back keeps its database", async ({ context, page }) => {
  const other = await context.newPage();
  await open(page);
  await open(other);
  await hide(page, true);
  await insert(page, "a");
  await insert(other, "b");
  expect(await count(page)).toBe(2);
});

test("a page that goes while its database opens leaves nothing held", async ({ page }) => {
  const result = await page.evaluate(async (PACKAGE) => {
    const { createDatabase } = await import(PACKAGE);
    // The page holds the database's lock, so that the open waits for it.
    let release = () => {};
    await new Promise<void>((held) => {
      navigator.locks.request("cairndb:leaving", () => {
        held();
        return new Promise<void>((resolve) => {
          release = resolve;
        });
      });
    });
    const opening = createDatabase({ name: "leaving" }).catch((error: Any) => error.code);
    while (!(await navigator.locks.query()).pending?.some((l) => l.name === "cairndb:leaving")) {
      await new Promise((resolve) => setTimeout(resolve, 10));
    }
    (globalThis as Any).leave(false);
    const code = await opening;
    release();
    const db = await createDatabase({ name: "leaving" });
    await db.deleteDatabase({ wait: 0 });
    return code;
  }, PACKAGE);
  expect(result).toBe("databaseClosed");
});

test("a page that goes while its app answers a challenge leaves nothing held", async ({ page }) => {
  const result = await page.evaluate(async (PACKAGE) => {
    const { createDatabase } = await import(PACKAGE);
    const { encryption } = await import("/bindings/js/dist/encryption-browser.js" as string);
    const open = (answer: () => Promise<Uint8Array>) =>
      createDatabase({
        name: "asking",
        encryption: encryption({ challenge: { id: "test", answer, answerWhenHidden: true } }),
      });
    const secret = async () => new Uint8Array(32).fill(1);
    await (await open(secret)).close();
    let asked = () => {};
    const question = new Promise<void>((resolve) => {
      asked = resolve;
    });
    const opening = open(() => {
      asked();
      return new Promise(() => {});
    }).then(
      () => "opened",
      (error: Any) => `failed, code ${typeof error.code}`,
    );
    await question;
    (globalThis as Any).leave(false);
    const first = await opening;
    const db = await open(secret);
    await db.deleteDatabase({ wait: 0 });
    return first;
  }, PACKAGE);
  expect(result).toBe("failed, code string");
});

/** The listeners of a page that goes away, added before its database opens, and after. */
const SAVES = ["before", "after"].flatMap((when) =>
  ["pagehide", "hidden", "bubbled"].map((event) => `${event}-${when}`),
);

/** The package's Worker, each of whose writes takes `ms` longer. */
const slowWrites = (ms: number) => `/bindings/js/browser-test/slow-writes.js?ms=${ms}`;

function storedIds(page: Page): Promise<string[]> {
  return page.evaluate(async () =>
    (await (globalThis as Any).db.collections.notes.find().exec()).map((r: Any) => r.id),
  );
}

/** Has the page insert a record `<event>-<name>` in each event of `saves` with that name. */
async function saveOnLeaving(page: Page, name: string, saves: string[]): Promise<void> {
  await page.evaluate(
    ({ name, saves }) => {
      const save = (event: string) => {
        if (!saves.includes(`${event}-${name}`)) return;
        (globalThis as Any).db.collections.notes.insert({ id: `${event}-${name}` }).catch(() => {});
      };
      addEventListener("pagehide", () => save("pagehide"));
      document.addEventListener("visibilitychange", () => {
        if (document.visibilityState === "hidden") save("hidden");
      });
      addEventListener("visibilitychange", () => {
        if (document.visibilityState === "hidden") save("bubbled");
      });
    },
    { name, saves },
  );
}

for (const tabs of [1, 2]) {
  for (const way of ["navigates", "closes", "closes in the background"]) {
    test(`what an app saves as its page ${way} is stored, ${tabs} tab(s)`, async ({
      context,
      browserName,
    }) => {
      const lost: string[] = [];
      // Chromium ends a tab that closes after about 500 ms, whatever `leaveWait` says. So each
      // such tab makes one save, which is stored in time on a busy computer too.
      const rounds = way === "navigates" ? Array(3).fill(SAVES) : SAVES.map((save) => [save]);
      for (const saves of rounds) {
        const leaving = await context.newPage();
        await leaving.goto(PAGE);
        await saveOnLeaving(leaving, "before", saves);
        // A long time, which only a page with a write under way or another tab takes: what is
        // tested is the order, however busy the computer is. A page that navigates makes six
        // saves, one after the other, and a browser gives it all the time it takes.
        await openHere(leaving, { leaveWait: way === "navigates" ? 5_000 : 1_000 });
        await saveOnLeaving(leaving, "after", saves);
        const next = await context.newPage();
        if (tabs === 2) await open(next);
        if (way === "closes in the background") {
          await leaving.evaluate(() => {
            // Hidden first, as when the person looks at another tab; no event tells it again.
            Object.defineProperty(document, "visibilityState", { get: () => "hidden" });
            document.dispatchEvent(new Event("visibilitychange", { bubbles: true }));
            addEventListener(
              "pagehide",
              () => {
                const stop = (event: Event) => event.stopImmediatePropagation();
                document.addEventListener("visibilitychange", stop, { capture: true });
              },
              { capture: true },
            );
          });
        }
        if (way === "navigates") await leaving.goto("about:blank");
        else await leaving.close();
        if (tabs === 1) await open(next);
        const stored = await storedIds(next);
        lost.push(...saves.filter((id: string) => !stored.includes(id)));
        await next.evaluate(() => (globalThis as Any).db.deleteDatabase({ wait: 60_000 }));
        await next.close();
      }
      // When a tab closes, Firefox stops the script that runs, once, wherever it is: a save, or
      // the listener that waits for the saves. No page can prevent it, so few may be lost there.
      if (browserName === "firefox" && way !== "navigates") {
        expect(lost.length, lost.join(" ")).toBeLessThanOrEqual(3);
      } else {
        expect(lost).toEqual([]);
      }
    });
  }
}

test("saves of a page that navigates are stored while `leaveWait` lasts, however slow", async ({
  context,
  page,
}) => {
  await saveOnLeaving(page, "before", SAVES);
  await openHere(page, { leaveWait: 5_000, workerUrl: slowWrites(250) });
  await saveOnLeaving(page, "after", SAVES);
  await page.goto("about:blank");
  const next = await context.newPage();
  await open(next);
  expect((await storedIds(next)).sort()).toEqual([...SAVES].sort());
});

for (const way of ["navigates", "closes"]) {
  test(`no write answered as stored is missing when the time is up as the page ${way}`, async ({
    context,
    page,
  }) => {
    await open(page, { workerUrl: slowWrites(100) });
    // Far more than `leaveWait` allows. What is answered is noted where it outlives the page.
    await page.evaluate(async () => {
      localStorage.removeItem("answered");
      const { notes } = (globalThis as Any).db.collections;
      const answered: string[] = [];
      await new Promise<void>((resolve) => {
        for (let i = 100; i < 200; i++) {
          const note = (id: string) => {
            answered.push(id);
            localStorage.setItem("answered", JSON.stringify(answered));
            if (answered.length === 3) resolve();
          };
          notes.insert({ id: `${i}` }).then(note, () => {});
        }
      });
    });
    if (way === "navigates") await page.goto("about:blank");
    else await page.close();
    const next = await context.newPage();
    await open(next);
    const stored = (await storedIds(next)).sort();
    const answered: string[] = await next.evaluate(() =>
      JSON.parse(localStorage.getItem("answered") ?? "[]"),
    );
    expect(answered.length).toBeGreaterThanOrEqual(3);
    expect(answered.filter((id) => !stored.includes(id))).toEqual([]);
    // The time was up before the last write, and what is missing are the last ones.
    expect(stored.length).toBeLessThan(100);
    expect(stored).toEqual(stored.map((_, i) => `${100 + i}`));
  });
}

test("`leaveWait` says how long the page stays busy, and 0 turns it off", async ({
  context,
  page,
}) => {
  const other = await context.newPage();
  const leave = async (leaveWait: number) => {
    await open(page, { leaveWait });
    await open(other);
    return page.evaluate(() => {
      const start = performance.now();
      (globalThis as Any).leave(false);
      return performance.now() - start;
    });
  };
  expect(await leave(400)).toBeGreaterThanOrEqual(400);
  await other.evaluate(() => (globalThis as Any).db.close());
  expect(await leave(0)).toBeLessThan(400);
  await other.evaluate(() => (globalThis as Any).db.close());
  // Neither a write under way nor another tab: nothing to wait for.
  await open(page, { leaveWait: 60_000 });
  const alone = await page.evaluate(() => {
    const start = performance.now();
    (globalThis as Any).leave(false);
    return performance.now() - start;
  });
  expect(alone).toBeLessThan(30_000);
});

test("a close that fails lets the files go with the lock", async ({ context, page }) => {
  const other = await context.newPage();
  await open(page, { workerUrl: "/bindings/js/browser-test/failing-close.js" });
  await insert(page, "a");
  // The page lives on, and with it the Worker: only the Worker itself can let the files go.
  await hide(page, false);
  await open(other, { opfsRetry: { tries: 1 } });
  expect(await count(other)).toBe(1);
});

test("the page listens only while a database is open", async ({ page }) => {
  const listeners = await page.evaluate(async (PACKAGE) => {
    let now = 0;
    const { addEventListener: add, removeEventListener: remove } = globalThis;
    globalThis.addEventListener = (type: string, ...rest: Any[]) => {
      if (type === "pagehide" || type === "visibilitychange") now++;
      return (add as Any).call(globalThis, type, ...rest);
    };
    globalThis.removeEventListener = (type: string, ...rest: Any[]) => {
      if (type === "pagehide" || type === "visibilitychange") now--;
      return (remove as Any).call(globalThis, type, ...rest);
    };
    const { createDatabase } = await import(PACKAGE);
    const seen: number[] = [];
    const one = await createDatabase({ name: "one" });
    const two = await createDatabase({ name: "two" });
    seen.push(now);
    await one.close();
    seen.push(now);
    await two.deleteDatabase();
    seen.push(now);
    await createDatabase({ name: "Not a name" }).catch(() => {});
    seen.push(now);
    return seen;
  }, PACKAGE);
  expect(listeners).toEqual([4, 4, 0, 0]);
});
