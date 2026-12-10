/**
 * The JavaScript API in Node for upserts and bulk writes, local-only collections, export and
 * import, logging, deleting a database, full storage, quarantine, data migrations and error hints.
 */
import assert from "node:assert/strict";
import {
  closeSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  openSync,
  readdirSync,
  readFileSync,
  rmdirSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, describe, test } from "node:test";
import { hints } from "../src/error-kinds.ts";
import { toError } from "../src/errors.ts";
import * as api from "../src/node.ts";
import {
  CairnDBError,
  createDatabase,
  type DatabaseEvents,
  DatabaseLockedError,
  deleteDatabase,
  type ErrorCode,
  ExistsError,
  FormatTooNewError,
  InvalidValueError,
  type LogEntry,
  MigrationFailedError,
  NotFoundError,
  type SchemaVersion,
  StorageError,
  StorageFullError,
} from "../src/node.ts";
import { checkDerivedTables, createTestDatabase, deviceId, sync } from "../src/testing-node.ts";
import { importGlue } from "../src/wasm.ts";
import { wasmMissing } from "./wasm-available.ts";

const skip = wasmMissing();

const dirs: string[] = [];
function tempDir(): string {
  const dir = mkdtempSync(join(tmpdir(), "cairndb-extras-"));
  dirs.push(dir);
  return dir;
}
after(() => {
  for (const dir of dirs) rmSync(dir, { recursive: true, force: true });
});

const shop = {
  products: {
    schema: {
      primaryKey: "id",
      fields: {
        id: { type: "string" },
        name: { type: "string", required: true },
        price: { type: "number" },
        stock: { type: "integer" },
        sold: { type: "counter" },
        revenue: { type: "counter", scale: 2 },
        tags: { type: "array", items: "string", conflicts: "set" },
        photo: { type: "bytes" },
        size: { type: "object", fields: { w: { type: "integer" }, h: { type: "integer" } } },
      },
    },
  },
} as const;

async function text(stream: ReadableStream<Uint8Array>): Promise<string> {
  return new Response(stream).text();
}

