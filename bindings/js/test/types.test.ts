/**
 * The types derived from a schema. These checks run when TypeScript checks the package
 * (`pnpm run typecheck`); the test itself only opens the database.
 */
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  type BulkResult,
  Collection,
  type CollectionsInput,
  createDatabase,
  type Database,
  type FindQuery,
  type RecordMethods,
  type WriteResult,
} from "../src/node.ts";
import { wasmMissing } from "./wasm-available.ts";

/** Fails to compile unless `A` and `B` are the same type. */
type Equal<A, B> =
  (<T>() => T extends A ? 1 : 2) extends <T>() => T extends B ? 1 : 2 ? true : false;
function expectType<T extends true>(_: T): void {}

test("types follow the schema", { skip: wasmMissing() }, async () => {
  const db = await createDatabase({
    name: "types",
    collections: {
      notes: {
        schema: {
          primaryKey: "id",
          fields: {
            id: { type: "string" },
            title: { type: "string", required: true },
            body: { type: "string" },
            views: { type: "counter" },
            total: { type: "counter", scale: 2 },
            size: { type: "integer" },
            at: { type: "date" },
            tags: { type: "array", items: "string", conflicts: "set" },
            meta: {
              type: "object",
              fields: { lang: { type: "string" }, hits: { type: "counter" } },
            },
          },
        },
      },
    },
  });
  const note = await db.collections.notes.get("x");
  if (note) {
    expectType<Equal<typeof note.id, string>>(true);
    expectType<Equal<typeof note.title, string>>(true);
    expectType<Equal<typeof note.body, string | undefined>>(true);
    expectType<Equal<typeof note.views, bigint>>(true);
    expectType<Equal<typeof note.total, string>>(true);
    expectType<Equal<typeof note.size, bigint | undefined>>(true);
    expectType<Equal<typeof note.at, bigint | undefined>>(true);
    expectType<Equal<typeof note.tags, string[]>>(true);
    expectType<Equal<typeof note.inConflict, boolean>>(true);
  }
  // @ts-expect-error: `title` is required.
  void (() => db.collections.notes.insert({ id: "a" }));
  // @ts-expect-error: no such field.
  void (() => db.collections.notes.insert({ title: "a", colour: "red" }));
  // @ts-expect-error: a string is not an integer.
  void (() => db.collections.notes.update("a", { size: "big" }));
  void (() =>
    db.collections.notes.insert({
      title: "a",
      size: 1,
      at: new Date(),
      total: "1.50",
      tags: ["x"],
    }));
  // @ts-expect-error: no such collection.
  void db.collections.missing;

  // Upserts need the key; counters, sets and conflicts take their own field paths.
  void (() => db.collections.notes.upsert({ id: "a", title: "a" }));
  void (() => db.collections.notes.upsert({ id: "a", size: 2 }));
  // @ts-expect-error: an upsert needs the key.
  void (() => db.collections.notes.upsert({ title: "a" }));
  void (() => db.collections.notes.add("a", "views", 1));
  void (() => db.collections.notes.add("a", "meta.hits", 1));
  // @ts-expect-error: `size` is not a counter.
  void (() => db.collections.notes.add("a", "size", 1));
  void (() => db.collections.notes.setAdd("a", "tags", "x"));
  // @ts-expect-error: the set holds strings.
  void (() => db.collections.notes.setAdd("a", "tags", 1));
  // @ts-expect-error: `body` is not a set.
  void (() => db.collections.notes.setRemove("a", "body", "x"));
  void (() => db.collections.notes.resolve("a", "meta.lang", "en"));
  // @ts-expect-error: no such field.
  void (() => db.collections.notes.resolve("a", "colour", "red"));
  // None of them can be made with `new`, whatever it is given: a database comes from
  // `createDatabase`, a collection from its database, a query from its collection.
  type Constructible<C> = C extends new (...args: never[]) => unknown ? true : false;
  expectType<Equal<Constructible<typeof Database>, false>>(true);
  expectType<Equal<Constructible<typeof Collection>, false>>(true);
  expectType<Equal<Constructible<typeof FindQuery>, false>>(true);
  // A set by its object's rule, and a schema TypeScript knows only in general.
  const more = await createDatabase({
    name: "types-more",
    collections: {
      lists: {
        schema: {
          primaryKey: "id",
          fields: {
            id: { type: "string" },
            plain: { type: "array", items: "string", conflicts: "lastWins" },
            box: {
              type: "object",
              conflicts: "set",
              fields: { labels: { type: "array", items: "integer" } },
            },
          },
        },
      },
    },
  });
  void (() => more.collections.lists.setAdd("a", "box.labels", 3n));
  // @ts-expect-error: `plain` merges by `lastWins`, so it is not a set.
  void (() => more.collections.lists.setAdd("a", "plain", "x"));
  const general: CollectionsInput = {
    any: { schema: { primaryKey: "id", fields: { id: { type: "string" } } } },
  };
  const loose = await createDatabase({ name: "types-loose", collections: general });
  void (() => loose.collection("any").add("a", "any.path", 1));

  // A transaction's body may return a list of its writes: their results come back typed.
  void (async () => {
    const [key, items, none] = await db.transaction((tx) => {
      tx.notes.add("a", "views", 1);
      // @ts-expect-error: `title` is not a counter, inside a transaction either.
      tx.notes.add("a", "title", 1);
      return [
        tx.notes.insert({ title: "b" }),
        tx.notes.bulkUpsert([{ id: "c", title: "c" }]),
        tx.notes.update("a", { body: "x" }),
      ];
    });
    expectType<Equal<typeof key, string>>(true);
    expectType<Equal<typeof items, BulkResult[]>>(true);
    expectType<Equal<typeof none, undefined>>(true);
    // Without a returned list: every write's result.
    const all = await db.transaction((tx) => {
      tx.notes.insert({ title: "d" });
    });
    expectType<Equal<typeof all, WriteResult[]>>(true);
  });
  await db.close();
});

