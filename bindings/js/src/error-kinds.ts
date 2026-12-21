/**
 * The core's errors (`spec/data-model.md` section 10): written by `scripts/build-wasm.ts` from
 * the core's `ErrorKind::ALL`. Do not edit; build the wasm file again instead.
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
  | "databaseLocked"
  | "databaseClosed"
  | "wrongKey"
  | "keyUnavailable"
  | "unsupportedSuite"
  | "databaseNotEmpty"
  | "deviceRemoved"
  | "pairingFailed"
  | "tampered"
  | "attachmentUnavailable";

/** The hint of each error, as the core gives it. */
export const hints: Record<ErrorCode, string> = {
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
  notSupported:
    "Give `createDatabase` the add-on the message names, or leave out of the schema what this version does not offer.",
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
  databaseClosed:
    "Open the database again, or make the call before closing it: a closed database takes no calls.",
  wrongKey:
    "Give the key, passphrase or other secret this database was encrypted with; nothing was changed.",
  keyUnavailable:
    "The key store has no key for this database, or the person cancelled: ask again, or unlock it another way.",
  unsupportedSuite: "Update the app to a version of CairnDB that knows this encryption suite.",
  databaseNotEmpty:
    "Join with a new, empty database: one that holds data cannot join a database that syncs.",
  deviceRemoved:
    "This device was removed from the database: reset with the recovery words to keep it, or pair it again with a new, empty database.",
  pairingFailed: "Start the pairing again with a new code; the message says why this one failed.",
  tampered:
    "The content does not match the attachment: it was damaged or changed on this device, or the device that put it made it wrong. Put the attachment again from a good copy.",
  attachmentUnavailable:
    "With `downloading`, read it again once sync has downloaded it; with `noStore`, read it on the device that put it, or put it again from there; with `notFound`, put it again from a good copy, or read it again later if the device that put it has not uploaded it yet; with `offline`, start sync if it is stopped, and read again once the store can be reached.",
};

/** The section of each error on the documentation's error page. */
export const docsAnchors: Record<ErrorCode, string> = {
  formatTooNew: "errors#format-too-new",
  schemaTooOld: "errors#schema-too-old",
  invalidSchema: "errors#invalid-schema",
  schemaChangeNotAllowed: "errors#schema-change-not-allowed",
  invalidValue: "errors#invalid-value",
  required: "errors#required",
  exists: "errors#exists",
  notFound: "errors#not-found",
  counterOverflow: "errors#counter-overflow",
  notSupported: "errors#not-supported",
  storage: "errors#storage",
  noConflict: "errors#no-conflict",
  schemaMismatch: "errors#schema-mismatch",
  invalidEncoding: "errors#invalid-encoding",
  writeIdReused: "errors#write-id-reused",
  invalidQuery: "errors#invalid-query",
  noIndex: "errors#no-index",
  migrationFailed: "errors#migration-failed",
  storageFull: "errors#storage-full",
  databaseLocked: "errors#database-locked",
  databaseClosed: "errors#database-closed",
  wrongKey: "errors#wrong-key",
  keyUnavailable: "errors#key-unavailable",
  unsupportedSuite: "errors#unsupported-suite",
  databaseNotEmpty: "errors#database-not-empty",
  deviceRemoved: "errors#device-removed",
  pairingFailed: "errors#pairing-failed",
  tampered: "errors#tampered",
  attachmentUnavailable: "errors#attachment-unavailable",
};
