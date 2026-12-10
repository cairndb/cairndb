/** The package has the one version of every CairnDB package (ADR 0004), and needs that `cairndb`. */
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

const read = (path: string) => JSON.parse(readFileSync(new URL(path, import.meta.url), "utf8"));

test("the version is cairndb's, and so is the cairndb it needs", () => {
  const react = read("../package.json");
  const cairndb = read("../../../bindings/js/package.json");
  assert.equal(react.version, cairndb.version);
  assert.equal(react.peerDependencies.cairndb, cairndb.version);
});
