/**
 * Errors: one class per error name of the spec (`spec/data-model.md` section 10,
 * `spec/storage.md` section 14, `spec/query.md` section 12). Every class extends
 * {@link CairnDBError}, and `code` carries the spec's name, the same in every language. Every
 * error also carries a short `hint` on how to fix it and its `docsAnchor` on the documentation's
 * error page.
 *
 * ```ts
 * try {
 *   await db.collections.products.insert({ id: "tea" });
 * } catch (error) {
 *   if (error instanceof ExistsError) { ... }   // or: error.code === "exists"
 * }
 * ```
 */

import { docsAnchors, type ErrorCode, hints } from "./error-kinds.ts";

export type { ErrorCode };

/** Any error CairnDB reports. `code` is the spec's error name. */
export class CairnDBError extends Error {
  readonly code: ErrorCode;
  /** A short hint for people on how to fix the error, one per code. */
  readonly hint: string;
  /**
   * The error's section on the documentation's error page: `errors#` and the code in lower case
   * with hyphens, such as `errors#invalid-value`.
   */
  readonly docsAnchor: string;

  constructor(code: ErrorCode, message: string) {
    super(message);
    this.code = code;
    this.name = new.target.name;
    this.hint = hints[code] ?? hints.storage;
    this.docsAnchor = docsAnchors[code] ?? docsAnchors.storage;
  }
}

/** The database was written in a storage format newer than this version knows. */
export class FormatTooNewError extends CairnDBError {}
/** The database holds a schema version newer than the newest the app gives. */
export class SchemaTooOldError extends CairnDBError {}
/** A schema, or the list of schema versions, breaks a rule of the data model. */
export class InvalidSchemaError extends CairnDBError {}
/** A schema version changed after it was used, or a change between versions is not allowed. */
export class SchemaChangeNotAllowedError extends CairnDBError {}
/** A value does not fit its field, or a write is malformed. */
export class InvalidValueError extends CairnDBError {}
/** A required field has no value. */
export class RequiredError extends CairnDBError {}
/** An insert gives a key that a live record already has. */
export class ExistsError extends CairnDBError {}
/** A write names a record that does not exist. */
export class NotFoundError extends CairnDBError {}
/** A device's own counter total would leave 64 bits. */
export class CounterOverflowError extends CairnDBError {}
/** The schema uses something this version does not support yet, such as `text` fields. */
export class NotSupportedError extends CairnDBError {}
/** The storage failed: SQLite, OPFS or the file system. The message says what failed. */
export class StorageError extends CairnDBError {}
/** `resolve` or `resolveDelete` found no open conflict to resolve. */
export class NoConflictError extends CairnDBError {}
/** A received transaction was made under another schema with the same version number. */
export class SchemaMismatchError extends CairnDBError {}
/** A received transaction is not in the canonical encoding. */
export class InvalidEncodingError extends CairnDBError {}
/** A received transaction uses write ids this device holds for a different transaction. */
export class WriteIdReusedError extends CairnDBError {}
/** A query's shape is wrong, or it does not fit the schema. */
export class InvalidQueryError extends CairnDBError {}
/** `requireIndex` is on and no index is usable for a query. */
export class NoIndexError extends CairnDBError {}
/** In development mode, a migration function failed while the database moved to a new version. */
export class MigrationFailedError extends CairnDBError {}
/** The device's storage is full; nothing was written and the database is still usable. */
export class StorageFullError extends CairnDBError {}
/** The database is open elsewhere: in another tab, process or connection. */
export class DatabaseLockedError extends CairnDBError {}
/** A call was made on a database after it was closed or deleted. */
export class DatabaseClosedError extends CairnDBError {}
/** The key or secret given does not open an encrypted database's key file. */
export class WrongKeyError extends CairnDBError {}
/** The key store has no key for an encrypted database, or the person cancelled. */
export class KeyUnavailableError extends CairnDBError {}
/** An encrypted database or object names an encryption suite this version does not know. */
export class UnsupportedSuiteError extends CairnDBError {}
/** A database that holds data cannot join a database that syncs. */
export class DatabaseNotEmptyError extends CairnDBError {}
/** A sync step needs this device to be current, and it was removed. */
export class DeviceRemovedError extends CairnDBError {}
/** A pairing did not finish; the message says why. */
export class PairingFailedError extends CairnDBError {}
/** An attachment's content does not fit the attachment; every later read of it fails too. */
export class TamperedError extends CairnDBError {}
/** An attachment's content is not on the device and cannot be had; `reason` says why. */
export class AttachmentUnavailableError extends CairnDBError {
  /**
   * `offline` (sync is off, or the relay cannot be reached), `notFound` (the relay does not
   * have it, or not yet) or `noStore` (it is on another device, and content does not sync).
   * `readAttachment` waits while the reason is `downloading`. `undefined` for a reason this
   * version does not know.
   */
  get reason(): "offline" | "notFound" | "noStore" | "downloading" | undefined {
    // The message starts with the reason (`spec/data-model.md` section 10).
    const match = /^(offline|notFound|noStore|downloading):/.exec(this.message);
    return match?.[1] as "offline" | undefined;
  }
}

