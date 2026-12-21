/**
 * The spec's attachment vectors through the JavaScript API in Node. The browser runs the same
 * vectors in `browser-test/attachment-vectors.spec.ts`.
 */
import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { attachments } from "../src/attachments-setup.ts";
import {
  applyEntries,
  checkDerivedTables,
  createTestDatabase,
  entries,
  setTime,
  sync,
} from "../src/testing-node.ts";
import { runAttachments } from "./vectors/attachments.ts";
import { wasmMissing } from "./wasm-available.ts";

const folder = fileURLToPath(new URL("../../../spec/vectors/attachments/", import.meta.url));

test("attachment vectors", { skip: wasmMissing() }, async () => {
  const vectors = readdirSync(folder)
    .filter((f) => f.endsWith(".json"))
    .sort()
    .map((f) => JSON.parse(readFileSync(`${folder}${f}`, "utf8")));
  const { passed, failed } = await runAttachments(
    {
      createTestDatabase: (options) =>
        createTestDatabase({ ...options, attachments: attachments() }),
      sync,
      setTime,
      checkDerivedTables,
      entries,
      applyEntries,
    },
    vectors,
  );
  console.log(`attachment vectors: ${vectors.length} files; passed ${passed.length}`);
  assert.deepEqual(failed, []);
  assert.ok(passed.length >= 12);
});
