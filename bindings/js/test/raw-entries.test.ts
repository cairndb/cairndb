/** The raw change log of `cairndb/testing` serves test databases only. */
import assert from "node:assert/strict";
import { join } from "node:path";
import { describe, test } from "node:test";
import { createDatabase, NotSupportedError } from "../src/node.ts";
import { applyEntries, createTestDatabase, entries } from "../src/testing-node.ts";
import { shop } from "./shop.ts";
import { tempDir } from "./temp-dir.ts";
import { wasmMissing } from "./wasm-available.ts";

describe("raw entries", { skip: wasmMissing() }, () => {
  test("an app's own database neither gives nor takes raw change log entries", async () => {
    const test = await createTestDatabase({ collections: shop });
    const list = await entries(test);
    const db = await createDatabase({ name: "raw-entries", collections: shop });
    await assert.rejects(entries(db), NotSupportedError);
    await assert.rejects(applyEntries(db, list), NotSupportedError);
    await db.close();
    await test.close();
  });

  test("an app's database file opened as a test database refuses them too", async () => {
    const path = join(tempDir(), "app.cairndb");
    const app = await createDatabase({ name: "app", path, collections: shop });
    await app.close();
    const opened = await createTestDatabase({
      name: "app",
      storage: "file",
      path,
      collections: shop,
    });
    await assert.rejects(entries(opened), NotSupportedError);
    await opened.close();
    const fresh = await createTestDatabase({
      name: "fresh",
      storage: "file",
      path: join(tempDir(), "fresh.cairndb"),
      collections: shop,
    });
    assert.ok(Array.isArray(await entries(fresh)));
    await fresh.close();
  });
});
