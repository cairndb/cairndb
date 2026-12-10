/**
 * The changes between two live results a page was given, as the core computes them for a tab
 * whose live query a new leading tab started again (`liveChanges` of the wasm file).
 */
import assert from "node:assert/strict";
import { test } from "node:test";
import { createDatabase } from "../src/node.ts";
import type { RecordData } from "../src/protocol.ts";
import { importGlue } from "../src/wasm.ts";
import { wasmMissing } from "./wasm-available.ts";

function record(key: string, n: bigint): RecordData {
  return { key, values: { id: key, n }, inConflict: false };
}

test("the core gives the fewest moves, the changed records, and none for the same result", {
  skip: wasmMissing(),
}, async () => {
  // Opening a database loads the wasm module.
  await (await createDatabase({ name: "changes" })).close();
  const glue = await importGlue();
  const before = ["a", "b", "c", "d"].map((k) => record(k, 1n));
  assert.deepEqual(glue.liveChanges(before, before), []);
  // `a` moved to the end: one move, not four.
  const after = [record("b", 1n), record("c", 2n), record("d", 1n), record("e", 1n)];
  after.push(record("a", 1n));
  const changes = glue.liveChanges(before, after);
  assert.deepEqual(
    changes.map((c) => c.type),
    ["added", "moved", "changed"],
  );
  assert.deepEqual(changes[1], { type: "moved", key: "a", from: 0, to: 4 });
  // Added and changed records are the ones given, not copies read back.
  const added = changes[0];
  assert.ok(added?.type === "added" && added.record === after[3]);
  const changed = changes[2];
  assert.ok(changed?.type === "changed" && changed.record === after[1]);
  // A record whose conflicts changed is changed too.
  const conflicted: RecordData = {
    ...record("a", 1n),
    inConflict: true,
    conflicts: {
      fields: {
        n: {
          base: 0n,
          provisional: 1n,
          versions: [
            {
              value: 1n,
              author: undefined,
              device: "0".repeat(32),
              time: 5,
              write: { device: "0".repeat(32), number: 1 },
            },
          ],
        },
      },
    },
  };
  assert.deepEqual(
    glue.liveChanges([record("a", 1n)], [conflicted]).map((c) => c.type),
    ["changed"],
  );
  assert.deepEqual(glue.liveChanges([conflicted], [conflicted]), []);
  assert.throws(
    () => glue.liveChanges([{ key: 1 } as never], []),
    (e: { code?: string; message?: string }) =>
      e.code === "invalidValue" && /key/.test(e.message ?? ""),
  );
});