describe("upsert and bulk writes", { skip }, () => {
  test("upsert inserts, then changes only the fields it gives", async () => {
    const db = await createDatabase({ name: "upsert", collections: shop });
    assert.equal(await db.products.upsert({ id: "tea", name: "Tea", price: 4 }), "tea");
    assert.equal(await db.products.upsert({ id: "tea", price: 5 }), "tea");
    const tea = await db.products.get("tea");
    assert.equal(tea?.name, "Tea");
    assert.equal(tea?.price, 5);
    // TypeScript refuses an upsert with no key too.
    await assert.rejects(db.products.upsert({ name: "no key" } as never), InvalidValueError);
    await assert.rejects(db.products.upsert({ id: "tea", sold: 3 }), InvalidValueError);
    await db.close();
  });

  test("bulk writes give one result per item and store the others", async () => {
    const db = await createDatabase({ name: "bulk", collections: shop });
    const inserted = await db.products.bulkInsert([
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
    assert.equal(await db.products.count().exec(), 2);

    const upserted = await db.products.bulkUpsert([
      { id: "a", price: 1 },
      { id: "d", name: "D" },
    ]);
    assert.deepEqual(
      upserted.map((r) => r.ok),
      [true, true],
    );
    assert.equal((await db.products.get("a"))?.name, "A");

    const deleted = await db.products.bulkDelete(["a", "zzz", "d"]);
    assert.deepEqual(
      deleted.map((r) => (r.ok ? r.key : r.error.code)),
      ["a", "notFound", "d"],
    );
    const missing = deleted[1];
    assert.ok(missing && !missing.ok && missing.error instanceof NotFoundError);
    assert.deepEqual(
      (await db.products.find().exec()).map((r) => r.id),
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
    assert.equal(await db.products.count().exec(), 3);
    await db.close();
  });
});

describe("local-only collections", { skip }, () => {
  test("their records never sync, and exports include them", async () => {
    const collections = {
      notes: { schema: { primaryKey: "id", fields: { id: { type: "string" } } } },
      drafts: { schema: { primaryKey: "id", local: true, fields: { id: { type: "string" } } } },
    } as const;
    const a = await createTestDatabase({ device: "A", collections });
    const b = await createTestDatabase({ device: "B", collections });
    await a.notes.insert({ id: "shared" });
    await a.drafts.insert({ id: "mine" });
    await sync(a, b);
    assert.ok(await b.notes.get("shared"));
    assert.equal(await b.drafts.get("mine"), undefined);
    assert.ok(await a.drafts.get("mine"));
    assert.match(await text(a.export()), /"collection":"drafts","key":"mine"/);
    await a.close();
    await b.close();
  });
});

describe("export and import", { skip }, () => {
  test("an export imports into a new database and exports the same again", async () => {
    const db = await createDatabase({ name: "shop", collections: shop });
    await db.products.insert({
      id: "tea",
      name: "Tea",
      price: 4.5,
      stock: 9_007_199_254_740_993n,
      revenue: "12.50",
      tags: ["green"],
      photo: new Uint8Array([1, 2, 3]),
      size: { w: 2n, h: 3n },
    });
    await db.products.add("tea", "sold", 7);
    await db.products.insert({ id: "cup", name: "Cup" });
    const exported = await text(db.export());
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
    assert.equal(await text(copy.export()), exported);
    assert.equal((await copy.products.get("tea"))?.stock, 9_007_199_254_740_993n);

    // Chosen collections; an unknown one fails the stream.
    assert.equal(
      await text(db.export({ collections: [] })),
      `${lines[0]?.replace('"products"', "")}\n`,
    );
    await assert.rejects(text(db.export({ collections: ["nope"] })), InvalidValueError);
    await db.close();
    await copy.close();
  });

  test("large exports come in chunks, and imports read streams and iterables", async () => {
    const db = await createDatabase({ name: "big", collections: shop });
    const records = Array.from({ length: 3000 }, (_, i) => ({
      id: `p${String(i).padStart(5, "0")}`,
      name: `product number ${i} with a name long enough to fill the export quickly`,
    }));
    const results = await db.products.bulkInsert(records);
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
    assert.equal(await text(fromIterable.export()), exported);
    for (const d of [db, fromStream, fromIterable]) await d.close();
  });

  test("a failing import names the line and stores nothing", async () => {
    const db = await createDatabase({ name: "shop", collections: shop });
    await db.products.insert({ id: "cup", name: "Cup" });
    const input = [
      '{"cairndbExport":1,"collections":["products"],"database":"shop","schemaVersion":1}',
      '{"collection":"products","key":"tea","values":{"name":"Tea"}}',
      '{"collection":"products","key":"cup","values":{"name":"Cup"}}',
      "",
    ].join("\n");
    const error = await db.import(input).catch((e: unknown) => e);
    assert.ok(error instanceof ExistsError);
    assert.match(error.message, /^line 3: /);
    assert.equal(await db.products.get("tea"), undefined);
    await assert.rejects(db.import("not an export\n"), InvalidValueError);
    await assert.rejects(
      db.import('{"cairndbExport":99,"collections":[],"database":"shop","schemaVersion":1}\n'),
      FormatTooNewError,
    );
    await db.close();
  });
});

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
    await a.products.insert({ id: "secret-key", name: "x" });
    await b.products.insert({ id: "secret-key", name: "x" });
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

describe("deleting a database", { skip }, () => {
  test("an open database deletes its file and its write-number record", async () => {
    const dir = tempDir();
    const path = join(dir, "shop.cairndb");
    const deviceFolder = join(dir, "devices");
    const logged: LogEntry[] = [];
    const db = await createDatabase({
      name: "shop",
      path,
      deviceFolder,
      collections: shop,
      log: { callback: (e) => logged.push(e) },
    });
    await db.products.insert({ id: "tea", name: "Tea" });
    await text(db.export());
    await db.import(
      '{"cairndbExport":1,"collections":["products"],"database":"shop","schemaVersion":1}\n',
    );
    const before = await deviceId(db);
    assert.equal(readdirSync(deviceFolder).length > 0, true);
    await db.deleteDatabase();
    assert.equal(existsSync(path), false);
    assert.deepEqual(
      logged.map((e) => e.event).filter((e) => ["exported", "imported", "deleted"].includes(e)),
      ["exported", "imported", "deleted"],
    );
    assert.deepEqual(readdirSync(deviceFolder), []);
    assert.deepEqual(
      readdirSync(dir).filter((f) => f.startsWith("shop")),
      [],
    );
    await assert.rejects(db.products.count().exec(), CairnDBError);

    const again = await createDatabase({ name: "shop", path, deviceFolder, collections: shop });
    assert.equal(await again.products.count().exec(), 0);
    assert.notEqual(await deviceId(again), before);
    await again.close();
  });

  test("a closed database is deleted by its location, and an open one is refused", async () => {
    const dir = tempDir();
    const path = join(dir, "shop.cairndb");
    const deviceFolder = join(dir, "devices");
    const db = await createDatabase({ name: "shop", path, deviceFolder, collections: shop });
    await db.products.insert({ id: "tea", name: "Tea" });
    await assert.rejects(deleteDatabase({ name: "shop", path, deviceFolder }), DatabaseLockedError);
    await assert.rejects(
      createDatabase({ name: "shop", path, deviceFolder, collections: shop }),
      DatabaseLockedError,
    );
    await db.close();
    await deleteDatabase({ name: "shop", path, deviceFolder });
    assert.equal(existsSync(path), false);
    assert.deepEqual(readdirSync(deviceFolder), []);
    // Nothing there: nothing to delete.
    await deleteDatabase({ name: "shop", path, deviceFolder });

    const other = join(dir, "notes.txt");
    writeFileSync(other, "not a database, and long enough to be read as one................");
    await assert.rejects(
      deleteDatabase({ name: "notes", path: other, deviceFolder }),
      InvalidValueError,
    );
    assert.match(readFileSync(other, "utf8"), /^not a database/);
    await assert.rejects(deleteDatabase({ name: "../up", path }), InvalidValueError);

    const memory = await createDatabase({ name: "gone", collections: shop });
    await memory.deleteDatabase();
    await deleteDatabase({ name: "gone" });
  });

  test("a name that is not a database name is refused before anything is stored", async () => {
    const dir = tempDir();
    const path = join(dir, "Shop.cairndb");
    await assert.rejects(
      createDatabase({ name: "Shop", path, deviceFolder: join(dir, "devices") }),
      InvalidValueError,
    );
    assert.deepEqual(readdirSync(dir), []);
    await assert.rejects(deleteDatabase({ name: "Shop", path }), InvalidValueError);
  });

  test("a database opened without collections is deleted too", async () => {
    const dir = tempDir();
    const path = join(dir, "shop.cairndb");
    const deviceFolder = join(dir, "devices");
    const db = await createDatabase({ name: "shop", path, deviceFolder, collections: shop });
    await db.products.insert({ id: "tea", name: "Tea" });
    await db.close();
    const bare = await createDatabase({ name: "shop", path, deviceFolder });
    await bare.deleteDatabase();
    assert.equal(existsSync(path), false);
    assert.deepEqual(readdirSync(deviceFolder), []);
    await assert.rejects(bare.addCollections(shop), CairnDBError);
    // Never written at all: nothing to delete.
    const empty = await createDatabase({ name: "empty", path: join(dir, "empty.cairndb") });
    await empty.deleteDatabase();
    const memory = await createDatabase({ name: "memory" });
    await memory.deleteDatabase();
  });

  test("deleting where nothing is removes leftovers; a folder there is left as it is", async () => {
    const dir = tempDir();
    const path = join(dir, "gone.cairndb");
    for (const suffix of ["-wal", "-shm", "-journal"]) {
      writeFileSync(`${path}${suffix}`, "old");
    }
    await deleteDatabase({ name: "gone", path });
    assert.deepEqual(readdirSync(dir), []);
    // Something there that cannot be opened: refused, and nothing beside it is removed.
    mkdirSync(path);
    writeFileSync(`${path}-wal`, "another app's log");
    await assert.rejects(
      deleteDatabase({ name: "gone", path }),
      (error: unknown) => error instanceof StorageError && error.message.includes("left as it is"),
    );
    assert.equal(readFileSync(`${path}-wal`, "utf8"), "another app's log");
    assert.equal(existsSync(path), true);
  });

  test("a link to nothing: beside a database it is no journal; at the path it is kept", async (t) => {
    const dir = tempDir();
    const path = join(dir, "linked.cairndb");
    const link = (at: string): boolean => {
      try {
        symlinkSync(join(dir, "nowhere"), at);
        return true;
      } catch {
        return false;
      }
    };
    const db = await createDatabase({ name: "linked", path, collections: shop });
    await db.products.insert({ id: "tea", name: "Tea" });
    await db.close();
    if (!link(`${path}-journal`)) {
      t.skip("this user may not make links here");
      return;
    }
    // SQLite follows the link and finds no journal: the database opens as before.
    const again = await createDatabase({ name: "linked", path, collections: shop });
    assert.equal((await again.products.get("tea"))?.name, "Tea");
    await again.close();
    // A link to nothing where the database would be is something there: left as it is.
    const other = join(dir, "other.cairndb");
    link(other);
    await assert.rejects(deleteDatabase({ name: "other", path: other }), StorageError);
    assert.equal(readdirSync(dir).includes("other.cairndb"), true);
  });

  test("a file that cannot be removed fails the delete, which can be done again", async () => {
    const dir = tempDir();
    const path = join(dir, "stuck.cairndb");
    const deviceFolder = join(dir, "devices");
    // A folder where SQLite's file beside the database would be: removing it fails, on every
    // operating system, the way a file held open or a read-only folder does.
    const blocker = `${path}-shm`;
    const close = async () => {
      const db = await createDatabase({ name: "stuck", path, deviceFolder, collections: shop });
      await db.products.insert({ id: "tea", name: "Tea" });
      await db.close();
    };
    await close();
    mkdirSync(blocker);
    await assert.rejects(
      deleteDatabase({ name: "stuck", path, deviceFolder }),
      (error: unknown) => error instanceof StorageError && error.message.includes(blocker),
    );
    rmdirSync(blocker);
    await deleteDatabase({ name: "stuck", path, deviceFolder });
    assert.equal(existsSync(path), false);

    // The same through an open database.
    await close();
    const db = await createDatabase({ name: "stuck", path, deviceFolder, collections: shop });
    mkdirSync(blocker);
    await assert.rejects(db.deleteDatabase(), StorageError);
    rmdirSync(blocker);
    await deleteDatabase({ name: "stuck", path, deviceFolder });
    assert.equal(existsSync(path), false);
    assert.deepEqual(readdirSync(deviceFolder), []);
  });
});

describe("full storage", { skip }, () => {
  test("a write on a full disk fails with storageFull and the database stays usable", async () => {
    const dir = tempDir();
    const entries: LogEntry[] = [];
    const db = await createDatabase({
      name: "full",
      path: join(dir, "full.cairndb"),
      deviceFolder: join(dir, "devices"),
      collections: shop,
      log: { level: "error", callback: (e) => entries.push(e) },
    });
    await db.products.insert({ id: "a", name: "A" });
    const fs = (
      globalThis as unknown as { __cairndbNodeFs: { write: (...a: unknown[]) => number } }
    ).__cairndbNodeFs;
    const write = fs.write;
    fs.write = () => 2;
    let error: unknown;
    try {
      error = await db.products.insert({ id: "b", name: "B" }).catch((e: unknown) => e);
    } finally {
      fs.write = write;
    }
    assert.ok(error instanceof StorageFullError, String(error));
    assert.match(error.hint, /Free space/);
    assert.equal(error.docsAnchor, "errors#storage-full");
    assert.ok(entries.some((e) => e.event === "writeFailed" && e.level === "error"));
    assert.equal(await db.products.get("b"), undefined);
    await db.products.insert({ id: "c", name: "C" });
    assert.equal(await db.products.count().exec(), 2);
    await db.close();
  });

  test("the file system's truncate answers as write and sync do", async () => {
    // The wasm reads 0 as done, 2 as a full disk (`storageFull`) and anything else as failed;
    // ENOSPC and EDQUOT give 2 through the same function as write and sync.
    await (await createDatabase({ name: "truncate", collections: shop })).close();
    const fs = (
      globalThis as unknown as {
        __cairndbNodeFs: { truncate: (fd: number, size: number) => number };
      }
    ).__cairndbNodeFs;
    const path = join(tempDir(), "file");
    writeFileSync(path, "0123456789");
    const fd = openSync(path, "r+");
    try {
      assert.equal(fs.truncate(fd, 4), 0);
    } finally {
      closeSync(fd);
    }
    assert.equal(readFileSync(path, "utf8"), "0123");
    assert.equal(fs.truncate(fd, 0), 1);
  });
});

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
    await checkDerivedTables(b);
    await a.close();
    await b.close();
  });
});

