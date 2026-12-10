/**
 * The spec's storage vectors through the JavaScript API in Node. The browser runs the same
 * vectors in `browser-test/storage-vectors.spec.ts`.
 */
import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import {
  applyEntries,
  checkDerivedTables,
  createTestDatabase,
  deviceId,
  entries,
  setTime,
} from "../src/testing-node.ts";
import { parseJson } from "./vectors/runner.ts";
import { runStorage } from "./vectors/storage.ts";
import { wasmMissing } from "./wasm-available.ts";

const folder = fileURLToPath(new URL("../../../spec/vectors/storage/", import.meta.url));

test("storage vectors", { skip: wasmMissing() }, async () => {
  const vectors = readdirSync(folder)
    .filter((f) => f.endsWith(".json"))
    .sort()
    .map((f) => parseJson(readFileSync(`${folder}${f}`, "utf8")) as never);
  const summary = await runStorage(
    {
      createTestDatabase: (options) => createTestDatabase(options),
      setTime,
      checkDerivedTables,
      deviceId,
      entries,
      applyEntries,
    },
    vectors,
  );
  console.log(
    `storage vectors: ${summary.files} files; passed ${summary.passed.length}, failed ${summary.failed.length}; ${summary.fileChecks} checks of the database file left to the Rust runner`,
  );
  assert.deepEqual(summary.failed, []);
  assert.equal(summary.passed.length, summary.files);
});
