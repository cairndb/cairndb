/** The engine's staged imports: each belongs to the session that began it. */
import assert from "node:assert/strict";
import { test } from "node:test";
import { Engine, type WasmDb } from "../src/engine.ts";

/** A wasm database that only numbers staged imports and records what it was asked. */
function fakeDb(calls: string[]): WasmDb {
  let next = 41;
  const db = {
    schemaVersion: () => 1,
    takeEvents: () => [],
    setQueryOptions: () => {},
    importBegin: () => {
      next += 1;
      return next;
    },
    importChunk: (n: number) => calls.push(`chunk ${n}`),
    importFinish: (n: number) => {
      calls.push(`finish ${n}`);
      return { records: 0, replaced: 0, skipped: 0 };
    },
    importAbort: (n: number) => calls.push(`abort ${n}`),
  };
  return db as unknown as WasmDb;
}

test("a staged import is used only by its session, and ends with it", () => {
  const calls: string[] = [];
  const engine = new Engine(
    () => fakeDb(calls),
    { name: "shop", development: false },
    () => {},
    () => {},
  );
  engine.handle("a", { op: "schemas", schemas: "[]" });
  const one = engine.handle("a", { op: "importBegin", onExisting: "fail" }) as number;
  const two = engine.handle("a", { op: "importBegin", onExisting: "skip" }) as number;
  const chunk = new Uint8Array([1]);

  assert.throws(
    () => engine.handle("b", { op: "importChunk", import: one, chunk }),
    (e: { code?: string }) => e.code === "invalidValue",
  );
  assert.throws(
    () => engine.handle("b", { op: "importFinish", import: one }),
    (e: { code?: string }) => e.code === "invalidValue",
  );
  engine.handle("a", { op: "importChunk", import: one, chunk });
  engine.handle("a", { op: "importFinish", import: one });
  // Ended: the number is no longer the session's.
  assert.throws(
    () => engine.handle("a", { op: "importChunk", import: one, chunk }),
    (e: { code?: string }) => e.code === "invalidValue",
  );
  // A session that closes drops its imports under way.
  engine.dropSession("a");
  assert.deepEqual(calls, [`chunk ${one}`, `finish ${one}`, `abort ${two}`]);
});
