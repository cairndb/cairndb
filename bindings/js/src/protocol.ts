/**
 * The messages between the API (on the page's main thread, or in Node) and the engine that owns
 * the database (in a Worker, possibly another tab's, or in the same Node process). Every value
 * in them survives structured cloning: `bigint`, `Uint8Array`, plain objects and arrays.
 */

import type { EncryptionBuild, EncryptionParts } from "./encryption-data.ts";
import type { ErrorData } from "./errors.ts";
import type { LogOptions } from "./log.ts";
import type { OnExisting } from "./transfer.ts";

/** One write of a transaction. */
export type WriteOp =
  | {
      op: "insert";
      collection: string;
      values: object;
      /** Prepared attachments to put with the record: their handles, by attachment id. */
      attachments?: Record<string, string> | undefined;
    }
  | { op: "upsert"; collection: string; values: object }
  | { op: "bulkInsert" | "bulkUpsert"; collection: string; records: object[] }
  | { op: "bulkDelete"; collection: string; keys: string[] }
  | { op: "update"; collection: string; key: string; values: object }
  | { op: "delete"; collection: string; key: string }
  | { op: "add"; collection: string; key: string; field: string; amount: unknown }
  | { op: "setAdd" | "setRemove"; collection: string; key: string; field: string; value: unknown }
  | { op: "resolve"; collection: string; key: string; field: string; value: unknown }
  | { op: "resolveDelete"; collection: string; key: string; keep: boolean }
  | { op: "restore"; collection: string; key: string; field: string; write: WriteId }
  | {
      op: "putAttachment";
      collection: string;
      key: string;
      id?: string | undefined;
      attachment: string;
    }
  | { op: "removeAttachment"; collection: string; key: string; id: string }
  /** With the handle of a prepared attachment, a version's write, or neither to remove it. */
  | {
      op: "resolveAttachment";
      collection: string;
      key: string;
      id: string;
      attachment?: string | undefined;
      write?: WriteId | undefined;
    };

/** The three reads (`spec/query.md` section 7). */
export type ReadKind = "find" | "findOne" | "count";

/**
 * The query options of the database that sends a read (`spec/query.md` section 10.3). Each read
 * carries its own, so that every tab's options apply to its own reads, whichever tab holds the
 * database.
 */
export interface QueryOptions {
  requireIndex: boolean;
  development: boolean;
}

/** What the API asks the engine. Queries are JSON text (see `json.ts`). */
export type Request =
  /** Opens the database with these schema versions, or moves it to them. */
  | { op: "schemas"; schemas: string; rules?: string | undefined }
  | { op: "write"; ops: WriteOp[]; request?: string | undefined }
  | { op: "get"; collection: string; key: string }
  | {
      op: "find" | "findOne";
      collection: string;
      query: string;
      after?: string | undefined;
      options: QueryOptions;
    }
  | { op: "count"; collection: string; query: string; options: QueryOptions }
  | {
      op: "subscribe";
      subscription: number;
      collection: string;
      query: string;
      read: ReadKind;
      options: QueryOptions;
    }
  | { op: "unsubscribe"; subscription: number }
  | { op: "conflicts" | "history"; collection: string; key: string }
  | { op: "schemaVersion" | "deviceId" | "versionVector" | "checkDerivedTables" }
  | { op: "entriesSince"; vector: [string, number][] }
  | { op: "apply"; entries: Uint8Array[] }
  | { op: "setTestTime"; time: number }
  | { op: "explain"; collection: string; query: string; read: ReadKind }
  | { op: "retryMigrations" }
  /** Sends the export's text as `exportChunk` events of stream `stream`; answers its report. */
  | {
      op: "export";
      collections?: string[] | undefined;
      conflicts?: boolean | undefined;
      setAside?: boolean | undefined;
      stream: number;
    }
  /** Reads an export's UTF-8 text, given in order; answers the import's report. */
  | {
      op: "import";
      chunks: Uint8Array[];
      onExisting: OnExisting;
      maxLineBytes?: number | undefined;
    }
  /**
   * An import whose text comes in pieces, which wait in the database file: `importBegin`
   * answers the import's number, `importChunk` adds a piece, `importFinish` reads them as one
   * import and answers its report, `importAbort` drops them. Only the session that began an
   * import may use its number.
   */
  | { op: "importBegin"; onExisting: OnExisting; maxLineBytes?: number | undefined }
  | { op: "importChunk"; import: number; chunk: Uint8Array }
  | { op: "importFinish" | "importAbort"; import: number }
  /**
   * Closes the database and deletes it. In browsers, it waits up to `wait` milliseconds
   * (default 5000) for tabs that hold it and do not answer.
   */
  | { op: "deleteDatabase"; wait?: number | undefined }
  /**
   * Between a browser's tabs: the bytes of the database's key file (`undefined` if it has none),
   * which a tab that does not hold the database checks its own `encryption` against.
   */
  | { op: "keyFile" }
  /** A call of `db.sync`, run by the engine's sync driver (`sync-driver.ts`). */
  | { op: "sync"; call: SyncCall; args: unknown[] }
  | AttachmentRequest
  | { op: "close" };