describe("errors", { skip }, () => {
  test("every error carries the core's hint and docs anchor", async () => {
    const db = await createDatabase({ name: "hints", collections: shop });
    const glue = await importGlue();
    const kinds = glue.errorKinds();
    // `src/error-kinds.ts` is written from the core when the wasm file is built.
    assert.deepEqual(
      Object.entries(hints),
      kinds.map(({ code, hint }) => [code, hint]),
      "src/error-kinds.ts is out of date: build the wasm file again",
    );
    for (const { code, hint, docsAnchor } of kinds) {
      const error = new CairnDBError(code as ErrorCode, "x");
      assert.equal(error.hint, hint, code);
      assert.equal(error.docsAnchor, docsAnchor, code);
    }
    const thrown = await db.products
      .insert({ id: "x", name: "x", price: "free" } as never)
      .catch((e) => e);
    assert.ok(thrown instanceof InvalidValueError);
    assert.equal(thrown.docsAnchor, "errors#invalid-value");
    assert.ok(thrown.hint.length > 0);
    await db.close();
  });

  test("the errors page has a section for every error, with its name, class and hint", async () => {
    const page = readFileSync(new URL("../../../site/errors.md", import.meta.url), "utf8");
    // Each `### ` heading and its text, keyed by the anchor a Markdown renderer gives it.
    const sections = new Map<string, string>();
    for (const part of page.split(/^### /m).slice(1)) {
      const [heading = "", ...body] = part.split("\n");
      sections.set(heading.trim().toLowerCase().replace(/ /g, "-"), body.join("\n"));
    }
    // Opening a database loads the wasm module, which `errorKinds` needs.
    await (await createDatabase({ name: "page", collections: shop })).close();
    const kinds = (await importGlue()).errorKinds();
    assert.equal(sections.size, kinds.length);
    for (const { code, hint, docsAnchor } of kinds) {
      const section = sections.get(docsAnchor.replace("errors#", ""));
      assert.ok(section, `no section for ${docsAnchor}`);
      // The class the package throws for this code, by the name the package exports it under.
      const thrown = toError({ code, message: "x" });
      assert.equal(thrown.code, code, `no class for ${code}`);
      const exported = Object.entries(api).find(([, value]) => value === thrown.constructor);
      assert.ok(exported, `the class for ${code} is not exported`);
      assert.ok(section.startsWith(`\n\`${code}\` (\`${exported[0]}\`)`), `${code} ${exported[0]}`);
      assert.ok(section.includes(`**Fix:** ${hint}`), code);
    }
  });
});

const v1: SchemaVersion = {
  version: 1,
  collections: {
    people: {
      primaryKey: "id",
      fields: { id: { type: "string" }, name: { type: "string" }, age: { type: "integer" } },
    },
  },
};

/** Version 2: `name` split by a custom function, and `age` read exactly. */
function v2(run = "split", examples: unknown[] | undefined = undefined): SchemaVersion {
  return {
    version: 2,
    collections: {
      people: {
        primaryKey: "id",
        fields: {
          id: { type: "string" },
          first: { type: "string" },
          last: { type: "string" },
          age: { type: "integer" },
          next: { type: "integer" },
          score: { type: "number" },
        },
        migrate: [
          {
            from: ["name"],
            to: ["first", "last"],
            run,
            examples: (examples ?? [
              { input: { name: "Ada Lovelace" }, output: { first: "Ada", last: "Lovelace" } },
              { input: { name: "Zoë Émile" }, output: { first: "Zoë", last: "Émile" } },
            ]) as never,
          },
          {
            from: ["age"],
            to: ["next", "score"],
            run: "older",
            examples: [
              {
                input: { age: 9_007_199_254_740_993n },
                output: { next: 9_007_199_254_740_994n, score: 0.5 },
              },
            ],
          },
        ],
      },
    },
  };
}

const seen: string[] = [];
const functions = {
  split: ({ name }: Record<string, unknown>) => {
    const text = name as string;
    const at = text.indexOf(" ");
    return { first: text.slice(0, at), last: text.slice(at + 1) };
  },
  older: ({ age }: Record<string, unknown>) => {
    seen.push(typeof age);
    return { next: (age as bigint) + 1n, score: 0.5 };
  },
};

async function filled(path: string, deviceFolder: string): Promise<void> {
  const db = await createDatabase({ name: "people", path, deviceFolder, schemas: [v1] });
  await db.collection("people").insert({ id: "ada", name: "Ada Lovelace", age: 36 });
  await db
    .collection("people")
    .insert({ id: "big", name: "Big Number", age: 9_007_199_254_740_993n });
  await db.close();
}

describe("data migrations", { skip }, () => {
  test("custom steps translate old writes, with exact types and progress", async () => {
    const dir = tempDir();
    const path = join(dir, "people.cairndb");
    const deviceFolder = join(dir, "devices");
    await filled(path, deviceFolder);
    const progress: DatabaseEvents["migrationProgress"][] = [];
    const failures: DatabaseEvents["migrationFailed"][] = [];
    seen.length = 0;
    const db = await createDatabase({
      name: "people",
      path,
      deviceFolder,
      schemas: [v1, v2()],
      migrations: functions,
      on: { migrationProgress: (p) => progress.push(p), migrationFailed: (f) => failures.push(f) },
    });
    assert.equal(await db.schemaVersion(), 2);
    const people = db.collection("people");
    const ada = await people.get("ada");
    assert.equal(ada?.first, "Ada");
    assert.equal(ada?.last, "Lovelace");
    assert.equal(ada?.next, 37n);
    assert.equal((await people.get("big"))?.next, 9_007_199_254_740_994n);
    assert.ok(seen.length > 0 && seen.every((t) => t === "bigint"), seen.join());
    assert.deepEqual(failures, []);
    const last = progress.at(-1);
    assert.ok(last, "no progress events");
    assert.equal(last.version, 2);
    assert.equal(last.translated, last.total);
    await db.close();
  });

  test("the functions can come from a module, and a move on an open database runs them", async () => {
    const db = await createDatabase({
      name: "people",
      schemas: [v1],
      migrations: new URL("./functions.ts", import.meta.url),
    });
    await db.collection("people").insert({ id: "ada", name: "Ada Lovelace" });
    const v2Module: SchemaVersion = {
      version: 2,
      collections: {
        people: {
          primaryKey: "id",
          fields: { id: { type: "string" }, first: { type: "string" }, last: { type: "string" } },
          migrate: [
            {
              from: ["name"],
              to: ["first", "last"],
              run: "splitName",
              examples: [
                { input: { name: "Ada Lovelace" }, output: { first: "Ada", last: "Lovelace" } },
              ],
            },
          ],
        },
      },
    };
    await db.addSchemaVersion(v2Module);
    assert.deepEqual(
      { ...(await db.collection("people").get("ada")) },
      {
        id: "ada",
        first: "Ada",
        last: "Lovelace",
      },
    );
    await db.close();
  });

  test("a failing function is reported, keeps older values, and a retry fixes it", async () => {
    const dir = tempDir();
    const path = join(dir, "people.cairndb");
    const deviceFolder = join(dir, "devices");
    await filled(path, deviceFolder);
    let broken = true;
    const failures: DatabaseEvents["migrationFailed"][] = [];
    const db = await createDatabase({
      name: "people",
      path,
      deviceFolder,
      schemas: [
        v1,
        v2("flaky", [
          { input: { name: "Ada Lovelace" }, output: { first: "Ada", last: "Lovelace" } },
        ]),
      ],
      migrations: {
        ...functions,
        flaky: (input: Record<string, unknown>) => {
          if (broken && input.name === "Big Number") throw new Error("not today");
          return functions.split(input);
        },
      },
      on: { migrationFailed: (f) => failures.push(f) },
    });
    const people = db.collection("people");
    assert.equal(failures.length, 1);
    const failure = failures[0];
    assert.ok(failure);
    assert.equal(failure.version, 2);
    assert.equal(failure.collection, "people");
    assert.equal(failure.key, "big");
    assert.equal(failure.step, 0);
    assert.match(failure.message, /not today/);
    assert.equal(typeof failure.write.device, "string");
    assert.equal((await people.get("big"))?.first, undefined);
    assert.equal((await people.get("ada"))?.first, "Ada");

    broken = false;
    await db.retryMigrations();
    assert.equal((await people.get("big"))?.first, "Big");
    assert.equal(failures.length, 1);
    await db.close();
  });

  test("development mode fails the move and the database stays on its version", async () => {
    const dir = tempDir();
    const path = join(dir, "people.cairndb");
    const deviceFolder = join(dir, "devices");
    await filled(path, deviceFolder);
    const failing = {
      ...functions,
      split: (input: Record<string, unknown>) => {
        if (input.name === "Big Number") throw new Error("no");
        return functions.split(input);
      },
    };
    const error = await createDatabase({
      name: "people",
      path,
      deviceFolder,
      schemas: [v1, v2()],
      migrations: failing,
      development: true,
    }).catch((e: unknown) => e);
    assert.ok(error instanceof MigrationFailedError, String(error));
    assert.equal(error.code, "migrationFailed");
    const db = await createDatabase({ name: "people", path, deviceFolder, schemas: [v1] });
    assert.equal(await db.schemaVersion(), 1);
    assert.equal((await db.collection("people").get("ada"))?.name, "Ada Lovelace");
    await db.close();
  });

  test("examples run on registration with exact types", async () => {
    const failures: DatabaseEvents["migrationFailed"][] = [];
    // `next` comes back as a number, not a bigint: the examples do not match.
    const db = await createDatabase({
      name: "people",
      schemas: [v1],
      migrations: { ...functions, older: () => ({ next: 37, score: 0.5 }) },
      on: { migrationFailed: (f) => failures.push(f) },
    });
    await db.collection("people").insert({ id: "ada", name: "Ada Lovelace", age: 36 });
    await db.addSchemaVersion(v2());
    const ada = await db.collection("people").get("ada");
    assert.equal(ada?.first, "Ada");
    assert.equal(ada?.next, undefined);
    assert.equal(failures.length, 1);
    assert.equal(failures[0]?.step, 1);
    assert.match(failures[0]?.message ?? "", /example/);
    await db.close();

    // A function the schema names must be given.
    await assert.rejects(
      createDatabase({
        name: "people",
        schemas: [v1, v2()],
        migrations: { split: functions.split },
      }),
      (e: unknown) => e instanceof CairnDBError && e.code === "invalidSchema",
    );
  });
});
