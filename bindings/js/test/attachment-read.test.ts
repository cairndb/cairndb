/** Reading an attachment over a stand-in engine: what a read that fails leaves behind. */
import assert from "node:assert/strict";
import { test } from "node:test";
import { setFlagsFromString } from "node:v8";
import { runInNewContext } from "node:vm";
import { Downloads, readAttachment } from "../src/attachment-read.ts";
import { AttachmentUnavailableError } from "../src/errors.ts";
import type { DatabaseInternals } from "../src/internals.ts";

const name = { collection: "items", key: "k1", id: "photo" };

/** A database whose engine fails at `op`, and what it was asked, by operation and handle. */
function failingAt(op: string) {
  const asked: { op: string; handle: string }[] = [];
  const database = {
    downloads: new Downloads(),
    async request(request: { op: string; handle: string }) {
      asked.push({ op: request.op, handle: request.handle });
      if (request.op === op) throw new Error("no answer in time");
      return { type: "image/png" };
    },
  } as unknown as DatabaseInternals;
  return { database, asked };
}

test("a read that fails ends what the engine may have opened", async () => {
  for (const op of ["attachmentOpen", "attachmentNext"]) {
    const { database, asked } = failingAt(op);
    await assert.rejects(readAttachment(database, name, { as: "blob" }), /no answer in time/);
    const handle = asked[0]?.handle;
    assert.deepEqual(asked.at(-1), { op: "attachmentEnd", handle }, op);
    assert.equal(asked.filter((a) => a.op === "attachmentEnd").length, 1, op);
  }
});

test("a read stopped with an error of CairnDB as the reason ends what the engine opened", async () => {
  const stop = new AbortController();
  const reason = new AttachmentUnavailableError(
    "attachmentUnavailable",
    "downloading: the content is on its way",
  );
  assert.equal(reason.reason, "downloading");
  const asked: string[] = [];
  const database = {
    downloads: new Downloads(),
    async request({ op }: { op: string }) {
      asked.push(op);
      stop.abort(reason);
      return { type: "image/png" };
    },
  } as unknown as DatabaseInternals;
  await assert.rejects(
    readAttachment(database, name, { signal: stop.signal }),
    (error) => error === reason,
  );
  assert.deepEqual(asked, ["attachmentOpen", "attachmentEnd"]);
});

/** Runs the garbage collector, and what it calls. */
async function collect(): Promise<void> {
  setFlagsFromString("--expose-gc");
  const gc = runInNewContext("gc") as () => void;
  gc();
  await new Promise((resolve) => setTimeout(resolve, 10));
}

test("a stream the app lets go without ending it ends in the engine", async () => {
  // A signal the app keeps does not keep the stream.
  const kept = new AbortController();
  for (const options of [{}, { signal: kept.signal }]) {
    const { database, asked } = failingAt("none");
    // In a function of its own, so that nothing here holds the stream.
    await (async () => {
      await readAttachment(database, name, options);
    })();
    const end = Date.now() + 10_000;
    while (asked.at(-1)?.op !== "attachmentEnd" && Date.now() < end) await collect();
    assert.deepEqual(asked.at(-1), { op: "attachmentEnd", handle: asked[0]?.handle });
  }
  kept.abort();
});

/** A database with a content of `pieces` bytes, given one at a time, and what it was asked. */
function pieces(count: number) {
  const asked: string[] = [];
  let given = 0;
  const database = {
    downloads: new Downloads(),
    async request({ op }: { op: string }) {
      asked.push(op);
      if (op !== "attachmentNext") return { type: "image/png" };
      await collect();
      given++;
      return { bytes: new Uint8Array([given]), done: given === count };
    },
  } as unknown as DatabaseInternals;
  return { database, asked };
}

test("the garbage collector never ends a stream that is read", async () => {
  const signal = new AbortController().signal;
  const whole = [1, 2, 3, 4, 5];
  const read = ["attachmentOpen", ...whole.map(() => "attachmentNext")];

  // Only the reader is held, also while no read is under way.
  const byReader = pieces(whole.length);
  const reader = await (async () => {
    const stream = await readAttachment(byReader.database, name, { signal });
    return (stream as ReadableStream<Uint8Array>).getReader();
  })();
  const got: number[] = [];
  for (;;) {
    for (let n = 0; n < 3; n++) await collect();
    const { done, value } = await reader.read();
    if (done) break;
    got.push(...value);
  }
  assert.deepEqual(got, whole);
  assert.deepEqual(byReader.asked, read);

  // Nothing is held but the promise of a pipe, whose sink takes its time.
  const byPipe = pieces(whole.length);
  const sunk: number[] = [];
  await (async () => {
    const stream = await readAttachment(byPipe.database, name, { signal });
    return (stream as ReadableStream<Uint8Array>).pipeTo(
      new WritableStream({
        async write(bytes) {
          for (let n = 0; n < 3; n++) await collect();
          sunk.push(...bytes);
        },
      }),
    );
  })();
  assert.deepEqual(sunk, whole);
  assert.deepEqual(byPipe.asked, read);
});

test("a stream that is read fails when its signal is aborted", async () => {
  const stop = new AbortController();
  const { database, asked } = pieces(5);
  const stream = (await readAttachment(database, name, {
    signal: stop.signal,
  })) as ReadableStream<Uint8Array>;
  const reader = stream.getReader();
  await reader.read();
  await collect();
  stop.abort(new Error("enough"));
  await assert.rejects(reader.read(), /enough/);
  assert.equal(asked.at(-1), "attachmentEnd");
});
