/** Deleting a database in Node: open or closed, and what is left at its path. */
import assert from "node:assert/strict";
import {
  existsSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  rmdirSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { join } from "node:path";
import { describe, test } from "node:test";
import {
  CairnDBError,
  createDatabase,
  DatabaseLockedError,
  deleteDatabase,
  InvalidValueError,
  type LogEntry,
  StorageError,
} from "../src/node.ts";
import { deviceId } from "../src/testing-node.ts";
import { exportText, shop } from "./shop.ts";
import { tempDir } from "./temp-dir.ts";
import { wasmMissing } from "./wasm-available.ts";

const skip = wasmMissing();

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
    await db.collections.products.insert({ id: "tea", name: "Tea" });
    await exportText(db.export());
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
    await assert.rejects(db.collections.products.count().exec(), CairnDBError);

    const again = await createDatabase({ name: "shop", path, deviceFolder, collections: shop });
    assert.equal(await again.collections.products.count().exec(), 0);
    assert.notEqual(await deviceId(again), before);
    await again.close();
  });

  test("a closed database is deleted by its location, and an open one is refused", async () => {
    const dir = tempDir();
    const path = join(dir, "shop.cairndb");
    const deviceFolder = join(dir, "devices");
    const db = await createDatabase({ name: "shop", path, deviceFolder, collections: shop });
    await db.collections.products.insert({ id: "tea", name: "Tea" });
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

  test("on Windows, a path with a `:` after the drive is refused", {
    skip: process.platform !== "win32" && "Windows only",
  }, async () => {
    const dir = tempDir();
    writeFileSync(join(dir, "report.txt"), "a report");
    const deviceFolder = join(dir, "devices");
    for (const path of [join(dir, "report.txt:db"), "file:shop"]) {
      await assert.rejects(
        createDatabase({ name: "shop", path, deviceFolder, collections: shop }),
        (e: unknown) => e instanceof InvalidValueError && /data stream/.test(e.message),
      );
      await assert.rejects(deleteDatabase({ name: "shop", path, deviceFolder }), InvalidValueError);
    }
    assert.deepEqual(readdirSync(dir), ["report.txt"]);
    assert.equal(readFileSync(join(dir, "report.txt"), "utf8"), "a report");
  });

  test("a database opened without collections is deleted too", async () => {
    const dir = tempDir();
    const path = join(dir, "shop.cairndb");
    const deviceFolder = join(dir, "devices");
    const db = await createDatabase({ name: "shop", path, deviceFolder, collections: shop });
    await db.collections.products.insert({ id: "tea", name: "Tea" });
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
    await db.collections.products.insert({ id: "tea", name: "Tea" });
    await db.close();
    if (!link(`${path}-journal`)) {
      t.skip("this user may not make links here");
      return;
    }
    // SQLite follows the link and finds no journal: the database opens as before.
    const again = await createDatabase({ name: "linked", path, collections: shop });
    assert.equal((await again.collections.products.get("tea"))?.name, "Tea");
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
      await db.collections.products.insert({ id: "tea", name: "Tea" });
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
