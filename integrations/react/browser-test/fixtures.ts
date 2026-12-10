/**
 * What the browser test cases share: the test database, the hooks typed by it, and checks that
 * throw when they fail.
 */
import { act, configure, screen } from "@testing-library/react";
import { createTestDatabase } from "cairndb/testing";
import { createHooks, type LiveResult } from "../src/index.ts";

export type NotesDatabase = Awaited<ReturnType<typeof notesDatabase>>;

configure({ asyncUtilTimeout: 10_000 });

/** The databases the running case opened; `runCase` closes them when it ends. */
export const opened: { close(): Promise<void> }[] = [];

let next = 0;

/** A database name no other case has used, starting with `prefix`. */
export function testName(prefix: string): string {
  return `${prefix}${next++}`;
}

/** A test database with one collection, `notes`. */
export async function notesDatabase(device = "A") {
  const db = await createTestDatabase({
    device,
    name: testName("notes"),
    collections: {
      notes: {
        schema: {
          primaryKey: "id",
          fields: {
            id: { type: "string" },
            title: { type: "string", required: true },
            tag: { type: "string" },
            views: { type: "counter" },
          },
          indexes: [["title"], ["tag"]],
        },
      },
    },
  });
  opened.push(db);
  return db;
}

export const { CairnDBProvider, useQuery, useRecord, useCount, useConflicts, useDatabase } =
  createHooks<NotesDatabase>();

export function check(condition: unknown, message: string): asserts condition {
  if (!condition) throw new Error(`check failed: ${message}`);
}

export function equal(actual: unknown, expected: unknown, message: string): void {
  const a = JSON.stringify(actual);
  const e = JSON.stringify(expected);
  if (a !== e) throw new Error(`check failed: ${message}: got ${a}, expected ${e}`);
}

export function texts(role: string): string[] {
  return screen.queryAllByRole(role).map((element) => element.textContent ?? "");
}

/** Waits for the Worker to answer everything sent before, then for React to render. */
export async function settle(db: NotesDatabase): Promise<void> {
  await db.collections.notes.count().exec();
  await act(() => new Promise((resolve) => setTimeout(resolve, 50)));
}

export function status(result: LiveResult<unknown>): string {
  return result.status === "error" ? `error: ${result.error.message}` : result.status;
}