test("collections named like members are reached through db.collections", {
  skip: wasmMissing(),
}, async () => {
  const db = await createDatabase({
    name: "types-clash",
    collections: {
      // Named like a member every object has.
      toString: { schema: { primaryKey: "id", fields: { id: { type: "string" } } } },
      // Named like the field Database.name.
      name: { schema: { primaryKey: "id", fields: { id: { type: "string" } } } },
      // Named like Database.export, and with a field named like a record's method.
      export: {
        schema: {
          primaryKey: "id",
          fields: { id: { type: "string" }, conflicts: { type: "string" } },
        },
      },
    },
  });
  // Every name is a collection's in `db.collections`, also those of members.
  assert.ok(db.collections.toString instanceof Collection);
  await db.collections.toString.insert({ id: "a" });
  await db.collections.name.insert({ id: "a" });
  assert.equal(await db.collections.toString.count().exec(), 1);
  assert.equal(db.collections.name, db.collection("name"));
  // The database's own members stay its own.
  assert.equal(db.name, "types-clash");
  assert.equal(typeof `${db}`, "string");
  assert.equal(typeof db.export, "function");
  // @ts-expect-error: `db.name` is the database's name; collections are not its properties.
  void db.name.insert;
  const exported = db.collection("export");
  await exported.insert({ id: "a", conflicts: "none" });
  const record = await exported.get("a");
  assert.equal(record?.conflicts, "none");
  if (record) {
    // The field hides the method of the same name, and the type says so.
    const text: string | undefined = record.conflicts;
    // @ts-expect-error: not the record's conflict list.
    const list: RecordMethods["conflicts"] = record.conflicts;
    void [text, list];
    expectType<Equal<typeof record.inConflict, boolean>>(true);
  }
  await db.transaction((tx) => {
    tx.export.update("a", { conflicts: "some" });
  });
  assert.equal((await exported.get("a"))?.conflicts, "some");
  await db.close();
});
