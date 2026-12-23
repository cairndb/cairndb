/** A backup of the database file put in place in Node while the log of a crash is beside it. */
import assert from "node:assert/strict";
import { copyFileSync, readFileSync, renameSync } from "node:fs";
import { join } from "node:path";
import { describe, test } from "node:test";
import { createDatabase, type SchemaVersion } from "../src/node.ts";
import { tempDir } from "./temp-dir.ts";
import { wasmMissing } from "./wasm-available.ts";

const v1: SchemaVersion = {
  version: 1,
  collections: {
    notes: {
      primaryKey: "id",
      fields: { id: { type: "string" }, text: { type: "string" } },
    },
  },
};

describe("a restored backup", { skip: wasmMissing() }, () => {
  test("is refused beside the log of a crash, and opens once the log is moved away", async () => {
    const dir = tempDir();
    const file = (name: string) => join(dir, name);
    const open = (name: string) =>
      createDatabase({
        name: "notes",
        path: file(name),
        deviceFolder: file("devices"),
        schemas: [v1],
        checkpoint: { pages: 50 },
      });
    const write = async (db: Awaited<ReturnType<typeof open>>, from: number, to: number) => {
      for (let n = from; n < to; n++) {
        await db.collection("notes").insert({ id: `n${n}`, text: "x".repeat(500) });
      }
    };
    let db = await open("a.db");
    await write(db, 0, 20);
    await db.close();
    copyFileSync(file("a.db"), file("backup"));
    db = await open("a.db");
    await write(db, 20, 150);
    // It adds pages, so the log holds page 1, where the count of pages is.
    await db.collection("notes").insert({ id: "last", text: "x".repeat(20_000) });
    // The files as a crash leaves them.
    for (const suffix of ["", "-wal"]) copyFileSync(file(`a.db${suffix}`), file(`b.db${suffix}`));
    await db.close();
    copyFileSync(file("b.db"), file("c.db"));
    copyFileSync(file("b.db-wal"), file("c.db-wal"));

    const crashed = await open("c.db");
    assert.ok(await crashed.collection("notes").get("last"));
    await crashed.close();

    copyFileSync(file("backup"), file("b.db"));
    const log = readFileSync(file("b.db-wal"));
    await assert.rejects(open("b.db"), { code: "storage", message: /do not belong together/ });
    assert.deepEqual(readFileSync(file("b.db")), readFileSync(file("backup")));
    assert.deepEqual(readFileSync(file("b.db-wal")), log);

    renameSync(file("b.db-wal"), file("moved"));
    const restored = await open("b.db");
    assert.ok(await restored.collection("notes").get("n19"));
    assert.equal(await restored.collection("notes").get("n20"), undefined);
    await restored.close();
  });
});
