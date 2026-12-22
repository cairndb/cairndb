/**
 * The sync driver against a stand-in host and relay: the recovery words of a `create` whose
 * start fails, blob transfers from a relay that sends too much, other bytes, redirects or
 * keeps an upload or a download going, or never answers; the parts of attachments; and a
 * message over the limit.
 */
import assert from "node:assert/strict";
import { afterEach, test } from "node:test";
import type { EngineEvent } from "../src/protocol.ts";
import { SyncDriver, type WasmSync } from "../src/sync-driver.ts";

interface Request {
  id: number;
  token: string;
  syncId: string;
  address: string;
  kind: string;
  snapshot?: boolean;
  bytes?: Uint8Array;
  size?: number;
  offset?: number;
  length?: number;
}

type Answer = { ok: boolean; bytes?: Uint8Array; [field: string]: unknown };

/** A driver over a stand-in host whose `start` can fail; its blob answers and events. */
function driver(startFails = false, options: Record<string, unknown> = {}) {
  const answers: Answer[] = [];
  const events: EngineEvent[] = [];
  let transport: { blob(request: Request): void; connect(): void } | undefined;
  let running = false;
  const calls: string[] = [];
  const sync = {
    get running() {
      return running;
    },
    broken: false,
    keysReady: true,
    create(_db: unknown, config: { transport: typeof transport }) {
      transport = config.transport;
      running = true;
      return "words";
    },
    start() {
      if (startFails) throw { code: "storage", message: "the disk is full" };
    },
    status: () => undefined,
    wakesAt: () => undefined,
    takeUpdates: () => [],
    blobAnswer(_db: unknown, _id: number, answer: Answer) {
      answers.push(answer);
    },
    connected: () => calls.push("connected"),
    received: () => calls.push("received"),
    closed: () => calls.push("closed"),
    free() {},
  } as unknown as WasmSync;
  const made = new SyncDriver(
    sync,
    { relay: "https://relay.example.org", options, build: { glue: "", wasm: "" } },
    {
      database: () => ({}),
      run: (step) => step(),
      broadcast: (event) => events.push(event),
    },
  );
  const words = made.handle("create", [undefined, undefined]);
  return {
    words,
    events,
    calls,
    connect: () => transport?.connect(),
    /** Sends `request` through the transport and waits for its answer. */
    async blob(request: Partial<Request>): Promise<Answer> {
      const before = answers.length;
      transport?.blob({
        id: 1,
        token: "t",
        syncId: "aa",
        address: "bb",
        kind: "get",
        ...request,
      });
      while (answers.length === before) await new Promise((resolve) => setTimeout(resolve, 1));
      // biome-ignore lint/style/noNonNullAssertion: one came
      return answers.at(-1)!;
    },
    close: () => made.close(),
  };
}

const realFetch = globalThis.fetch;
afterEach(() => {
  globalThis.fetch = realFetch;
});

/** Answers each `fetch` with `answer`, keeping what was asked. */
function relay(answer: (init: RequestInit) => Response): RequestInit[] {
  const asked: RequestInit[] = [];
  globalThis.fetch = (async (_url: URL, init: RequestInit) => {
    asked.push(init);
    return answer(init);
  }) as typeof fetch;
  return asked;
}

/** A body of `chunks` chunks of 64 KiB; how many were read, and whether it was cancelled. */
function endless(chunks: number): {
  body: ReadableStream<Uint8Array>;
  read: () => number;
  cancelled: () => boolean;
} {
  let read = 0;
  let cancelled = false;
  const body = new ReadableStream<Uint8Array>({
    pull(controller) {
      if (read === chunks) return controller.close();
      read++;
      controller.enqueue(new Uint8Array(64 * 1024));
    },
    cancel() {
      cancelled = true;
    },
  });
  return { body, read: () => read, cancelled: () => cancelled };
}

test("create returns the recovery words when sync cannot start", () => {
  const { words, events, close } = driver(true);
  assert.deepEqual(words, { recoveryWords: "words" });
  assert.deepEqual(events, [
    { type: "syncStartFailed", error: { code: "storage", message: "the disk is full" } },
  ]);
  close();
});

test("a download stops reading a relay that sends more than the range", async () => {
  const d = driver();
  const big = endless(1024);
  const asked = relay(
    () => new Response(big.body, { status: 206, headers: { "content-range": "bytes 0-9/10" } }),
  );
  // The host finds that the bytes are not the blob.
  assert.deepEqual(await d.blob({ size: 10 }), { ok: true, bytes: new Uint8Array(0) });
  assert.ok(big.read() < 4, `read ${big.read()} chunks of 64 KiB`);
  assert.equal(asked[0]?.redirect, "error");
  d.close();
});

