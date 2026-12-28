/** Transfers and moves to R2 (`worker/blobs.js`, `worker/moves.js`) with a relay of the test's. */
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { blobRequest } from "../worker/blobs.js";
import { loadRules } from "../worker/http.js";
import { RefusedUploads, Transfers } from "../worker/memory.js";
import { moveAttachments } from "../worker/moves.js";
import { code, initSync } from "../worker/pkg/cairndb_relay_cloudflare.js";

const wasm = new URL("../worker/pkg/cairndb_relay_cloudflare_bg.wasm", import.meta.url);
initSync({ module: readFileSync(fileURLToPath(wasm)) });
loadRules();

/** As the platform's: a write waits until its bytes are read, and ends when the stream is aborted. */
class FixedLengthStream {
  readable: ReadableStream;
  writable: WritableStream;

  constructor(_length: number) {
    let out: ReadableStreamDefaultController;
    let wanted = () => {};
    this.readable = new ReadableStream(
      {
        start: (controller) => {
          out = controller;
        },
        pull: () => wanted(),
      },
      { highWaterMark: 0 },
    );
    this.writable = new WritableStream({
      write: (bytes, { signal }) =>
        new Promise((resolve, reject) => {
          signal.addEventListener("abort", () => reject(signal.reason));
          wanted = () => {
            wanted = () => {};
            out.enqueue(bytes);
            resolve();
          };
        }),
      close: () => out.close(),
      abort: (reason) => out.error(reason),
    });
  }
}
Object.assign(globalThis, { FixedLengthStream });
// An answer holds the stream it was given, so nobody else can cancel it.
ReadableStream.prototype.cancel = () => Promise.reject(new TypeError("locked"));

const PART = 4 << 20;

/** The Worker's object as a blob request sees it, with `relay` in the relay's place. */
function objectWith(relay: Record<string, unknown>, env: Record<string, unknown> = {}) {
  const waiting: Promise<unknown>[] = [];
  return {
    env,
    waiting,
    transfers: new Transfers(8),
    refusedUploads: new RefusedUploads(),
    ctx: { waitUntil: (promise: Promise<unknown>) => waiting.push(promise) },
    run: (event: (relay: unknown) => unknown) => event(relay),
    plan: async () => {},
  };
}

function ask(object: unknown, method: string, headers = {}, body?: ReadableStream) {
  const token = Buffer.alloc(32, 7).toString("base64url");
  const request = new Request("http://x/", {
    method,
    headers: { authorization: `Bearer ${token}`, ...headers },
    body,
    duplex: "half",
  } as RequestInit);
  const url = new URL(request.url);
  return blobRequest(object, request, url, 1, "09".repeat(16), "00".repeat(32));
}

test("a download that is not read ends, and only then gives its memory back", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout", "Date"] });
  const object = objectWith({ get_blob: () => [PART, new Uint8Array(PART)] });
  const answers = [await ask(object, "GET"), await ask(object, "GET")];
  await assert.rejects(ask(object, "GET"), "a session has two transfers");
  t.mock.timers.tick(255_000);
  await new Promise(setImmediate);
  await assert.rejects(ask(object, "GET"), "still in time: 4 MiB at 16 KiB a second");
  t.mock.timers.tick(2_000);
  await Promise.all(object.waiting);
  assert.equal((await ask(object, "GET")).status, 200);
  for (const answer of answers) await assert.rejects(answer.arrayBuffer());
});

test("a body that goes on past its end is refused however it is cut", async () => {
  for (const pieces of [[10], [5, 5], [2, 3, 5]]) {
    let stored = 0;
    const object = objectWith({
      start_upload: () => undefined,
      put_blob: () => {
        stored += 1;
        return 5;
      },
    });
    const body = new ReadableStream({
      start(to) {
        for (const length of pieces) to.enqueue(new Uint8Array(length));
        to.close();
      },
    });
    const refused = ask(object, "PUT", { "content-range": "bytes 0-4/5" }, body);
    await assert.rejects(refused, (error) => error === code("malformed"));
    assert.equal(stored, 0, `${pieces}`);
  }
});

test("an upload whose end does not come is whole all the same", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout", "Date"] });
  let stored = 0;
  const object = objectWith({
    start_upload: () => undefined,
    put_blob: () => {
      stored += 1;
      return 5;
    },
  });
  const body = new ReadableStream({ start: (to) => to.enqueue(new Uint8Array(5)) });
  const answer = ask(object, "PUT", { "content-range": "bytes 0-4/5" }, body);
  await new Promise(setImmediate);
  t.mock.timers.tick(60_000);
  assert.equal((await answer).status, 200);
  assert.equal(stored, 1);
});

test("refused uploads take no place among the transfers", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout", "Date"] });
  const object = objectWith({
    start_upload: () => {
      throw code("unauthenticated");
    },
    get_blob: () => [3, new Uint8Array(3)],
  });
  // They send nothing more, and never end.
  const slow = Array.from({ length: 10 }, () =>
    ask(object, "PUT", { "content-range": "bytes 0-4/5" }, new ReadableStream()).catch((e) => e),
  );
  await new Promise(setImmediate);
  assert.equal((await ask(object, "GET")).status, 200);
  t.mock.timers.tick(15_000);
  for (const answer of await Promise.all(slow)) assert.equal(answer, code("unauthenticated"));
});

test("a file that R2 does not delete is left for the next time", async (t) => {
  t.mock.method(console, "warn", () => {});
  const names = ["a", "b", "c"];
  let calls = 0;
  let left = 3;
  const relay = {
    // Of a move that was cut off.
    remove_moved_bytes: () => {
      left -= 1;
      return left > 0;
    },
    start_move: () => undefined,
    // The one after `after` by name, or else the first, as the relay gives them.
    object_to_delete: (after: string) => names.find((name) => name > after) ?? names[0],
    object_deleted: (name: string) => names.splice(names.indexOf(name), 1),
  };
  const files = {
    delete: async (name: string) => {
      calls += 1;
      assert.ok(calls < 20, "it goes on for ever");
      if (name !== "b") throw new Error("not now");
    },
  };
  await moveAttachments(objectWith(relay, { CONTENT: files }));
  assert.deepEqual(names, ["a", "c"]);
  assert.equal(left, 0);
  assert.equal(calls, 3);
});
