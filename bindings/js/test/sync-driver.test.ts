/**
 * The sync driver against a stand-in host and relay: the recovery words of a `create` whose
 * start fails, blob transfers from a relay that sends too much, other bytes, redirects or
 * keeps an upload or a download going, and a message over the limit.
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
  method: "PUT" | "GET" | "DELETE";
  bytes?: Uint8Array;
  size?: number;
}

type Answer = { ok: boolean; bytes?: Uint8Array };

/** A driver over a stand-in host whose `start` can fail; its blob answers and events. */
function driver(startFails = false) {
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
    { relay: "https://relay.example.org", build: { glue: "", wasm: "" } },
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
        method: "GET",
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

/** A body of `chunks` chunks of 64 KiB; how many were read. */
function endless(chunks: number): { body: ReadableStream<Uint8Array>; read: () => number } {
  let read = 0;
  const body = new ReadableStream<Uint8Array>({
    pull(controller) {
      if (read === chunks) return controller.close();
      read++;
      controller.enqueue(new Uint8Array(64 * 1024));
    },
  });
  return { body, read: () => read };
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
  assert.deepEqual(await d.blob({ size: 10 }), { ok: false });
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
    assert.deepEqual(await d.blob({ size: 10 }), { ok: false }, range);
  }
  // A whole answer to a range is too much once part of it came.
  relay(() => new Response(new Uint8Array(10), { status: 200 }));
  assert.deepEqual(await d.blob({ size: 11 }), { ok: false });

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
  assert.deepEqual(await d.blob({ method: "PUT", bytes: new Uint8Array(size) }), { ok: false });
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
  assert.deepEqual(await d.blob({ size }), { ok: false });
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
