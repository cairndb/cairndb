/** Quarantine in Node: received writes made under another schema are set aside. */
import assert from "node:assert/strict";
import { describe, test } from "node:test";
import type { DatabaseEvents, SchemaVersion } from "../src/node.ts";
import { checkDerivedTables, createTestDatabase, deviceId, sync } from "../src/testing-node.ts";
import { exportText } from "./shop.ts";
import { wasmMissing } from "./wasm-available.ts";

const skip = wasmMissing();

describe("quarantine", { skip }, () => {
  test("a move quarantines received writes made under another schema, and says so", async () => {
    const items = (origin: "string" | "integer"): SchemaVersion => ({
      version: 2,
      collections: {
        items: {
          primaryKey: "id",
          fields: {
            id: { type: "string" },
            name: { type: "string" },
            price: { type: "number" },
            origin: { type: origin },
          },
        },
      },
    });
    const v1: SchemaVersion = {
      version: 1,
      collections: {
        items: {
          primaryKey: "id",
          fields: { id: { type: "string" }, name: { type: "string" }, price: { type: "number" } },
        },
      },
    };
    // Two honest devices whose apps gave version 2 two different schemas.
    const a = await createTestDatabase({ device: "A", name: "qa", schemas: [v1, items("string")] });
    const b = await createTestDatabase({ device: "B", name: "qb", schemas: [v1] });
    await a.collection("items").insert({ id: "r1", name: "Tea", origin: "Assam" });
    await sync(a, b);
    // B, on version 1, takes it in, and writes after seeing it.
    assert.equal((await b.collection("items").get("r1"))?.name, "Tea");
    await b.collection("items").update("r1", { price: 2 });
    const before = await deviceId(b);
    const reports: DatabaseEvents["quarantine"][] = [];
    b.on("quarantine", (report) => reports.push(report));
    await b.addSchemaVersion(items("integer"));
    assert.deepEqual(reports, [{ version: 2, transactions: 2, own: true }]);
    assert.notEqual(await deviceId(b), before, "a new device id, as its own write was moved");
    assert.equal(await b.collection("items").get("r1"), undefined);
    // An export has what the database shows, and says how much that leaves out. What a schema
    // change set aside cannot go in, asked for or not.
    for (const setAside of [false, true]) {
      const stream = b.export({ setAside });
      const header = JSON.parse((await exportText(stream)).split("\n")[0] ?? "");
      assert.equal(header.setAside, 2);
      assert.deepEqual(await stream.report, { records: 0, setAside: 2 });
    }
    const whole = a.export();
    assert.doesNotMatch(await exportText(whole), /setAside/);
    assert.deepEqual(await whole.report, { records: 1, setAside: 0 });
    await checkDerivedTables(b);
    await a.close();
    await b.close();
  });
});
