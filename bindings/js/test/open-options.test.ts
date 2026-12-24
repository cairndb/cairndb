/**
 * The options of where and how a database runs, in Node: `thread: "worker"`, `timeout`,
 * `wasmUrl` and `workerUrl`, `onListenerError`, `deleteDatabase({ wait })`, and the checks of the
 * browser-only options (`folder`, `opfsRetry`).
 */
import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { join } from "node:path";
import { describe, test } from "node:test";
import { Worker } from "node:worker_threads";
import { encryption } from "../src/encryption-node.ts";
import {
  createDatabase,
  DatabaseLockedError,
  deleteDatabase,
  InvalidValueError,
  type LogEntry,
  StorageError,
} from "../src/node.ts";
import { createTestDatabase, deviceId } from "../src/testing-node.ts";
import { connectWorker, type WorkerPort } from "../src/worker-client.ts";
import type { FromWorker, ToWorker } from "../src/worker-messages.ts";
import { shop } from "./shop.ts";
import { tempDir } from "./temp-dir.ts";
import { wasmMissing } from "./wasm-available.ts";

const skip = wasmMissing();

type Listener = (...args: unknown[]) => void;

describe("thread: worker", { skip }, () => {
  test("a database in a file runs in a worker thread, with events, logs and its lock", async () => {
    const path = join(tempDir(), "shop.cairndb");
    const deviceFolder = join(tempDir(), "devices");
    const logged: LogEntry[] = [];
    const db = await createDatabase({
      name: "shop",
      path,
      deviceFolder,
      thread: "worker",
      collections: shop,
      log: { callback: (entry) => logged.push(entry) },
    });
    const products = db.collections.products;
    const seen: number[] = [];
    const live = products.find().subscribe((results) => seen.push(results.length));
    await products.insert({ id: "tea", name: "Green tea", stock: 3n });
    assert.equal((await products.get("tea"))?.stock, 3n);
    await new Promise((resolve) => setTimeout(resolve, 50));
    assert.deepEqual(seen.at(-1), 1);
    assert.ok(logged.some((entry) => entry.event === "opened"));
    // The worker thread holds the lock file: a second open in this thread is refused.
    assert.ok(existsSync(`${path}.lock`));
    await assert.rejects(
      createDatabase({ name: "shop", path, deviceFolder, collections: shop }),
      DatabaseLockedError,
    );
    live.unsubscribe();
    await db.close();
    assert.equal(existsSync(`${path}.lock`), false);
    // The same file opens in this thread afterwards, with what the worker thread wrote.
    const again = await createDatabase({ name: "shop", path, deviceFolder, collections: shop });
    assert.equal((await again.collections.products.get("tea"))?.name, "Green tea");
    await again.close();
  });

  test("an encrypted database's challenge is answered in the app's thread", async () => {
    const path = join(tempDir(), "notes.cairndb");
    const asked: Uint8Array[] = [];
    const secret = new Uint8Array(32).fill(7);
    const unlock = encryption({
      challenge: {
        answer: (challenge) => {
          asked.push(challenge);
          return secret.map((byte, i) => byte ^ (challenge[i] ?? 0));
        },
      },
    });
    const db = await createDatabase({
      name: "shop",
      path,
      thread: "worker",
      collections: shop,
      encryption: unlock,
    });
    await db.collections.products.insert({ id: "tea", name: "Green tea" });
    await db.close();
    assert.ok(asked.length > 0);
    const again = await createDatabase({
      name: "shop",
      path,
      collections: shop,
      encryption: unlock,
    });
    assert.equal((await again.collections.products.get("tea"))?.name, "Green tea");
    await again.close();
  });

  test("rules and migrations given as functions are refused: they cannot reach the thread", async () => {
    await assert.rejects(
      createDatabase({ name: "shop", thread: "worker", rules: { mine: () => 1 } }),
      (error: unknown) =>
        error instanceof InvalidValueError && /URL of a module/.test(error.message),
    );
  });

  test("a wasm file that is not there fails the open with storage", async () => {
    const missing = new URL("./no-such-file.wasm", import.meta.url);
    await assert.rejects(
      createDatabase({ name: "shop", thread: "worker", wasmUrl: missing }),
      StorageError,
    );
  });

  test("the encryption build's address is encryption's, and deleting uses the default build", async () => {
    const path = join(tempDir(), "notes.cairndb");
    const missing = new URL("./no-such-file.wasm", import.meta.url);
    const key = new Uint8Array(32).fill(3);
    // In a worker thread, which loads the build afresh.
    await assert.rejects(
      createDatabase({
        name: "shop",
        path,
        thread: "worker",
        encryption: encryption({ key, wasmUrl: missing }),
      }),
      StorageError,
    );
    // The default build's file given as the encryption build's: refused, naming the option.
    await assert.rejects(
      createDatabase({
        name: "shop",
        path,
        thread: "worker",
        encryption: encryption({
          key,
          wasmUrl: new URL("../src/wasm/cairndb_wasm_bg.wasm", import.meta.url),
        }),
      }),
      (error: unknown) =>
        error instanceof InvalidValueError && /encryption\(\{ wasmUrl \}\)/.test(error.message),
    );
    const built = new URL("../src/wasm/encryption/cairndb_wasm_bg.wasm", import.meta.url);
    const db = await createDatabase({
      name: "shop",
      path,
      thread: "worker",
      collections: shop,
      encryption: encryption({ key, wasmUrl: built }),
    });
    await db.close();
    const plain = new URL("../src/wasm/cairndb_wasm_bg.wasm", import.meta.url);
    await deleteDatabase({ name: "shop", path, wasmUrl: plain });
    assert.equal(existsSync(path), false);
  });

  test("a test database runs in a worker thread too", async () => {
    const db = await createTestDatabase({ device: "B", thread: "worker", collections: shop });
    await db.collections.products.insert({ id: "tea", name: "Green tea" });
    assert.ok((await deviceId(db)).startsWith("42"));
    await db.close();
  });

  test("workerUrl names the module the worker thread runs", async () => {
    const workerUrl = new URL("../src/node-worker.ts", import.meta.url);
    const db = await createDatabase({
      name: "shop",
      thread: "worker",
      workerUrl,
      collections: shop,
    });
    await db.collections.products.insert({ id: "tea", name: "Green tea" });
    assert.equal(await db.collections.products.count().exec(), 1);
    await db.close();
  });
});

