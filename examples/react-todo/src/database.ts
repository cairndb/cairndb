/** The app's database: one collection of to-do items, and hooks typed by its schema. */
import { createHooks } from "@cairndb/react";
import { createDatabase } from "cairndb";

export function openDatabase() {
  return createDatabase({
    name: "todo",
    collections: {
      todos: {
        schema: {
          primaryKey: "id",
          fields: {
            id: { type: "string" },
            title: { type: "string", required: true },
            done: { type: "boolean", required: true },
          },
          indexes: [["done"]],
        },
      },
    },
  });
}

export type TodoDatabase = Awaited<ReturnType<typeof openDatabase>>;

export const { CairnDBProvider, useDatabase, useQuery, useCount } = createHooks<TodoDatabase>();
