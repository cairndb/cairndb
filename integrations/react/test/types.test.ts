/**
 * The hooks' types follow the database's schema. These checks run when TypeScript checks the
 * package (`pnpm run typecheck`); at run time the test only makes the hooks.
 */
import assert from "node:assert/strict";
import { test } from "node:test";
import type { createDatabase } from "cairndb";
import {
  type CollectionRecord,
  createHooks,
  type LiveResult,
  type RecordConflicts,
} from "../src/index.ts";

/** Fails to compile unless `A` and `B` are the same type. */
type Equal<A, B> =
  (<T>() => T extends A ? 1 : 2) extends <T>() => T extends B ? 1 : 2 ? true : false;
function expectType<T extends true>(_: T): void {}

const open = (create: typeof createDatabase) =>
  create({
    name: "types",
    collections: {
      notes: {
        schema: {
          primaryKey: "id",
          fields: {
            id: { type: "string" },
            title: { type: "string", required: true },
            views: { type: "counter" },
          },
        },
      },
    },
  });
type NotesDatabase = Awaited<ReturnType<typeof open>>;

test("hooks are typed by the database", () => {
  const hooks = createHooks<NotesDatabase>();
  assert.equal(typeof hooks.useQuery, "function");
  // Types only: never called, since hooks run inside components.
  void (() => {
    const notes = hooks.useQuery("notes");
    if (notes.status === "ready") {
      const first = notes.data[0];
      if (first) {
        expectType<Equal<typeof first.title, string>>(true);
        expectType<Equal<typeof first.views, bigint>>(true);
        expectType<Equal<typeof first.inConflict, boolean>>(true);
        expectType<Equal<typeof first, CollectionRecord<NotesDatabase, "notes">>>(true);
      }
    }
    const suspended = hooks.useQuery("notes", undefined, { suspense: true });
    expectType<Equal<typeof suspended.status, "ready">>(true);
    // A hook that is not enabled cannot suspend.
    // @ts-expect-error: `enabled: false` with `suspense: true`.
    hooks.useQuery("notes", undefined, { suspense: true, enabled: false });
    const enabled = Math.random() > 0.5;
    const maybe = hooks.useQuery("notes", undefined, { enabled, retry: { times: 2 } });
    expectType<Equal<typeof maybe, LiveResult<CollectionRecord<NotesDatabase, "notes">[]>>>(true);
    const note = hooks.useRecord("notes", "a", { suspense: true });
    expectType<Equal<typeof note.data extends { title: string } | undefined ? true : false, true>>(
      true,
    );
    const count = hooks.useCount("notes");
    expectType<Equal<typeof count, LiveResult<number>>>(true);
    const conflicts = hooks.useConflicts("notes", "a");
    expectType<Equal<typeof conflicts, LiveResult<RecordConflicts | undefined>>>(true);
    const db = hooks.useDatabase();
    expectType<Equal<typeof db, NotesDatabase | undefined>>(true);
    // @ts-expect-error: no such collection.
    hooks.useQuery("missing");
  });
});

test("the untyped hooks take any collection", async () => {
  const untyped = await import("../src/index.ts");
  void (() => {
    const result = untyped.useQuery("anything");
    if (result.status === "ready") {
      const first = result.data[0];
      if (first) {
        expectType<Equal<typeof first.someField, unknown>>(true);
      }
    }
  });
  assert.equal(typeof untyped.useQuery, "function");
});
