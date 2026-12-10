/**
 * The spec's query and merge vectors through the JavaScript API in Node. The browser runs the
 * same vectors in `browser-test/vectors.spec.ts`.
 */
import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import {
  checkDerivedTables,
  createTestDatabase,
  explain,
  setTime,
  sync,
} from "../src/testing-node.ts";
import { type Api, parseJson, runAll, testFail, testMax, testNone } from "./vectors/runner.ts";
import { wasmMissing } from "./wasm-available.ts";

type Obj = { [key: string]: unknown };

const vectors = fileURLToPath(new URL("../../../spec/vectors/", import.meta.url));

function load(dir: string): Obj[] {
  return readdirSync(dir)
    .filter((f) => f.endsWith(".json"))
    .sort()
    .map((f) => parseJson(readFileSync(`${dir}/${f}`, "utf8")) as Obj);
}

const api: Api = {
  createTestDatabase: (options) => createTestDatabase(options),
  sync,
  setTime,
  checkDerivedTables,
  explain,
  rules: { "test.max": testMax, "test.fail": testFail, "test.none": testNone },
};

test("query vectors", { skip: wasmMissing() }, async () => {
  const datasets = new Map(
    load(`${vectors}query/datasets`).map((d) => [d.name as string, d as never]),
  );
  const summary = await runAll(api, "query", load(`${vectors}query`) as never, datasets);
  console.log(
    `query vectors: ${summary.files} files; passed ${summary.passed.length}, live delivered ${summary.live.length}, failed ${summary.failed.length}`,
  );
  assert.deepEqual(summary.failed, []);
  assert.equal(summary.passed.length + summary.live.length, summary.files);
});

test("merge vectors", { skip: wasmMissing() }, async () => {
  const summary = await runAll(api, "merge", load(`${vectors}merge`) as never);
  const migrations = summary.passed.filter((id) => id.startsWith("migrate-")).length;
  assert.equal(migrations, 24, "every migrate vector passes");
  console.log(
    `merge vectors: ${summary.files} files; passed ${summary.passed.length} (migrate ${migrations}), skipped: text ${summary.text.length}; failed ${summary.failed.length}`,
  );
  assert.deepEqual(summary.failed, []);
  assert.equal(summary.passed.length + summary.text.length, summary.files);
});
