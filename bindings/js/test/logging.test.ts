/** The log callback in Node (`spec/data-model.md` section 13). */
import assert from "node:assert/strict";
import { describe, test } from "node:test";
import { createDatabase, InvalidValueError, type LogEntry } from "../src/node.ts";
import { shop } from "./shop.ts";
import { wasmMissing } from "./wasm-available.ts";

const skip = wasmMissing();

describe("logging", { skip }, () => {
  test("entries reach the callback up to its level", async () => {
    const debug: LogEntry[] = [];
    const info: LogEntry[] = [];
    const a = await createDatabase({
      name: "logged",
      collections: shop,
      log: { level: "debug", callback: (e) => debug.push(e) },
    });
    const b = await createDatabase({
      name: "logged",
      collections: shop,
      log: { callback: (e) => info.push(e) },
    });
    await a.collections.products.insert({ id: "secret-key", name: "x" });
    await b.collections.products.insert({ id: "secret-key", name: "x" });
    const committed = debug.find((e) => e.event === "committed");
    assert.ok(committed);
    assert.equal(committed.level, "debug");
    assert.equal(committed.database, "logged");
    assert.ok(info.some((e) => e.event === "schemaMoved"));
    assert.ok(info.every((e) => e.level !== "debug"));
    for (const entry of [...debug, ...info]) assert.doesNotMatch(entry.message, /secret-key/);
    await assert.rejects(
      createDatabase({ name: "x", log: { level: "loud" as never, callback: () => {} } }),
      InvalidValueError,
    );
    await a.close();
    await b.close();
  });
});
