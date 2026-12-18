/** Export and import in Node (`spec/data-model.md` section 12). */
import assert from "node:assert/strict";
import { describe, test } from "node:test";
import { createDatabase, ExistsError, FormatTooNewError, InvalidValueError } from "../src/node.ts";
import { createTestDatabase, sync } from "../src/testing-node.ts";
import { exportText, shop } from "./shop.ts";
import { wasmMissing } from "./wasm-available.ts";

const skip = wasmMissing();

describe("export and import", { skip }, () => {
  test("an export imports into a new database and exports the same again", async () => {
    const db = await createDatabase({ name: "shop", collections: shop });
    await db.collections.products.insert({
      id: "tea",
      name: "Tea",
      price: 4.5,
      stock: 9_007_199_254_740_993n,
      revenue: "12.50",
      tags: ["green"],
      photo: new Uint8Array([1, 2, 3]),
      size: { w: 2n, h: 3n },
    });
    await db.collections.products.add("tea", "sold", 7);
    await db.collections.products.insert({ id: "cup", name: "Cup" });
    const exported = await exportText(db.export());
    const lines = exported.split("\n");
    assert.equal(
      lines[0],
      '{"cairndbExport":1,"collections":["products"],"database":"shop","schemaVersion":1}',
    );
    assert.equal(lines.length, 4);
    assert.equal(lines[3], "");
    assert.match(exported, /"stock":9007199254740993/);
    assert.match(exported, /"revenue":"12.50"/);

    const copy = await createDatabase({ name: "shop", collections: shop });
    assert.deepEqual(await copy.import(exported), { records: 2 });
    assert.equal(await exportText(copy.export()), exported);
    assert.equal((await copy.collections.products.get("tea"))?.stock, 9_007_199_254_740_993n);

    // Chosen collections; an unknown one fails the stream.
    assert.equal(
      await exportText(db.export({ collections: [] })),
      `${lines[0]?.replace('"products"', "")}\n`,
    );
    await assert.rejects(exportText(db.export({ collections: ["nope"] })), InvalidValueError);
    await db.close();
    await copy.close();
  });

  test("large exports come in chunks, and imports read streams and iterables", async () => {
    const db = await createDatabase({ name: "big", collections: shop });
    const records = Array.from({ length: 3000 }, (_, i) => ({
      id: `p${String(i).padStart(5, "0")}`,
      name: `product number ${i} with a name long enough to fill the export quickly`,
    }));
    const results = await db.collections.products.bulkInsert(records);
    assert.ok(results.every((r) => r.ok));
    const chunks: Uint8Array[] = [];
    for await (const chunk of db.export()) chunks.push(chunk);
    assert.ok(chunks.length > 1, `${chunks.length} chunk`);
    const exported = new TextDecoder().decode(Buffer.concat(chunks));

    // A stream of bytes cut anywhere, even inside a character.
    const bytes = new TextEncoder().encode(exported);
    const stream = new ReadableStream<Uint8Array>({
      start(controller) {
        for (let i = 0; i < bytes.length; i += 4097)
          controller.enqueue(bytes.subarray(i, i + 4097));
        controller.close();
      },
    });
    const fromStream = await createDatabase({ name: "big", collections: shop });
    assert.deepEqual(await fromStream.import(stream), { records: 3000 });

    async function* pieces(): AsyncIterable<string> {
      for (const line of exported.split("\n")) if (line) yield `${line}\n`;
    }
    const fromIterable = await createDatabase({ name: "big", collections: shop });
    assert.deepEqual(await fromIterable.import(pieces()), { records: 3000 });
    assert.equal(await exportText(fromIterable.export()), exported);
    for (const d of [db, fromStream, fromIterable]) await d.close();
  });

  test("`conflicts: true` adds each record's conflicts, which an import ignores", async () => {
    const notes = {
      notes: {
        schema: { primaryKey: "id", fields: { id: { type: "string" }, text: { type: "string" } } },
      },
    } as const;
    const a = await createTestDatabase({ device: "A", collections: notes });
    const b = await createTestDatabase({ device: "B", collections: notes });
    await a.collections.notes.insert({ id: "n1", text: "Hello" });
    await a.collections.notes.insert({ id: "n2", text: "Calm" });
    await sync(a, b);
    await a.collections.notes.update("n1", { text: "Hi" });
    await b.collections.notes.update("n1", { text: "Hey" });
    await sync(a, b);
    const text = await exportText(a.export({ conflicts: true }));
    const [header, first, second] = text.split("\n").map((line) => line && JSON.parse(line));
    assert.equal(header.cairndbExport, 1);
    assert.equal(first.key, "n1");
    assert.equal(first.conflicts.delete, false);
    assert.equal(first.conflicts.fields.text.base, "Hello");
    assert.deepEqual([...first.conflicts.fields.text.versions].sort(), ["Hey", "Hi"]);
    assert.equal(second.conflicts, undefined);
    assert.doesNotMatch(await exportText(a.export()), /conflicts/);
    const copy = await createTestDatabase({ device: "C", collections: notes });
    assert.deepEqual(await copy.import(text), { records: 2 });
    assert.equal((await copy.collections.notes.get("n1"))?.inConflict, false);
    for (const db of [a, b, copy]) await db.close();
  });

  test("a failing import names the line and stores nothing", async () => {
    const db = await createDatabase({ name: "shop", collections: shop });
    await db.collections.products.insert({ id: "cup", name: "Cup" });
    const input = [
      '{"cairndbExport":1,"collections":["products"],"database":"shop","schemaVersion":1}',
      '{"collection":"products","key":"tea","values":{"name":"Tea"}}',
      '{"collection":"products","key":"cup","values":{"name":"Cup"}}',
      "",
    ].join("\n");
    const error = await db.import(input).catch((e: unknown) => e);
    assert.ok(error instanceof ExistsError);
    assert.match(error.message, /^line 3: /);
    assert.equal(await db.collections.products.get("tea"), undefined);
    await assert.rejects(db.import("not an export\n"), InvalidValueError);
    await assert.rejects(
      db.import('{"cairndbExport":99,"collections":[],"database":"shop","schemaVersion":1}\n'),
      FormatTooNewError,
    );
    await db.close();
  });
});
