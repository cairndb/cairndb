/** The SQLite settings of `createDatabase` in Node: durability, checkpoints, cache and page size. */
import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, test } from "node:test";
import { CairnDBError, createDatabase, type SchemaVersion } from "../src/node.ts";
import { tempDir } from "./temp-dir.ts";
import { wasmMissing } from "./wasm-available.ts";

const skip = wasmMissing();

const v1: SchemaVersion = {
  version: 1,
  collections: {
    notes: {
      primaryKey: "id",
      fields: { id: { type: "string" }, text: { type: "string" } },
    },
  },
};

/** The page size a SQLite file's header gives: bytes 16 and 17, big-endian, 1 for 65536. */
function pageSizeOf(path: string): number {
  const header = readFileSync(path).subarray(0, 100);
  const size = header.readUInt16BE(16);
  return size === 1 ? 65536 : size;
}

describe("SQLite settings", { skip }, () => {
  test("a new file takes `pageSize`, and an existing one keeps its own", async () => {
    const dir = tempDir();
    const path = join(dir, "notes.cairndb");
    const deviceFolder = join(dir, "devices");
    const db = await createDatabase({
      name: "notes",
      path,
      deviceFolder,
      schemas: [v1],
      pageSize: 16384,
      durability: "normal",
      checkpoint: { pages: 10, sizeLimit: 0 },
      cacheSize: 8192,
    });
    await db.collection("notes").insert({ id: "a", text: "x".repeat(5000) });
    await db.close();
    assert.equal(pageSizeOf(path), 16384);

    const again = await createDatabase({
      name: "notes",
      path,
      deviceFolder,
      schemas: [v1],
      pageSize: 1024,
    });
    assert.equal(String((await again.collection("notes").get("a"))?.text).length, 5000);
    await again.close();
    assert.equal(pageSizeOf(path), 16384);
  });

  test("`checkpoint.pages` 0 keeps every change in the log until the database closes", async () => {
    const dir = tempDir();
    const path = join(dir, "notes.cairndb");
    const db = await createDatabase({
      name: "notes",
      path,
      deviceFolder: join(dir, "devices"),
      schemas: [v1],
      checkpoint: { pages: 0 },
    });
    for (let n = 0; n < 20; n++) {
      await db.collection("notes").insert({ id: `n${n}`, text: "x".repeat(2000) });
    }
    const wal = `${path}-wal`;
    assert.ok(existsSync(wal) && readFileSync(wal).length > 20 * 2000);
    await db.close();
  });

  test("wrong values are refused with `invalidValue` naming the option", async () => {
    for (const [name, options] of [
      ["durability", { durability: "off" }],
      ["checkpoint", { checkpoint: 5 }],
      ["checkpoint.pages", { checkpoint: { pages: -1 } }],
      ["checkpoint.pages", { checkpoint: { pages: 2 ** 31 } }],
      ["checkpoint.sizeLimit", { checkpoint: { sizeLimit: 1.5 } }],
      ["cacheSize", { cacheSize: -5 }],
      ["pageSize", { pageSize: 3000 }],
      ["pageSize", { pageSize: 256 }],
      ["pageSize", { pageSize: 131072 }],
    ] as const) {
      await assert.rejects(
        createDatabase({
          name: "notes",
          storage: "memory",
          schemas: [v1],
          ...(options as object),
        }),
        (error) =>
          error instanceof CairnDBError &&
          error.code === "invalidValue" &&
          error.message.includes(`\`${name}\``),
        JSON.stringify(options),
      );
    }
  });
});