/** Encryption whose challenge is answered at once, always with the same secret. */
function answering() {
  return encryption({ challenge: { answer: async () => new Uint8Array(32).fill(7) } });
}

describe("timeout", { skip }, () => {
  for (const thread of ["main", "worker"] as const) {
    test(`thread ${thread}: an open that waits longer fails, and lets go once the app's answer settles`, async () => {
      const path = join(tempDir(), "notes.cairndb");
      let asked: () => void = () => {};
      const wasAsked = new Promise<void>((resolve) => {
        asked = resolve;
      });
      let answer: (key: Uint8Array) => void = () => {};
      const slow = encryption({
        challenge: {
          // Answered only when the test says, as a prompt the person is slow to fill in.
          answer: () => {
            asked();
            return new Promise<Uint8Array>((resolve) => {
              answer = resolve;
            });
          },
        },
      });
      const opening = createDatabase({
        name: "shop",
        path,
        thread,
        timeout: 2_000,
        encryption: slow,
      });
      await wasAsked;
      await assert.rejects(
        opening,
        (error: unknown) => error instanceof DatabaseLockedError && /2000 ms/.test(error.message),
      );
      // While the app still answers, the database stays held: an answer (a key store's `put`)
      // never lands after another open took over.
      await assert.rejects(
        createDatabase({ name: "shop", path, thread, encryption: answering() }),
        (error: unknown) =>
          error instanceof DatabaseLockedError &&
          /still letting go/.test(error.message) &&
          /Do not delete/.test(error.message),
      );
      answer(new Uint8Array(32).fill(7));
      // Then it lets go: trying again works, as soon as the thread has ended.
      let db: Awaited<ReturnType<typeof createDatabase>> | undefined;
      for (let attempt = 0; attempt < 50 && !db; attempt++) {
        await new Promise((resolve) => setTimeout(resolve, 100));
        db = await createDatabase({ name: "shop", path, thread, encryption: answering() }).catch(
          (error: unknown) => {
            if (!(error instanceof DatabaseLockedError)) throw error;
            return undefined;
          },
        );
      }
      assert.ok(db, "the database was let go");
      await db.close();
    });
  }

  test("a worker thread that timed out lets go within one step, and says so meanwhile", async () => {
    const path = join(tempDir(), "slow.cairndb");
    // Making the database takes seconds: a costly passphrase, in the worker thread itself.
    const costly = encryption({
      passphrase: "correct horse",
      passphraseCost: { memory: 1_048_576, passes: 8, lanes: 1 },
    });
    const started = Date.now();
    await assert.rejects(
      createDatabase({
        name: "shop",
        path,
        thread: "worker",
        collections: shop,
        timeout: 300,
        encryption: costly,
      }),
      (error: unknown) => error instanceof DatabaseLockedError && /300 ms/.test(error.message),
    );
    assert.ok(Date.now() - started < 2_000);
    if (existsSync(`${path}.lock`)) {
      // Still letting go: trying again says so, and never to delete the lock file.
      // (Or it opens, if the thread has let go since.)
      await createDatabase({ name: "shop", path, collections: shop, encryption: costly }).then(
        (db) => db.close(),
        (error: unknown) => {
          assert.ok(error instanceof DatabaseLockedError, String(error));
          assert.match(error.message, /still letting go/);
          assert.match(error.message, /Do not delete/);
        },
      );
    }
    for (let i = 0; i < 600 && existsSync(`${path}.lock`); i++) {
      await new Promise((resolve) => setTimeout(resolve, 100));
    }
    assert.equal(existsSync(`${path}.lock`), false, "the lock was let go");
    // The step it was on, if any, finished whole: both files or neither, and nothing after.
    await new Promise((resolve) => setTimeout(resolve, 1_000));
    assert.equal(existsSync(path), existsSync(`${path}-key`));
  });

  test("a lock the worker thread has not told of yet is never said to be free to delete", async (t) => {
    const path = join(tempDir(), "slow.cairndb");
    const costly = encryption({
      passphrase: "correct horse",
      passphraseCost: { memory: 1_048_576, passes: 8, lanes: 1 },
    });
    // The first worker thread's messages wait until `deliver`, in their order.
    const held: (() => void)[] = [];
    let holding = true;
    let first: Worker | undefined;
    const deliver = () => {
      holding = false;
      for (const message of held.splice(0)) message();
    };
    const on = Worker.prototype.on;
    t.mock.method(
      Worker.prototype,
      "on",
      function (this: Worker, event: string, listener: Listener) {
        first ??= this;
        const later: Listener = (...args) => {
          if (holding && this === first) held.push(() => listener(...args));
          else listener(...args);
        };
        return on.call(this, event, event === "message" ? later : listener);
      },
    );
    const open = { name: "shop", path, collections: shop, encryption: costly } as const;
    const lettingGo = (error: unknown) =>
      error instanceof DatabaseLockedError &&
      /still letting go/.test(error.message) &&
      /Do not delete/.test(error.message);
    try {
      await assert.rejects(createDatabase({ ...open, thread: "worker", timeout: 300 }), /300 ms/);
      await assert.rejects(createDatabase({ ...open, thread: "worker" }), lettingGo);
      for (let i = 0; i < 600 && !existsSync(`${path}.lock`) && held.length === 0; i++) {
        await new Promise((resolve) => setTimeout(resolve, 10));
      }
      // In this thread: refused so, or opened if the worker thread has let go by now.
      await createDatabase(open).then(
        (db) => db.close(),
        (error: unknown) => assert.ok(lettingGo(error), String(error)),
      );
    } finally {
      deliver();
    }
    // Once the thread has ended, the database opens again.
    let db: { close(): Promise<void> } | undefined;
    for (let i = 0; i < 600 && !db; i++) {
      db = await createDatabase({ ...open, thread: "worker" }).catch((error: unknown) => {
        if (!lettingGo(error)) throw error;
        return undefined;
      });
      if (!db) await new Promise((resolve) => setTimeout(resolve, 100));
    }
    assert.ok(db, "the database was let go");
    await db.close();
  });

  test("a database that opens in time works as usual", async () => {
    const db = await createDatabase({ name: "shop", timeout: 10_000, collections: shop });
    await db.collections.products.insert({ id: "tea", name: "Green tea" });
    assert.equal(await db.collections.products.count().exec(), 1);
    await db.close();
  });

  for (const timeout of [0, -1, 1.5, 2 ** 31, "1000"]) {
    test(`timeout ${JSON.stringify(timeout)} is refused`, async () => {
      await assert.rejects(
        createDatabase({ name: "shop", timeout: timeout as number }),
        InvalidValueError,
      );
    });
  }
});