/**
 * The requests about attachments (`engine-attachments.ts`). What spans several of them is named
 * by a handle the asking side makes: a string never used twice, in any tab.
 */
export type AttachmentRequest =
  /** Content to prepare comes in pieces; `attachmentFinish` answers its type, size and hash. */
  | {
      op: "attachmentBegin";
      handle: string;
      collection: string;
      type: string;
      size: number;
      paddingMinimum?: number | undefined;
    }
  | { op: "attachmentChunk"; handle: string; chunk: Uint8Array }
  | { op: "attachmentFinish" | "attachmentDiscard"; handle: string }
  | { op: "attachments" | "attachmentConflicts"; collection: string; key: string }
  /** Opens content to read. Content not on the device is asked for from sync, and the read
   * asks again with `again` until it is there (`ReadTry` in the facade). */
  | ({ op: "attachmentOpen"; handle: string; again: boolean } & AttachmentName)
  | { op: "attachmentNext"; handle: string; length: number }
  | { op: "attachmentEnd"; handle: string }
  | ({ op: "attachmentRelease" } & AttachmentName);

/** An attachment of a record, by name. */
export interface AttachmentName {
  collection: string;
  /** The record's key. */
  key: string;
  /** The attachment id. */
  id: string;
}

/** The calls of `db.sync`, as they cross to the engine. */
export type SyncCall =
  | "create"
  | "forPairing"
  | "recover"
  | "start"
  | "stop"
  | "syncNow"
  | "flush"
  | "status"
  | "fingerprint"
  | "syncId"
  | "setAppToken"
  | "giveAdmission"
  | "clearNotices"
  | "startPairing"
  | "pairWithCode"
  | "confirmPairing"
  | "cancelPairing"
  | "removeDevices"
  | "leave"
  | "cancelChange"
  | "reset"
  | "sendReset"
  | "previewStartOver"
  | "startOver";

/**
 * Sync as it crosses to the engine (`cairndb/sync`'s `sync` function): plain data. When the
 * app gives no `keyWrap`, a browser's Worker gives the wasm side a key it derives, as a handle.
 */
export interface SyncWire {
  /** The relay's origin, such as `https://relay.example.org`. */
  relay: string;
  /** The sync options of `spec/sync.md` section 16, as the wasm crate reads them. */
  options?: Record<string, unknown> | undefined;
  /** Whether a database that synced before starts syncing when it opens. Default true. */
  start?: boolean | undefined;
  /** The app's sign-in token at the open, if any. */
  appToken?: string | undefined;
  /** The build that syncs: the encryption build's glue and wasm file. */
  build: { glue: string; wasm: string };
  /** The key the device keys' seeds are sealed with in the write-number record, if any. */
  keyWrap?: Uint8Array | undefined;
  /** Node: the device keys are kept unsealed on purpose (`deviceKeysKey: false`). */
  unsealed?: boolean | undefined;
  /** The app keeps the database file plain on disk on purpose (`encryption: false`). */
  plainOnDisk?: boolean | undefined;
}

/**
 * What the app last chose by the calls of `db.sync` since the database was opened: it holds until
 * no tab has the database open, in place of the options `start` and `appToken`. The token is a
 * secret: it is kept in memory only, and never logged.
 */
export interface SyncChoice {
  /** Counts the choices: of two, the one with the higher number is the later one. */
  version: number;
  /** Whether sync is on, once the app turned it on or off. */
  start?: boolean;
  /** The app's sign-in token, once the app gave one or took it back. */
  appToken?: { token: string | undefined };
}

