/**
 * Errors: one class per error name of the spec (`spec/data-model.md` section 10,
 * `spec/storage.md` section 14, `spec/query.md` section 12). Every class extends
 * {@link CairnDBError}, and `code` carries the spec's name, the same in every language. Every
 * error also carries a short `hint` on how to fix it and its `docsAnchor` on the documentation's
 * error page.
 *
 * ```ts
 * try {
 *   await db.products.insert({ id: "tea" });
 * } catch (error) {
 *   if (error instanceof ExistsError) { ... }   // or: error.code === "exists"
 * }
 * ```
 */

/** The error names of the spec. */
export type ErrorCode =
  | "formatTooNew"
  | "schemaTooOld"
  | "invalidSchema"
  | "schemaChangeNotAllowed"
  | "invalidValue"
  | "required"
  | "exists"
  | "notFound"
  | "counterOverflow"
  | "notSupported"
  | "storage"
  | "noConflict"
  | "schemaMismatch"
  | "invalidEncoding"
  | "writeIdReused"
  | "invalidQuery"
  | "noIndex"
  | "migrationFailed"
  | "storageFull"
  | "databaseLocked";

/**
 * The hint of each error, as the core gives it (`spec/data-model.md` section 10). The tests
 * check that they are the same.
 */
const hints: Record<ErrorCode, string> = {
  formatTooNew: "Update the app to a version of CairnDB that knows this storage format.",
  schemaTooOld: "A newer version of the app has used this database: update the app.",
  invalidSchema: "Fix the schema as the message says; nothing in it was applied.",
  schemaChangeNotAllowed:
    "Never change a schema version once used; add a new version. To change a field's type, add a new field and fill it with a migration.",
  invalidValue:
    "Check the value against the field's type, and the collection and field names, in the schema.",
  required: "Give the field a value, or make it optional in a new schema version.",
  exists:
    "Use update or upsert to change a record that exists, or leave the key out to get a new one.",
  notFound: "Check the key: the record may have been deleted, on this device or another.",
  counterOverflow:
    "Keep each device's total of the counter within 64 bits, for example with a smaller scale.",
  notSupported: "Use a string field until collaborative text is offered.",
  storage:
    "Check that the database file can be read and written and is not damaged; the message says what failed.",
  noConflict: "Read the record's conflicts again: another write may have resolved this one.",
  schemaMismatch:
    "Two builds of the app use different schemas under one version number: give every change a new version.",
  invalidEncoding:
    "The entry was damaged on the way or made by faulty code: get it again from the sender.",
  writeIdReused:
    "A copy of a database wrote under another copy's device id; the docs on copied databases say what to do.",
  invalidQuery: "Fix the part of the query the message names.",
  noIndex: "Declare an index the query can use, in a new schema version, or turn off requireIndex.",
  migrationFailed:
    "Fix the migration function the message names, or its examples; in release builds the step's outputs keep older values until a retry succeeds.",
  storageFull:
    "Free space on the device or remove data, then try again; nothing was written and the database is still usable.",
  databaseLocked:
    "Close the other connection to this database first: a database file is open once at a time.",
};

/** The docs anchor of an error: `errors#` and its name in lower case with hyphens. */
export function docsAnchor(code: ErrorCode): string {
  return `errors#${code.replace(/[A-Z]/g, (c) => `-${c.toLowerCase()}`)}`;
}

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
    this.docsAnchor = docsAnchor(code);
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
