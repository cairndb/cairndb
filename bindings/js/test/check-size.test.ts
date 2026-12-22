/** The rules of `scripts/check-size.ts`, which keeps the package's download size in limits. */
import assert from "node:assert/strict";
import { test } from "node:test";
import { importsOf, overLimits } from "../scripts/check-size.ts";

test("a size at its limit passes, and one byte over is named with its limit", () => {
  const limits = { worker: { gzip: 100, brotli: 90 } };
  assert.deepEqual(overLimits({ worker: { gzip: 100, brotli: 90 } }, limits), []);
  assert.deepEqual(overLimits({ worker: { gzip: 101, brotli: 90 } }, limits), [
    "worker: 101 bytes with gzip, 1 over its limit of 100",
  ]);
  assert.deepEqual(overLimits({ worker: { gzip: 100, brotli: 95 } }, limits), [
    "worker: 95 bytes with brotli, 5 over its limit of 90",
  ]);
});

test("a part without a limit fails", () => {
  assert.deepEqual(overLimits({ worker: { gzip: 1, brotli: 1 } }, {}), [
    "worker: no limit in size-limits.json",
  ]);
});

test("imports are the module's own relative ones, not those in its comments", () => {
  const source = [
    'import { a } from "./a.js";',
    'import "./b.js";',
    "import {",
    "  c,",
    '} from "../c.js";',
    'export * from "./d.js";',
    'export { e } from "./e.js";',
    'import { readFileSync } from "node:fs";',
    ' * import { f } from "./f.js";',
    'export const g = "./g.js";',
    'const h = await import("./h.js");',
  ].join("\n");
  assert.deepEqual(importsOf(source), ["./a.js", "./b.js", "../c.js", "./d.js", "./e.js"]);
});
