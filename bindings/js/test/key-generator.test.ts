/** `keyGenerator` in Node: the keys of records inserted without one. */
import assert from "node:assert/strict";
import { join } from "node:path";
import { describe, test } from "node:test";
import {
  createDatabase,
  DatabaseClosedError,
  ExistsError,
  InvalidValueError,
} from "../src/node.ts";
import { createTestDatabase } from "../src/testing-node.ts";
import { tempDir } from "./temp-dir.ts";
import { wasmMissing } from "./wasm-available.ts";

const skip = wasmMissing();

const collections = {
  notes: {
    schema: { primaryKey: "id", fields: { id: { type: "string" }, text: { type: "string" } } },
  },
} as const;

describe("keyGenerator", { skip }, () => {
  test("a function gives the keys, which are checked as any key", async () => {
    const keys = ["a", "b", "a", "", 7];
    const db = await createTestDatabase({
      collections,
      keyGenerator: (collection) => {
        assert.equal(collection, "notes");
        const key = keys.shift();
        if (key === undefined) throw new Error("no more keys");
        return key as string;
      },
    });
    const notes = db.collections.notes;
    assert.equal(await notes.insert({ text: "one" }), "a");
    assert.equal(await notes.insert({ text: "two" }), "b");
    // A key given is used, and the function is not called.
    assert.equal(await notes.insert({ id: "mine", text: "three" }), "mine");
    await assert.rejects(notes.insert({ text: "four" }), ExistsError);
    await assert.rejects(notes.insert({ text: "five" }), InvalidValueError);
    // Not a string, then a throw: both fail the insert, saying why.
    await assert.rejects(
      notes.insert({ text: "six" }),
      (e) => e instanceof InvalidValueError && /not a string/.test(e.message),
    );
    await assert.rejects(
      notes.insert({ text: "seven" }),
      (e) => e instanceof InvalidValueError && /no more keys/.test(e.message),
    );
    assert.equal((await notes.find().exec()).length, 3);
    await db.close();
  });

  test("a module URL reaches a worker thread; a function cannot", async () => {
    const dir = tempDir();
    const options = {
      name: "notes",
      path: join(dir, "notes.cairndb"),
      deviceFolder: join(dir, "devices"),
      collections,
      thread: "worker",
    } as const;
    await assert.rejects(
      createDatabase({ ...options, keyGenerator: () => "x" }),
      InvalidValueError,
    );
    const db = await createDatabase({
      ...options,
      keyGenerator: new URL("./key-module.ts", import.meta.url),
    });
    assert.equal(await db.collections.notes.insert({ text: "one" }), "notes-1");
    await db.close();
  });

  test("a key generator that closes the database closes it after the insert", async () => {
    const dir = tempDir();
    const options = {
      name: "notes",
      path: join(dir, "notes.cairndb"),
      deviceFolder: join(dir, "devices"),
      collections,
    } as const;
    let closing: Promise<void> | undefined;
    const db = await createDatabase({
      ...options,
      keyGenerator: () => {
        closing = db.close();
        return "k";
      },
    });
    assert.equal(await db.collections.notes.insert({ text: "one" }), "k");
    await closing;
    // Closed for good, files and lock let go: the next open has the record.
    await assert.rejects(db.collections.notes.get("k"), DatabaseClosedError);
    const again = await createDatabase(options);
    assert.equal((await again.collections.notes.get("k"))?.text, "one");
    await again.close();
  });

  test("anything else is refused when the database opens", async () => {
    await assert.rejects(
      createTestDatabase({ collections, keyGenerator: 5 as unknown as string }),
      InvalidValueError,
    );
  });
});
