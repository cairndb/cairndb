/**
 * Errors: one class per error name of the spec (`spec/data-model.md` section 10,
 * `spec/storage.md` section 14, `spec/query.md` section 12). Every class extends
 * {@link CairnDBError}, and `code` carries the spec's name, the same in every language.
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
  | "noIndex";

/** Any error CairnDB reports. `code` is the spec's error name. */
export class CairnDBError extends Error {
  readonly code: ErrorCode;

  constructor(code: ErrorCode, message: string) {
    super(message);
    this.code = code;
    this.name = new.target.name;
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
/** The storage failed: SQLite, OPFS, the file system, or another tab holding the database. */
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
