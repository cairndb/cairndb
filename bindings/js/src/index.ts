/**
 * CairnDB for JavaScript and TypeScript: what every platform shares. Import from `cairndb`,
 * which adds `createDatabase` for the platform (Node, or browsers).
 */

export type {
  Attachment,
  AttachmentConflict,
  AttachmentContent,
  AttachmentInfo,
  AttachmentVersion,
  PreparedAttachment,
  PutAttachmentOptions,
  ReadAttachmentOptions,
} from "./attachments.ts";
export type { AttachmentsSupport } from "./attachments-data.ts";
export {
  Collection,
  type CounterOf,
  type FieldOf,
  type HistoryEntry,
  type InsertOptions,
  type SetItemOf,
  type SetOf,
  type UpsertOf,
} from "./collection.ts";
export { type Collections, Database, type DatabaseEvents } from "./database.ts";
export type { Encryption } from "./encryption-data.ts";
export type { MigrationFunction, RuleFunction, RuleInput } from "./engine.ts";
export {
  AttachmentUnavailableError,
  CairnDBError,
  CounterOverflowError,
  DatabaseClosedError,
  DatabaseLockedError,
  DatabaseNotEmptyError,
  DeviceRemovedError,
  type ErrorCode,
  ExistsError,
  FormatTooNewError,
  InvalidEncodingError,
  InvalidQueryError,
  InvalidSchemaError,
  InvalidValueError,
  KeyUnavailableError,
  type ListenerErrorHandler,
  MigrationFailedError,
  NoConflictError,
  NoIndexError,
  NotFoundError,
  NotSupportedError,
  PairingFailedError,
  RequiredError,
  SchemaChangeNotAllowedError,
  SchemaMismatchError,
  SchemaTooOldError,
  StorageError,
  StorageFullError,
  TamperedError,
  UnsupportedSuiteError,
  WriteIdReusedError,
  WrongKeyError,
} from "./errors.ts";
export type { ErrorListener, LiveQuery } from "./live.ts";
export type { LogEntry, LogOptions } from "./log.ts";
export type {
  CheckpointOptions,
  DatabaseOptions,
  DeleteDatabaseOptions,
  Durability,
  LocationOptions,
  StorageKind,
} from "./open.ts";
export type { AttachmentName, DeletionData, LogLevel, VersionData, WriteId } from "./protocol.ts";
export {
  CountQuery,
  FindOneQuery,
  FindQuery,
  type LiveChange,
  type QueryInput,
  type Results,
} from "./queries.ts";
export type { DeleteConflict, FieldConflict, RecordMethods, RecordOf } from "./record.ts";
export type * from "./schema.ts";
export type {
  BulkResult,
  Transaction,
  TransactionCollection,
  TransactionResults,
  TransactionWrite,
  WriteResult,
} from "./transaction.ts";
export type {
  ExportOptions,
  ExportReport,
  ExportStream,
  ImportInput,
  ImportOptions,
  ImportReport,
  OnExisting,
} from "./transfer.ts";

/** The version of this package, shared by every CairnDB crate and package. */
export const VERSION = "0.1.0-alpha.1";
