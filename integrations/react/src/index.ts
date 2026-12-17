/**
 * React hooks for CairnDB: live queries that re-render a component when, and only when, their
 * result changes. Built on `useSyncExternalStore`, so they suit concurrent rendering, Suspense
 * and server rendering (where there is no database, and the hooks give `loading`).
 *
 * ```tsx
 * import { createDatabase } from "cairndb";
 *
 * // Outside any component: a component that renders again must not open it again.
 * const database = createDatabase({ name: "notes", collections });
 *
 * <CairnDBProvider database={database}>
 *   <Notes />
 * </CairnDBProvider>
 *
 * function Notes() {
 *   const notes = useQuery("notes", { sort: [{ title: "asc" }] });
 *   if (notes.status !== "ready") return <p>Loading</p>;
 *   return notes.data.map((note) => <p key={note.id}>{note.title}</p>);
 * }
 * ```
 */

import { createHooks } from "./hooks.ts";

export {
  type CollectionName,
  type CollectionRecord,
  createHooks,
  type Hooks,
  type HooksOptions,
  type LiveOptions,
  type ProviderProps,
  type RecordConflicts,
  type RetryOption,
  type ShapesOf,
  type SuspenseOptions,
} from "./hooks.ts";
export type { ErrorResult, LiveResult, LoadingResult, ReadyResult } from "./live.ts";

/** The provider and hooks without types from a schema: any collection name, records loosely typed. */
export const { CairnDBProvider, useDatabase, useQuery, useRecord, useCount, useConflicts } =
  createHooks();
