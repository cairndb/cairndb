/** Local-only collections in Node: they never sync, and exports include them. */
import assert from "node:assert/strict";
import { describe, test } from "node:test";
import { createTestDatabase, sync } from "../src/testing-node.ts";
import { exportText } from "./shop.ts";
import { wasmMissing } from "./wasm-available.ts";

const skip = wasmMissing();

describe("local-only collections", { skip }, () => {
  test("their records never sync, and exports include them", async () => {
    const collections = {
      notes: { schema: { primaryKey: "id", fields: { id: { type: "string" } } } },
      drafts: { schema: { primaryKey: "id", local: true, fields: { id: { type: "string" } } } },
    } as const;
    const a = await createTestDatabase({ device: "A", collections });
    const b = await createTestDatabase({ device: "B", collections });
    await a.collections.notes.insert({ id: "shared" });
    await a.collections.drafts.insert({ id: "mine" });
    await sync(a, b);
    assert.ok(await b.collections.notes.get("shared"));
    assert.equal(await b.collections.drafts.get("mine"), undefined);
    assert.ok(await a.collections.drafts.get("mine"));
    assert.match(await exportText(a.export()), /"collection":"drafts","key":"mine"/);
    await a.close();
    await b.close();
  });
});
