/** A full disk in Node: writes fail with `storageFull` and the database stays usable. */
import assert from "node:assert/strict";
import { closeSync, openSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { describe, test } from "node:test";
import { createDatabase, type LogEntry, StorageFullError } from "../src/node.ts";
import { shop } from "./shop.ts";
import { tempDir } from "./temp-dir.ts";
import { wasmMissing } from "./wasm-available.ts";

const skip = wasmMissing();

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
    await db.collections.products.insert({ id: "a", name: "A" });
    const fs = (
      globalThis as unknown as { __cairndbNodeFs: { write: (...a: unknown[]) => number } }
    ).__cairndbNodeFs;
    const write = fs.write;
    fs.write = () => 2;
    let error: unknown;
    try {
      error = await db.collections.products.insert({ id: "b", name: "B" }).catch((e: unknown) => e);
    } finally {
      fs.write = write;
    }
    assert.ok(error instanceof StorageFullError, String(error));
    assert.match(error.hint, /Free space/);
    assert.equal(error.docsAnchor, "errors#storage-full");
    assert.ok(entries.some((e) => e.event === "writeFailed" && e.level === "error"));
    assert.equal(await db.collections.products.get("b"), undefined);
    await db.collections.products.insert({ id: "c", name: "C" });
    assert.equal(await db.collections.products.count().exec(), 2);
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