test("a download checks the range the relay says it sent", async () => {
  const d = driver();
  for (const range of ["bytes 1-10/10", "bytes 0-9/11", "bytes 0-10/10", "bytes */10", ""]) {
    relay(
      () => new Response(new Uint8Array(10), { status: 206, headers: { "content-range": range } }),
    );
    // Nothing was downloaded, so it is a failure like any other.
    assert.deepEqual(await d.blob({ size: 10 }), { ok: false }, range);
  }
  // Once bytes came, or a body of another length, the host finds that they are not the blob.
  relay(() => new Response(new Uint8Array(10), { status: 200 }));
  assert.deepEqual(await d.blob({ size: 11 }), { ok: true, bytes: new Uint8Array(0) });
  let asked = 0;
  relay(
    () =>
      new Response(new Uint8Array(4), {
        status: 206,
        headers: { "content-range": asked++ === 0 ? "bytes 0-3/10" : "bytes 5-8/10" },
      }),
  );
  assert.deepEqual(await d.blob({ size: 10 }), { ok: true, bytes: new Uint8Array(4) });

  // A relay may send less than asked, and says so; the rest comes in the next range.
  const parts: [string, number][] = [
    ["bytes 0-3/10", 4],
    ["bytes 4-9/10", 6],
  ];
  let next = 0;
  relay(() => {
    const [range, length] = parts[next++] as [string, number];
    return new Response(new Uint8Array(length).fill(next), {
      status: 206,
      headers: { "content-range": range },
    });
  });
  const answer = await d.blob({ size: 10 });
  assert.equal(answer.ok, true);
  assert.deepEqual([...(answer.bytes ?? [])], [1, 1, 1, 1, 2, 2, 2, 2, 2, 2]);
  d.close();
});

/** A body of `length` bytes that then breaks off. */
function cutAfter(length: number): ReadableStream<Uint8Array> {
  let sent = false;
  return new ReadableStream({
    pull(controller) {
      if (sent || length === 0) return controller.error(new TypeError("terminated"));
      sent = true;
      controller.enqueue(new Uint8Array(length).fill(1));
    },
  });
}

test("a download that is refused or breaks off says whether bytes came before", async () => {
  const d = driver();
  for (const second of [
    () => new Response(cutAfter(3), { status: 206, headers: { "content-range": "bytes 4-9/10" } }),
    () => new Response(null, { status: 503 }),
  ]) {
    let asked = 0;
    relay(() =>
      asked++ === 0
        ? new Response(new Uint8Array(4), {
            status: 206,
            headers: { "content-range": "bytes 0-3/10" },
          })
        : second(),
    );
    assert.deepEqual(await d.blob({ size: 10 }), { ok: false, brokenOff: true });
    assert.equal(asked, 2);
  }
  // At the first request: a body that breaks off after some bytes, and before any.
  for (const [came, answer] of [
    [3, { ok: false, brokenOff: true }],
    [0, { ok: false }],
  ] as const) {
    relay(
      () =>
        new Response(cutAfter(came), {
          status: 206,
          headers: { "content-range": "bytes 0-9/10" },
        }),
    );
    assert.deepEqual(await d.blob({ size: 10 }), answer);
  }
  relay(() => new Response(null, { status: 503 }));
  assert.deepEqual(await d.blob({ size: 10 }), { ok: false });
  d.close();
});

test("a part cut short is what came of it", async () => {
  const d = driver();
  for (const [came, answer] of [
    [3, { ok: true, bytes: new Uint8Array(3).fill(1), size: 10 }],
    [0, { ok: false }],
  ] as const) {
    relay(
      () =>
        new Response(cutAfter(came), {
          status: 206,
          headers: { "content-range": "bytes 4-8/10" },
        }),
    );
    assert.deepEqual(
      await d.blob({ kind: "getPart", offset: 4, length: 5, size: 10 }),
      answer,
      `${came} bytes`,
    );
  }
  d.close();
});

test("an upload that a relay keeps going ends after a few tries", async () => {
  const d = driver();
  const size = 1000;
  let stored = 0;
  const asked = relay((init) => {
    if (init.method === "PUT") return new Response(null, { status: 202 });
    // One more byte each time: progress, but never done.
    stored++;
    return new Response(null, {
      status: 200,
      headers: { "content-range": `bytes 0-${stored - 1}/${size}` },
    });
  });
  assert.deepEqual(await d.blob({ kind: "put", bytes: new Uint8Array(size) }), { ok: false });
  const puts = asked.filter((init) => init.method === "PUT").length;
  assert.ok(puts <= 16, `${puts} tries`);
  assert.ok(asked.every((init) => init.redirect === "error"));
  d.close();
});