/** The result of one item of a bulk write: its key, or the error that left it out. */
export type BulkItemData = { key: string } | { error: ErrorData };

/** A write id: the device and its write number (`spec/merge-rules.md` section 3.1). */
export interface WriteId {
  device: string;
  number: number;
}

/** One current version of a field in conflict. */
export interface VersionData {
  /** The value; `undefined` if the write unset the field. */
  value: unknown;
  /** Who made the write; `undefined` until shared spaces arrive. */
  author: string | undefined;
  /** The device that made it, as 32 hex digits. */
  device: string;
  /** When: milliseconds since 1970 (the wall part of its clock reading). */
  time: number;
  write: WriteId;
}

/** One field's open conflict (`spec/merge-rules.md` section 6.1). */
export interface FieldConflictData {
  /** The value before the competing changes; `undefined` if there was none. */
  base: unknown;
  /** The competing versions, in write order, latest last. */
  versions: VersionData[];
  /** The value the field shows meanwhile: the latest version's. */
  provisional: unknown;
}

/** One delete of a delete conflict. */
export interface DeletionData {
  author: string | undefined;
  device: string;
  time: number;
  write: WriteId;
}

/** A record's open conflicts. */
export interface ConflictsData {
  /** Field conflicts by field path. */
  fields: Record<string, FieldConflictData>;
  /** The delete conflict, if the record has one (`spec/merge-rules.md` section 8). */
  delete?: { deletes: DeletionData[] };
}

/** A record as the engine sends it. */
export interface RecordData {
  key: string;
  values: Record<string, unknown>;
  inConflict: boolean;
  conflicts?: ConflictsData;
}

/** One change of a live `find` or `findOne` result (`spec/query.md` section 11). */
export type ChangeData =
  | { type: "added"; index: number; record: RecordData }
  | { type: "removed"; index: number; key: string }
  | { type: "moved"; key: string; from: number; to: number }
  | { type: "changed"; index: number; record: RecordData };

/** What the engine tells the API without being asked. */
export type EngineEvent =
  | {
      type: "live";
      subscription: number;
      records?: RecordData[];
      count?: number;
      changes: ChangeData[];
    }
  | { type: "ended"; subscription: number; error: ErrorData }
  | {
      type: "ruleFailure";
      collection: string;
      key: string;
      field: string;
      rule: string;
      message: string;
    }
  | { type: "quarantine"; version: number; transactions: number; own: boolean }
  | { type: "startOverProgress"; done: number; total: number }
  | { type: "migrationProgress"; version: number; translated: number; total: number }
  | {
      type: "migrationFailed";
      version: number;
      collection: string;
      key: string;
      step: number;
      write: WriteId;
      message: string;
    }
  | {
      type: "log";
      level: LogLevel;
      database: string;
      event: string;
      message: string;
    }
  | { type: "exportChunk"; stream: number; chunk: Uint8Array }
  /** Sync's status changed (`spec/sync.md` section 15); the fields are the status's. */
  | ({ type: "syncStatus" } & Record<string, unknown>)
  /** A pairing's step (`spec/sync.md` section 9). */
  | ({ type: "pairing"; pairing: number; kind: string } & Record<string, unknown>)
  /** A recovery's step (`spec/sync.md` section 7.3). */
  | ({ type: "recovery" } & Record<string, unknown>)
  /** Sync downloaded the content of these attachments. */
  | { type: "attachmentDownloaded"; attachments: AttachmentName[] }
  /** The relay's admission token is needed to create the database `syncId` there. */
  | { type: "admissionNeeded"; syncId: string }
  | { type: "syncIdentityNeeded" }
  | { type: "syncJoinFailed"; error: { code: string; reason: string } }
  | { type: "syncStartFailed"; error: { code: string; message: string } }
  | {
      type: "slowQuery";
      collection: string;
      fields: string[];
      suggestedIndex: string[];
      message: string;
    };

/** The levels of log entries, most important first (`spec/data-model.md` section 13). */
export type LogLevel = "error" | "warn" | "info" | "debug";

/** How the API reaches an engine: in the same process, or through a Worker. */
export interface Connection {
  /** Sends a request; resolves with its result, or rejects with a typed error. */
  request(request: Request): Promise<unknown>;
  /** Receives the engine's events. Called once, before any request. */
  listen(listener: (event: EngineEvent) => void): void;
  /** Closes the database and frees its resources. */
  close(): Promise<void>;
  /**
   * Says that the app was told the open failed (a request of opening took longer than
   * `timeout`), so that the host stops at its next step and says, until it let go, that it is
   * letting go.
   */
  giveUp?(): void;
}

