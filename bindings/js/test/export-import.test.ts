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
    assert.deepEqual(await copy.import(exported), { records: 2, replaced: 0, skipped: 0 });
    assert.equal(await exportText(copy.export()), exported);
    assert.equal((await copy.collections.products.get("tea"))?.stock, 9_007_199_254_740_993n);

    // Chosen collections; an unknown one fails the stream.
    assert.equal(
      await exportText(db.export({ collections: [] })),
      `${lines[0]?.replace('"products"', "")}\n`,
    );
    const failed = db.export({ collections: ["nope"] });
    await assert.rejects(exportText(failed), InvalidValueError);
    await assert.rejects(failed.report, InvalidValueError);
    // One the app stops reading still gives its report.
    const stopped = db.export();
    await stopped.cancel();
    assert.deepEqual(await stopped.report, { records: 2, setAside: 0 });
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
    assert.deepEqual(await fromStream.import(stream), { records: 3000, replaced: 0, skipped: 0 });

    async function* pieces(): AsyncIterable<string> {
      for (const line of exported.split("\n")) if (line) yield `${line}\n`;
    }
    const fromIterable = await createDatabase({ name: "big", collections: shop });
    assert.deepEqual(await fromIterable.import(pieces()), {
      records: 3000,
      replaced: 0,
      skipped: 0,
    });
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
    assert.deepEqual(await copy.import(text), { records: 2, replaced: 0, skipped: 0 });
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

  const header =
    '{"cairndbExport":1,"collections":["products"],"database":"shop","schemaVersion":1}';
  const line = (key: string, values: object) =>
    JSON.stringify({ collection: "products", key, values });

  test("`onExisting` fails, skips or replaces a record the database holds", async () => {
    const db = await createDatabase({ name: "shop", collections: shop });
    await db.collections.products.insert({
      id: "tea",
      name: "Tea",
      price: 4.5,
      tags: ["a", "b"],
      sold: 3,
    });
    const input = `${[header, line("tea", { name: "Green tea", sold: "5", tags: ["b", "c"] }), line("cup", { name: "Cup" })].join("\n")}\n`;
    await assert.rejects(db.import(input, { onExisting: "fail" }), ExistsError);
    assert.deepEqual(await db.import(input, { onExisting: "skip" }), {
      records: 1,
      replaced: 0,
      skipped: 1,
    });
    assert.equal((await db.collections.products.get("tea"))?.name, "Tea");
    await db.collections.products.delete("cup");
    assert.deepEqual(await db.import(input, { onExisting: "replace" }), {
      records: 1,
      replaced: 1,
      skipped: 0,
    });
    const tea = await db.collections.products.get("tea");
    assert.equal(tea?.name, "Green tea");
    assert.equal(tea?.price, undefined);
    assert.equal(tea?.sold, 5n);
    assert.deepEqual(tea?.tags, ["b", "c"]);
    const kinds = (await db.collections.products.history("tea")).map((e) => e.kind);
    assert.equal(kinds[0], "insert");
    assert.ok(kinds.slice(1).every((kind) => kind === "update"));
    await assert.rejects(
      // @ts-expect-error: not one of the values
      db.import(input, { onExisting: "merge" }),
      InvalidValueError,
    );
    // The longest line: too small for these lines, or out of range.
    const short = await db.import(input, { maxLineBytes: 50 }).catch((e: unknown) => e);
    assert.ok(short instanceof InvalidValueError);
    assert.match(short.message, /^line 1: longer/);
    await assert.rejects(db.import(input, { maxLineBytes: 0 }), InvalidValueError);
    await assert.rejects(db.import(input, { maxLineBytes: 1.5 }), InvalidValueError);
    assert.deepEqual(await db.import(input, { onExisting: "skip", maxLineBytes: 4096 }), {
      records: 0,
      replaced: 0,
      skipped: 2,
    });
    await db.close();
  });

  test("an import larger than one piece is streamed and stays all or nothing", async () => {
    const lines = [header];
    for (let i = 0; i < 2_000; i += 1) {
      lines.push(
        line(`p${String(i).padStart(5, "0")}`, {
          name: `caf\u00e9 \u{1F375} ${"x".repeat(1100)} ${i}`,
        }),
      );
    }
    const text = `${lines.join("\n")}\n`;
    const bytes = new TextEncoder().encode(text);
    assert.ok(bytes.length > 2 * 1024 * 1024, `${bytes.length} bytes`);
    const report = { records: 2_000, replaced: 0, skipped: 0 };

    // Bytes cut anywhere, even inside a character.
    const stream = new ReadableStream<Uint8Array>({
      start(controller) {
        for (let i = 0; i < bytes.length; i += 4097)
          controller.enqueue(bytes.subarray(i, i + 4097));
        controller.close();
      },
    });
    const fromStream = await createDatabase({ name: "shop", collections: shop });
    assert.deepEqual(await fromStream.import(stream), report);
    const exported = await exportText(fromStream.export());

    // Strings cut between the two halves of a character.
    async function* halves(): AsyncIterable<string> {
      for (let i = 0; i < text.length; i += 1001) yield text.slice(i, i + 1001);
    }
    let split = 0;
    for (let i = 1001; i < text.length; i += 1001) {
      const code = text.charCodeAt(i - 1);
      if (code >= 0xd800 && code <= 0xdbff) split += 1;
    }
    assert.ok(split > 0, "some strings end inside a character");
    const fromStrings = await createDatabase({ name: "shop", collections: shop });
    assert.deepEqual(await fromStrings.import(halves()), report);
    assert.equal(await exportText(fromStrings.export()), exported);

    const fromBlob = await createDatabase({ name: "shop", collections: shop });
    assert.deepEqual(await fromBlob.import(new Blob([bytes])), report);
    assert.equal(await exportText(fromBlob.export()), exported);

    // The last line fails: nothing is stored, and the next import starts afresh.
    const failing = await createDatabase({ name: "shop", collections: shop });
    const error = await failing
      .import(`${text}${line("p00001", { name: "again" })}\n`)
      .catch((e: unknown) => e);
    assert.ok(error instanceof ExistsError);
    assert.match(error.message, /^line 2002: /);
    assert.equal(await failing.collections.products.count().exec(), 0);

    // An input that fails partway: the import is dropped.
    async function* broken(): AsyncIterable<Uint8Array> {
      yield bytes.subarray(0, 3 * 1024 * 1024);
      throw new Error("the input broke");
    }
    await assert.rejects(failing.import(broken()), /the input broke/);
    assert.equal(await failing.collections.products.count().exec(), 0);
    assert.deepEqual(await failing.import(text), report);

    // The line limit holds for a streamed import too.
    const short = await failing.import(text, { maxLineBytes: 1024 }).catch((e: unknown) => e);
    assert.ok(short instanceof InvalidValueError);
    assert.match(short.message, /^line 2: longer/);

    // A stream whose import fails is let go, so it can be cancelled or read again.
    for (const db of [fromStream, fromStrings, fromBlob, failing]) await db.close();
    const unread = new ReadableStream<Uint8Array>({
      start(controller) {
        controller.enqueue(bytes);
        controller.close();
      },
    });
    await assert.rejects(failing.import(unread));
    assert.equal(unread.locked, false);
  });
});
