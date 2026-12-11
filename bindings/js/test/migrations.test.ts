/** Data migrations in Node: custom functions, their progress, failures and retries. */
import assert from "node:assert/strict";
import { join } from "node:path";
import { describe, test } from "node:test";
import {
  CairnDBError,
  createDatabase,
  type DatabaseEvents,
  MigrationFailedError,
  type SchemaVersion,
} from "../src/node.ts";
import { tempDir } from "./temp-dir.ts";
import { wasmMissing } from "./wasm-available.ts";

const skip = wasmMissing();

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

  test("`batchWrites` sets how many writes one batch translates", async () => {
    const counts: number[] = [];
    for (const batchWrites of [undefined, 1]) {
      const dir = tempDir();
      const path = join(dir, "people.cairndb");
      const deviceFolder = join(dir, "devices");
      await filled(path, deviceFolder);
      const progress: DatabaseEvents["migrationProgress"][] = [];
      const db = await createDatabase({
        name: "people",
        path,
        deviceFolder,
        schemas: [v1, v2()],
        migrations: functions,
        ...(batchWrites === undefined ? {} : { batchWrites }),
        on: { migrationProgress: (p) => progress.push(p) },
      });
      assert.equal((await db.collection("people").get("ada"))?.first, "Ada");
      counts.push(progress.length);
      await db.close();
    }
    // one write per batch reports after each of the two writes, the default after both
    const [byDefault = 0, byOne = 0] = counts;
    assert.ok(byOne > byDefault, counts.join());
  });

  test("`batchWrites` and `statementCache` refuse values that are not whole numbers", async () => {
    for (const options of [
      { batchWrites: 0 },
      { batchWrites: 1.5 },
      { statementCache: -1 },
      { statementCache: Number.NaN },
    ]) {
      await assert.rejects(
        createDatabase({ name: "people", storage: "memory", schemas: [v1], ...options }),
        (error) => error instanceof CairnDBError && error.code === "invalidValue",
        JSON.stringify(options),
      );
    }
    const db = await createDatabase({
      name: "people",
      storage: "memory",
      schemas: [v1],
      statementCache: 0,
    });
    await db.collection("people").insert({ id: "ada", name: "Ada Lovelace", age: 36 });
    assert.equal((await db.collection("people").get("ada"))?.age, 36n);
    await db.close();
  });

  test("the functions can come from a module, and a move on an open database runs them", async () => {
    const db = await createDatabase({
      name: "people",
      schemas: [v1],
      migrations: new URL("./migration-module.ts", import.meta.url),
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

  test("collections added after a version with steps leave its `migrate` lists out", async () => {
    const db = await createDatabase({
      name: "people",
      schemas: [v1, v2()],
      migrations: functions,
    });
    await db.addCollections({
      tags: { schema: { primaryKey: "id", fields: { id: { type: "string" } } } },
    });
    const v3 = db.schemas.at(-1);
    assert.equal(v3?.version, 3);
    assert.deepEqual(Object.keys(v3?.collections ?? {}).sort(), ["people", "tags"]);
    assert.equal(v3?.collections.people?.migrate, undefined);
    assert.deepEqual(v3?.collections.people?.fields, v2().collections.people?.fields);
    await db.close();
  });

  test("collections added after a version with a rename leave its `renamedFrom` out", async () => {
    const field = (renamedFrom?: string) => ({
      type: "string" as const,
      ...(renamedFrom ? { renamedFrom } : {}),
    });
    const db = await createDatabase({
      name: "renames",
      schemas: [
        {
          version: 1,
          collections: {
            notes: {
              primaryKey: "id",
              fields: {
                id: { type: "string" },
                a: field(),
                box: { type: "object", fields: { c: field() } },
              },
            },
          },
        },
        {
          version: 2,
          collections: {
            notes: {
              primaryKey: "id",
              fields: {
                id: { type: "string" },
                b: field("a"),
                box: { type: "object", fields: { d: field("c") } },
              },
            },
          },
        },
      ],
    });
    await db.addCollections({
      tags: { schema: { primaryKey: "id", fields: { id: { type: "string" } } } },
    });
    const notes = db.schemas.at(-1)?.collections.notes;
    assert.deepEqual(notes?.fields, {
      id: { type: "string" },
      b: { type: "string" },
      box: { type: "object", fields: { d: { type: "string" } } },
    });
    await db.collection("tags").insert({ id: "x" });
    await db.close();
  });
});