/** How a platform opens a connection, and deletes a database that is not open. */
export interface Connector {
  connect(options: ConnectOptions): Promise<Connection>;
  /** Deletes the database these options name, without opening it. */
  deleteDatabase(options: DeleteOptions): Promise<void>;
  /**
   * Turns encryption on or off, or changes the key, of the database these options name, which
   * must not be open (`spec/encryption.md` section 5.8).
   */
  changeFiles?(options: ChangeFilesOptions): Promise<void>;
}

/** A change of a closed database's files: what `cairndb/encryption`'s copies ask. */
export interface ChangeFilesOptions {
  location: DeleteOptions;
  change: "encrypt" | "decrypt" | "changeKey";
  /** How the database is unlocked now; none for a plain database. */
  from?: EncryptionParts | undefined;
  /** The encryption of the copy; none to make it plain. */
  to?: EncryptionParts | undefined;
}

/** What a connector needs to delete a database. */
export interface DeleteOptions extends PlaceOptions {
  name: string;
  storage: "opfs" | "file" | "memory";
  path?: string | undefined;
  deviceFolder?: string | undefined;
  /** The app's log settings, told what deleting or changing the files logs. */
  log?: LogOptions | undefined;
}

/** Where the package's files and a browser's databases are, and how OPFS is waited for. */
export interface PlaceOptions {
  /** Browsers: the OPFS folder of the databases. Default `cairndb`. */
  folder?: string | undefined;
  /** Browsers: how often, and how far apart in milliseconds, OPFS is tried while held. */
  opfsRetry?: { tries?: number | undefined; delay?: number | undefined } | undefined;
  /** The address of the module the database's Worker runs. */
  workerUrl?: string | undefined;
  /** The address of the wasm file: the default build's, or with encryption, its build's. */
  wasmUrl?: string | undefined;
}

/** What a connector needs to open a database. */
export interface ConnectOptions extends PlaceOptions {
  name: string;
  storage: "opfs" | "file" | "memory";
  path?: string | undefined;
  deviceFolder?: string | undefined;
  rules?: unknown;
  /** Custom migration functions: an object of functions (Node), or a module URL. */
  migrations?: unknown;
  /** The function giving new keys: a function (Node), or a module URL. */
  keyGenerator?: unknown;
  functionsBuild?: string | undefined;
  /** The engine's log entries, up to `level`; without it, none are made. */
  log?: { level: LogLevel; recordData: boolean } | undefined;
  /** Development mode while opening: a failing migration function fails the move. */
  development: boolean;
  /** About how many writes one batch of a move to a new schema version translates. */
  batchWrites?: number | undefined;
  /** How many prepared SQL statements the database keeps for reuse. */
  statementCache?: number | undefined;
  /** SQLite settings: `"full"` or `"normal"`. */
  durability?: "full" | "normal" | undefined;
  /** When the write-ahead log is copied back into the file. */
  checkpoint?: { pages?: number | undefined; sizeLimit?: number | undefined } | undefined;
  /** The page cache in KiB. */
  cacheSize?: number | undefined;
  /** The page size of a new file. */
  pageSize?: number | undefined;
  /** Test databases: a clock the test sets, and a device id starting with `deviceByte`. */
  test?: { time: number; seed: number; deviceByte: number } | undefined;
  /** Encryption at rest, from `cairndb/encryption`. */
  encryption?: EncryptionParts | undefined;
  /** Sync, from `cairndb/sync`. */
  sync?: SyncWire | undefined;
  /** Attachments, from `cairndb/attachments`: the build that holds them. */
  attachments?: { build: EncryptionBuild } | undefined;
  /**
   * Where the engine runs: `"worker"`, in a Worker of its own (in Node, a worker thread), or
   * `"main"`, in the app's own thread. Each platform has its default.
   */
  thread?: "worker" | "main" | undefined;
  /**
   * How long, in milliseconds, opening and each request may take before they fail: opening with
   * `databaseLocked`, a request with `storage`. None by default.
   */
  timeout?: number | undefined;
  /** Browsers: how long, in milliseconds, a page that goes away stays busy for its Worker. */
  leaveWait?: number | undefined;
}
