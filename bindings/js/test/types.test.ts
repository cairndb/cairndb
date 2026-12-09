/**
 * The types derived from a schema. These checks run when TypeScript checks the package
 * (`pnpm run typecheck`); the test itself only opens the database.
 */
import { test } from "node:test";
import { createDatabase } from "../src/node.ts";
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
            meta: { type: "object", fields: { lang: { type: "string" } } },
          },
        },
      },
    },
  });
  const note = await db.notes.get("x");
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
  void (() => db.notes.insert({ id: "a" }));
  // @ts-expect-error: no such field.
  void (() => db.notes.insert({ title: "a", colour: "red" }));
  // @ts-expect-error: a string is not an integer.
  void (() => db.notes.update("a", { size: "big" }));
  void (() => db.notes.insert({ title: "a", size: 1, at: new Date(), total: "1.50", tags: ["x"] }));
  // @ts-expect-error: no such collection.
  void db.missing;
  await db.close();
});
