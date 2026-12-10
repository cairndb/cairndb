/**
 * Tests of the crate layer rules in check-crate-layers.ts.
 *
 * Run: node --test scripts/check-crate-layers.test.ts
 */
import assert from "node:assert/strict";
import { test } from "node:test";
import { type Crate, type Layer, layerProblems } from "./check-crate-layers.ts";

const layers: Layer[] = [
  { name: "core", crates: ["core"] },
  { name: "add-ons", ordered: true, crates: ["crypto", "sync"] },
  { name: "facade", crates: ["facade"] },
  { name: "bindings", crates: ["wasm", "ffi"] },
];

function crate(name: string, dependencies: string[] = [], hasReadme = true): Crate {
  return { name, dependencies, hasReadme };
}

const valid = [
  crate("core", ["serde_json"]),
  crate("crypto", ["core"]),
  crate("sync", ["core", "crypto"]),
  crate("facade", ["core", "crypto", "sync"]),
  crate("wasm", ["facade"]),
  crate("ffi", ["facade", "core"]),
];

function replaced(name: string, by: Crate): Crate[] {
  return valid.map((c) => (c.name === name ? by : c));
}

test("downward dependencies pass, an add-on included on an earlier add-on", () => {
  assert.deepEqual(layerProblems(layers, valid), []);
});

test("an add-on may not use a later add-on, or itself", () => {
  const problems = layerProblems(layers, replaced("crypto", crate("crypto", ["core", "sync"])));
  assert.equal(problems.length, 1);
  assert.match(problems[0] ?? "", /^crypto .* depends on sync /);
  assert.equal(layerProblems(layers, replaced("sync", crate("sync", ["sync"]))).length, 1);
});

test("crates beside each other in an unordered layer may not depend on each other", () => {
  const problems = layerProblems(layers, replaced("ffi", crate("ffi", ["wasm"])));
  assert.equal(problems.length, 1);
  assert.match(problems[0] ?? "", /^ffi .* depends on wasm /);
});

test("a crate may not depend upwards", () => {
  const problems = layerProblems(layers, replaced("core", crate("core", ["facade"])));
  assert.equal(problems.length, 1);
  assert.match(problems[0] ?? "", /^core .* depends on facade /);
});

test("a crate listed twice is reported", () => {
  const twice: Layer[] = [...layers, { name: "more", crates: ["core"] }];
  assert.ok(
    layerProblems(twice, valid).includes("core is listed twice in scripts/crate-layers.json"),
  );
});

test("every crate is listed, every listed crate exists, every crate has a README", () => {
  const problems = layerProblems(layers, [
    ...valid.filter((c) => c.name !== "ffi"),
    crate("relay", ["sync"]),
    crate("extra", [], false),
  ]);
  assert.deepEqual(problems.sort(), [
    "extra has no README.md",
    "extra is not listed in scripts/crate-layers.json",
    "ffi is listed in scripts/crate-layers.json but is not a workspace crate",
    "relay is not listed in scripts/crate-layers.json",
  ]);
});
