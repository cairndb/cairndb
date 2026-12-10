/**
 * CairnDB for JavaScript and TypeScript: what every platform shares. Import from `cairndb`,
 * which adds `createDatabase` for the platform (Node, or browsers).
 */

export {
  type BulkResult,
  Collection,
  type CounterOf,
  CountQuery,
  Database,
  type DatabaseEvents,
  type DatabaseOptions,
  type DatabaseWith,
  type DeleteConflict,
  type DeleteDatabaseOptions,
  type ErrorListener,
  type ExportOptions,
  type FieldConflict,
  type FieldOf,
  FindOneQuery,
  FindQuery,
  type HistoryEntry,
  type ImportInput,
  type ImportReport,
  type LiveChange,
  type LiveQuery,
  type LogEntry,
  type LogOptions,
  type QueryInput,
  type RecordMethods,
  type RecordOf,
  type Results,
  type SetItemOf,
  type SetOf,
  type StorageKind,
  type Transaction,
  type TransactionCollection,
  type TransactionResults,
  type TransactionWrite,
  type UpsertOf,
  type WriteResult,
} from "./database.ts";
export type { MigrationFunction, RuleFunction, RuleInput } from "./engine.ts";
export {
  CairnDBError,
  CounterOverflowError,
  DatabaseClosedError,
  DatabaseLockedError,
  type ErrorCode,
  ExistsError,
  FormatTooNewError,
  InvalidEncodingError,
  InvalidQueryError,
  InvalidSchemaError,
  InvalidValueError,
  MigrationFailedError,
  NoConflictError,
  NoIndexError,
  NotFoundError,
  NotSupportedError,
  RequiredError,
  SchemaChangeNotAllowedError,
  SchemaMismatchError,
  SchemaTooOldError,
  StorageError,
  StorageFullError,
  WriteIdReusedError,
} from "./errors.ts";
export type { DeletionData, LogLevel, VersionData, WriteId } from "./protocol.ts";
export type * from "./schema.ts";

/** The version of this package, shared by every CairnDB crate and package. */
export const VERSION = "0.1.0-alpha.1";
