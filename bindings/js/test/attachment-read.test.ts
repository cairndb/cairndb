/** Reading an attachment over a stand-in engine: what a read that fails leaves behind. */
import assert from "node:assert/strict";
import { test } from "node:test";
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