describe("onListenerError", { skip }, () => {
  test("gets what event listeners, live query listeners and the log callback throw", async () => {
    const caught: unknown[] = [];
    const db = await createDatabase({
      name: "shop",
      collections: shop,
      onListenerError: (error) => caught.push(error),
      log: {
        level: "debug",
        callback: (entry) => {
          if (entry.event === "committed") throw new Error("from the log");
        },
      },
    });
    const live = db.collections.products.find().subscribe(() => {
      throw new Error("from a live query");
    });
    await db.collections.products.insert({ id: "tea", name: "Green tea" });
    await new Promise((resolve) => setTimeout(resolve, 50));
    const messages = caught.map((error) => (error as Error).message);
    assert.ok(messages.includes("from the log"), messages.join());
    assert.ok(messages.includes("from a live query"), messages.join());
    live.unsubscribe();
    await db.close();
  });

  test("must be a function", async () => {
    await assert.rejects(
      createDatabase({ name: "shop", onListenerError: "log" as never }),
      InvalidValueError,
    );
  });
});

describe("deleteDatabase({ wait })", { skip }, () => {
  test("is checked, and leaves the database open when refused", async () => {
    const db = await createDatabase({ name: "shop", collections: shop });
    for (const wait of [-1, 0.5, "5000"]) {
      await assert.rejects(db.deleteDatabase({ wait: wait as number }), InvalidValueError);
    }
    await db.collections.products.insert({ id: "tea", name: "Green tea" });
    await db.deleteDatabase({ wait: 0 });
  });
});

