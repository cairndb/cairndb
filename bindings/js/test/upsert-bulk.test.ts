/** Upserts and bulk writes in Node. */
import assert from "node:assert/strict";
import { describe, test } from "node:test";
import { createDatabase, ExistsError, InvalidValueError, NotFoundError } from "../src/node.ts";
import { shop } from "./shop.ts";
import { wasmMissing } from "./wasm-available.ts";

const skip = wasmMissing();

describe("upsert and bulk writes", { skip }, () => {
  test("upsert inserts, then changes only the fields it gives", async () => {
    const db = await createDatabase({ name: "upsert", collections: shop });
    assert.equal(await db.collections.products.upsert({ id: "tea", name: "Tea", price: 4 }), "tea");
    assert.equal(await db.collections.products.upsert({ id: "tea", price: 5 }), "tea");
    const tea = await db.collections.products.get("tea");
    assert.equal(tea?.name, "Tea");
    assert.equal(tea?.price, 5);
    // TypeScript refuses an upsert with no key too.
    await assert.rejects(
      db.collections.products.upsert({ name: "no key" } as never),
      InvalidValueError,
    );
    await assert.rejects(db.collections.products.upsert({ id: "tea", sold: 3 }), InvalidValueError);
    await db.close();
  });

  test("bulk writes give one result per item and store the others", async () => {
    const db = await createDatabase({ name: "bulk", collections: shop });
    const inserted = await db.collections.products.bulkInsert([
      { id: "a", name: "A" },
      { id: "b" } as never,
      { id: "a", name: "again" },
      { id: "c", name: "C" },
    ]);
    assert.deepEqual(
      inserted.map((r) => (r.ok ? r.key : r.error.code)),
      ["a", "required", "exists", "c"],
    );
    const failed = inserted[2];
    assert.ok(failed && !failed.ok && failed.error instanceof ExistsError);
    assert.equal(await db.collections.products.count().exec(), 2);

    const upserted = await db.collections.products.bulkUpsert([
      { id: "a", price: 1 },
      { id: "d", name: "D" },
    ]);
    assert.deepEqual(
      upserted.map((r) => r.ok),
      [true, true],
    );
    assert.equal((await db.collections.products.get("a"))?.name, "A");

    const deleted = await db.collections.products.bulkDelete(["a", "zzz", "d"]);
    assert.deepEqual(
      deleted.map((r) => (r.ok ? r.key : r.error.code)),
      ["a", "notFound", "d"],
    );
    const missing = deleted[1];
    assert.ok(missing && !missing.ok && missing.error instanceof NotFoundError);
    assert.deepEqual(
      (await db.collections.products.find().exec()).map((r) => r.id),
      ["c"],
    );

    // Inside a transaction, an item left out does not stop the others from committing.
    const [key, items] = await db.transaction((tx) => {
      tx.products.upsert({ id: "e", name: "E" });
      tx.products.bulkInsert([
        { id: "c", name: "dup" },
        { id: "f", name: "F" },
      ]);
    });
    assert.equal(key, "e");
    assert.ok(Array.isArray(items));
    assert.deepEqual(
      items.map((r) => r.ok),
      [false, true],
    );
    assert.equal(await db.collections.products.count().exec(), 3);
    await db.close();
  });
});
