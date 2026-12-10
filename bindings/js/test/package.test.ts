/** What the package gives apps, and what it keeps to itself. */
import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import { test } from "node:test";
import * as browser from "../src/browser.ts";
import * as node from "../src/node.ts";
import * as testingBrowser from "../src/testing-browser.ts";
import * as testingNode from "../src/testing-node.ts";
import { wasmMissing } from "./wasm-available.ts";

/** The values `cairndb` exports, on every platform. */
const API = [
  "CairnDBError",
  "Collection",
  "CounterOverflowError",
  "CountQuery",
  "createDatabase",
  "Database",
  "DatabaseClosedError",
  "DatabaseLockedError",
  "deleteDatabase",
  "ExistsError",
  "FindOneQuery",
  "FindQuery",
  "FormatTooNewError",
  "InvalidEncodingError",
  "InvalidQueryError",
  "InvalidSchemaError",
  "InvalidValueError",
  "KeyUnavailableError",
  "MigrationFailedError",
  "NoConflictError",
  "NoIndexError",
  "NotFoundError",
  "NotSupportedError",
  "RequiredError",
  "SchemaChangeNotAllowedError",
  "SchemaMismatchError",
  "SchemaTooOldError",
  "StorageError",
  "StorageFullError",
  "UnsupportedSuiteError",
  "VERSION",
  "WriteIdReusedError",
  "WrongKeyError",
].sort();

/** The values `cairndb/testing` exports, on every platform. */
const TESTING = [
  "applyEntries",
  "checkDerivedTables",
  "createTestDatabase",
  "deviceId",
  "entries",
  "explain",
  "setTime",
  "sync",
].sort();

test("the package exports the API and nothing of its insides", () => {
  assert.deepEqual(Object.keys(node).sort(), API);
  assert.deepEqual(Object.keys(browser).sort(), API);
  assert.deepEqual(Object.keys(testingNode).sort(), TESTING);
  assert.deepEqual(Object.keys(testingBrowser).sort(), TESTING);
});

test("no module relies on an import for its side effects", () => {
  // The package tells bundlers it has none (`"sideEffects": false`), so they drop such imports.
  const folder = new URL("../src/", import.meta.url);
  for (const file of readdirSync(folder).filter((f) => f.endsWith(".ts"))) {
    const text = readFileSync(new URL(file, folder), "utf8");
    assert.doesNotMatch(text, /^import\s+["']/m, `${file} has an import with no names`);
  }
  const manifest = JSON.parse(readFileSync(new URL("../package.json", import.meta.url), "utf8"));
  assert.equal(manifest.sideEffects, false);
});

test("a database's internal members are not reachable", { skip: wasmMissing() }, async () => {
  const db = await node.createDatabase({
    name: "inside",
    collections: { notes: { schema: { primaryKey: "id", fields: { id: { type: "string" } } } } },
  });
  for (const member of ["request", "write", "subscribe", "setSchemas"]) {
    assert.equal(member in db, false, member);
  }
  assert.equal("database" in db.collections.notes, false);
  await db.close();
});