describe("browser options in Node", { skip }, () => {
  for (const [name, value] of [
    ["folder", ""],
    ["folder", "a//b"],
    ["folder", "../up"],
    ["folder", "a\\b"],
    ["folder", "a:b"],
    ["folder", "data/.opaque"],
    ["opfsRetry", { tries: 0 }],
    ["opfsRetry", { delay: -1 }],
    ["opfsRetry", 8],
    ["workerUrl", ""],
    ["wasmUrl", "relative/path.wasm"],
    ["wasmUrl", "C:\\cairndb\\cairndb_wasm_bg.wasm"],
    ["wasmUrl", new URL("https://example.com/cairndb_wasm_bg.wasm")],
    ["workerUrl", "https://example.com/node-worker.js"],
    ["thread", "shared"],
    ["leaveWait", -1],
    ["leaveWait", 0.5],
    ["leaveWait", "60"],
  ] as const) {
    test(`${name} ${JSON.stringify(value)} is refused`, async () => {
      await assert.rejects(createDatabase({ name: "shop", [name]: value }), InvalidValueError);
      if (name !== "thread" && name !== "leaveWait") {
        await assert.rejects(deleteDatabase({ name: "shop", [name]: value }), InvalidValueError);
      }
    });
  }

  test("a refused address is shown without its user name and password", async () => {
    await assert.rejects(
      createDatabase({ name: "shop", wasmUrl: "https://bob:secret@example.com/x.wasm" }),
      (error: unknown) =>
        error instanceof InvalidValueError &&
        !/bob|secret/.test(error.message) &&
        /example\.com/.test(error.message),
    );
  });

  test("good values are taken, and have no effect on a file", async () => {
    const path = join(tempDir(), "shop.cairndb");
    const db = await createDatabase({
      name: "shop",
      path,
      folder: "myapp/data",
      opfsRetry: { tries: 2, delay: 10 },
      leaveWait: 0,
      collections: shop,
    });
    await db.close();
    await deleteDatabase({ name: "shop", path, folder: "myapp/data" });
    assert.equal(existsSync(path), false);
  });
});

