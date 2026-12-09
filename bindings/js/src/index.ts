/**
 * CairnDB for JavaScript and TypeScript: what every platform shares. Import from `cairndb`,
 * which adds `createDatabase` for the platform (Node, or browsers).
 */

export {
  type Change,
  Collection,
  CountQuery,
  Database,
  type DatabaseEvents,
  type DatabaseOptions,
  type DatabaseWith,
  type DeleteConflict,
  type Doc,
  type ErrorListener,
  type FieldConflict,
  FindOneQuery,
  FindQuery,
  type HistoryEntry,
  type QueryInput,
  type RecordMethods,
  type Results,
  type StorageKind,
  type Subscription,
  type Transaction,
  type TransactionCollection,
} from "./database.ts";
export type { RuleFunction, RuleInput } from "./engine.ts";
export * from "./errors.ts";
export type { DeletionData, VersionData, WriteId } from "./protocol.ts";
export type * from "./schema.ts";

/** The version of this package, shared by every CairnDB crate and package. */
export const VERSION = "0.0.0";