test("a download ends when the relay sends a few bytes at a time", async () => {
  const d = driver();
  const size = 1000;
  let have = 0;
  const asked = relay(() => {
    const range = `bytes ${have}-${have}/${size}`;
    have++;
    return new Response(new Uint8Array(1), { status: 206, headers: { "content-range": range } });
  });
  assert.deepEqual(await d.blob({ size }), { ok: true, bytes: new Uint8Array(17) });
  assert.ok(asked.length <= 17, `${asked.length} requests`);
  d.close();
});

test("a download goes on while the relay sends less than asked, as it may", async () => {
  const d = driver();
  const size = 5 * 1024 * 1024;
  const part = 256 * 1024;
  let have = 0;
  relay(() => {
    const range = `bytes ${have}-${have + part - 1}/${size}`;
    const body = new Uint8Array(part).fill((have / part) % 256);
    have += part;
    return new Response(body, { status: 206, headers: { "content-range": range } });
  });
  const answer = await d.blob({ size });
  assert.equal(answer.ok, true);
  assert.equal(answer.bytes?.length, size);
  assert.equal(answer.bytes?.[size - 1], 19);
  d.close();
});

test("a message over 6 MiB drops the connection before the engine gets it", async () => {
  const realSocket = globalThis.WebSocket;
  const sockets: FakeSocket[] = [];
  class FakeSocket {
    binaryType = "";
    readyState = 1;
    closed = false;
    onopen: (() => void) | null = null;
    onmessage: ((event: { data: unknown }) => void) | null = null;
    onclose: (() => void) | null = null;
    onerror: (() => void) | null = null;
    constructor() {
      sockets.push(this);
    }
    close() {
      this.closed = true;
    }
  }
  globalThis.WebSocket = FakeSocket as unknown as typeof WebSocket;
  try {
    const d = driver();
    d.connect();
    await new Promise((resolve) => setTimeout(resolve, 1));
    const socket = sockets[0];
    assert.ok(socket);
    socket.onopen?.();
    socket.onmessage?.({ data: new ArrayBuffer(6 * 1024 * 1024) });
    assert.deepEqual(d.calls, ["connected", "received"]);
    socket.onmessage?.({ data: new ArrayBuffer(6 * 1024 * 1024 + 1) });
    assert.deepEqual(d.calls, ["connected", "received", "closed"]);
    assert.ok(socket.closed);
    d.close();
  } finally {
    globalThis.WebSocket = realSocket;
  }
});

const part = { kind: "putPart", offset: 0, size: 10, bytes: new Uint8Array(4) };

test("the parts of an attachment go and come with their place in the blob", async () => {
  const d = driver();
  const asked = relay((init) =>
    init.method === "PUT"
      ? new Response(null, { status: 202 })
      : new Response(null, { status: 200, headers: { "content-range": "bytes 0-3/10" } }),
  );
  // After a 202, `HEAD` says how much is stored.
  assert.deepEqual(await d.blob(part), { ok: true, stored: 4 });
  assert.equal(new Headers(asked[0]?.headers).get("content-range"), "bytes 0-3/10");
  assert.equal(asked[1]?.method, "HEAD");
  assert.deepEqual(await d.blob({ kind: "head" }), { ok: true, stored: 4, size: 10 });
  relay(() => new Response(null, { status: 200, headers: { "content-range": "bytes */10" } }));
  assert.deepEqual(await d.blob({ kind: "head" }), { ok: true, stored: 0, size: 10 });
  relay(() => new Response(null, { status: 200 }));
  assert.deepEqual(await d.blob(part), { ok: true, stored: 10 });

  relay(
    () =>
      new Response(new Uint8Array(3), {
        status: 206,
        headers: { "content-range": "bytes 4-6/10" },
      }),
  );
  assert.deepEqual(await d.blob({ kind: "getPart", offset: 4, length: 5, size: 10 }), {
    ok: true,
    bytes: new Uint8Array(3),
    size: 10,
  });
  // More than asked, another place, or a body of another length.
  for (const range of ["bytes 4-9/10", "bytes 3-6/10", "bytes 4-5/10", "bytes 4-6/6", ""]) {
    relay(
      () => new Response(new Uint8Array(3), { status: 206, headers: { "content-range": range } }),
    );
    assert.deepEqual(
      await d.blob({ kind: "getPart", offset: 4, length: 5, size: 10 }),
      { ok: false },
      range,
    );
  }
  d.close();
});