describe("the Worker's side of timeout", () => {
  /** A Worker that opens at once and then answers only what `answers` says. */
  function fakeWorker(answers: (message: ToWorker) => FromWorker | undefined) {
    let send: (message: FromWorker) => void = () => {};
    let fail: (text: string) => void = () => {};
    const port: WorkerPort = {
      post(message) {
        if (message.kind === "init") queueMicrotask(() => send({ kind: "ready" }));
        const reply = answers(message);
        if (reply) queueMicrotask(() => send(reply));
      },
      listen(message, failure) {
        send = message;
        fail = failure;
      },
      end() {},
      closeBeforeEnd: false,
    };
    return { port, fail: (text: string) => fail(text) };
  }
  const init = (timeout?: number): ToWorker & { kind: "init" } => ({
    kind: "init",
    // Only what the client reads; the fake Worker opens whatever it is sent.
    options: { name: "shop", storage: "memory", timeout } as (ToWorker & {
      kind: "init";
    })["options"],
  });
  const noAnswers = () => Promise.reject(new Error("no questions expected"));

  test("a request that gets no answer within timeout fails with storage", async () => {
    const { port } = fakeWorker(() => undefined);
    const connection = await connectWorker(port, init(100), noAnswers);
    await assert.rejects(connection.request({ op: "count", collection: "products" } as never), {
      code: "storage",
      message: /100 ms/,
    });
  });

  test("deleting gets its wait on top of timeout, up to the largest time", async () => {
    const { port } = fakeWorker((message) =>
      message.kind === "request"
        ? undefined
        : message.kind === "close"
          ? { kind: "response", id: message.id, ok: true, value: undefined }
          : undefined,
    );
    const connection = await connectWorker(port, init(50), noAnswers);
    const started = Date.now();
    await assert.rejects(
      connection.request({ op: "deleteDatabase", wait: 300 } as never),
      (error: { code: string }) => error.code === "storage",
    );
    assert.ok(Date.now() - started >= 340);

    // The largest timeout and a wait: still a long time, not a timer that fires at once.
    const longest = await connectWorker(port, init(2 ** 31 - 1), noAnswers);
    let settled = false;
    const deleting = longest.request({ op: "deleteDatabase" } as never).then(
      () => (settled = true),
      () => (settled = true),
    );
    await new Promise((resolve) => setTimeout(resolve, 100));
    assert.equal(settled, false);
    await longest.close();
    await deleting;
  });

  test("after the Worker fails, requests and close settle", async () => {
    const worker = fakeWorker(() => undefined);
    const connection = await connectWorker(worker.port, init(), noAnswers);
    worker.fail("exited");
    await assert.rejects(connection.request({ op: "count", collection: "products" } as never), {
      code: "storage",
    });
    await connection.close();
  });
});