const classes: Record<ErrorCode, new (code: ErrorCode, message: string) => CairnDBError> = {
  formatTooNew: FormatTooNewError,
  schemaTooOld: SchemaTooOldError,
  invalidSchema: InvalidSchemaError,
  schemaChangeNotAllowed: SchemaChangeNotAllowedError,
  invalidValue: InvalidValueError,
  required: RequiredError,
  exists: ExistsError,
  notFound: NotFoundError,
  counterOverflow: CounterOverflowError,
  notSupported: NotSupportedError,
  storage: StorageError,
  noConflict: NoConflictError,
  schemaMismatch: SchemaMismatchError,
  invalidEncoding: InvalidEncodingError,
  writeIdReused: WriteIdReusedError,
  invalidQuery: InvalidQueryError,
  noIndex: NoIndexError,
  migrationFailed: MigrationFailedError,
  storageFull: StorageFullError,
  databaseLocked: DatabaseLockedError,
  databaseClosed: DatabaseClosedError,
  wrongKey: WrongKeyError,
  keyUnavailable: KeyUnavailableError,
  unsupportedSuite: UnsupportedSuiteError,
  databaseNotEmpty: DatabaseNotEmptyError,
  deviceRemoved: DeviceRemovedError,
  pairingFailed: PairingFailedError,
  tampered: TamperedError,
  attachmentUnavailable: AttachmentUnavailableError,
};

/** An error as it crosses from the wasm core or a Worker: the spec name and a message. */
export interface ErrorData {
  code: string;
  message: string;
}

/** Whether `value` has the shape of {@link ErrorData}. */
export function isErrorData(value: unknown): value is ErrorData {
  return (
    typeof value === "object" &&
    value !== null &&
    typeof (value as ErrorData).code === "string" &&
    typeof (value as ErrorData).message === "string"
  );
}

/** The typed error for `data`. An unknown code becomes a {@link StorageError}. */
export function toError(data: ErrorData): CairnDBError {
  const code = (Object.hasOwn(classes, data.code) ? data.code : "storage") as ErrorCode;
  return new classes[code](code, data.message);
}

/** Any thrown value as {@link ErrorData}, for sending across a Worker boundary. */
export function toErrorData(error: unknown): ErrorData {
  if (error instanceof CairnDBError) return { code: error.code, message: error.message };
  if (isErrorData(error)) return { code: error.code, message: error.message };
  const message = error instanceof Error ? error.message : String(error);
  return { code: "storage", message };
}

/** Rethrows anything a connection rejects with as a typed error. */
export function typed(error: unknown): never {
  if (error instanceof CairnDBError) throw error;
  if (isErrorData(error)) throw toError(error);
  throw error;
}

/**
 * Gets each error thrown by the app's own functions that the database calls back: event and
 * live query listeners, and the log callback. See `onListenerError` of `createDatabase`.
 */
export type ListenerErrorHandler = (error: unknown) => void;

/**
 * Reports an error thrown by an app's listener without breaking the database: to `handler` if
 * the app gave one, else to `reportError` where there is one, else to `console.error`. An error
 * `handler` throws itself is reported in the default way.
 */
export function reportListenerError(error: unknown, handler?: ListenerErrorHandler): void {
  if (handler) {
    try {
      handler(error);
      return;
    } catch (thrown) {
      // Both are kept: the listener's error, and the handler's own.
      reportByDefault(error);
      reportByDefault(thrown);
      return;
    }
  }
  reportByDefault(error);
}

function reportByDefault(error: unknown): void {
  const report = (globalThis as { reportError?: (e: unknown) => void }).reportError;
  if (report) report(error);
  else console.error(error);
}