test("the body of a part is not read when the blob has another size", async () => {
  const d = driver();
  const body = endless(1024);
  relay(
    () => new Response(body.body, { status: 206, headers: { "content-range": "bytes 4-8/3000" } }),
  );
  assert.deepEqual(await d.blob({ kind: "getPart", offset: 4, length: 5, size: 10 }), {
    ok: true,
    bytes: new Uint8Array(0),
    size: 3000,
  });
  assert.ok(body.cancelled(), "the body was not cancelled");
  assert.ok(body.read() <= 1, `${body.read()} chunks read`);
  d.close();
});

test("a refusal reaches the host as the relay sent it, bounded", async () => {
  const d = driver();
  const body = new Uint8Array([1, 2, 3]);
  for (const request of [
    part,
    { kind: "getPart", offset: 0, length: 5, size: 5 },
    { kind: "delete" },
  ]) {
    relay(() => new Response(body, { status: 507 }));
    assert.deepEqual(await d.blob(request), { ok: false, refusal: body }, request.kind);
    relay(() => new Response(endless(1024).body, { status: 507 }));
    assert.deepEqual(await d.blob(request), { ok: false }, request.kind);
  }
  relay(() => new Response(null, { status: 404 }));
  assert.deepEqual(await d.blob({ kind: "head" }), { ok: false, missing: true });
  relay(() => new Response(null, { status: 202 }));
  assert.deepEqual(await d.blob({ kind: "delete" }), { ok: true, marked: true });
  relay(() => new Response(null, { status: 204 }));
  assert.deepEqual(await d.blob({ kind: "delete" }), { ok: true });
  d.close();
});

test("a request the relay never answers ends before `transferTimeout`", async () => {
  const d = driver(false, { transferTimeout: 200 });
  let stopped = 0;
  globalThis.fetch = ((_url: URL, init: RequestInit) =>
    new Promise((_, reject) => {
      init.signal?.addEventListener("abort", () => {
        stopped++;
        reject(init.signal?.reason);
      });
    })) as typeof fetch;
  const start = Date.now();
  // Keeps the process alive: the client's own timer does not.
  const alive = setInterval(() => {}, 50);
  for (const kind of ["head", "delete", "get"]) {
    assert.deepEqual(await d.blob({ kind, size: 10 }), { ok: false }, kind);
  }
  assert.deepEqual(await d.blob(part), { ok: false });
  clearInterval(alive);
  assert.equal(stopped, 4);
  assert.ok(Date.now() - start >= 4 * 170);
  // A body that never ends is stopped too.
  relay(
    (init) =>
      new Response(
        new ReadableStream({
          start: (c) => init.signal?.addEventListener("abort", () => c.error(init.signal?.reason)),
        }),
        { status: 206, headers: { "content-range": "bytes 0-9/10" } },
      ),
  );
  assert.deepEqual(await d.blob({ kind: "getPart", offset: 0, length: 10, size: 10 }), {
    ok: false,
  });
  // Of one that stops part way, the host gets what came, and that its time was up.
  relay(
    (init) =>
      new Response(
        new ReadableStream({
          start(c) {
            c.enqueue(new Uint8Array(3));
            init.signal?.addEventListener("abort", () => c.error(init.signal?.reason));
          },
        }),
        { status: 206, headers: { "content-range": "bytes 0-9/10" } },
      ),
  );
  assert.deepEqual(await d.blob({ kind: "getPart", offset: 0, length: 10, size: 10 }), {
    ok: true,
    bytes: new Uint8Array(3),
    size: 10,
    outOfTime: true,
  });
  d.close();
});

test("an empty answer to a part's request says the blob is empty", async () => {
  const d = driver();
  // A relay sends a blob of no bytes whole: a 200 with no `Content-Range`.
  relay(() => new Response(null, { status: 200 }));
  assert.deepEqual(await d.blob({ kind: "getPart", offset: 0, length: 10, size: 10 }), {
    ok: true,
    bytes: new Uint8Array(0),
    size: 0,
  });
  // One with bytes does not say which they are.
  relay(() => new Response(new Uint8Array(3), { status: 200 }));
  assert.deepEqual(await d.blob({ kind: "getPart", offset: 0, length: 10, size: 10 }), {
    ok: false,
  });
  const long = endless(1024);
  relay(() => new Response(long.body, { status: 200 }));
  assert.deepEqual(await d.blob({ kind: "getPart", offset: 0, length: 10, size: 10 }), {
    ok: false,
  });
  assert.ok(long.read() < 5, `${long.read()} chunks read`);
  d.close();
});
