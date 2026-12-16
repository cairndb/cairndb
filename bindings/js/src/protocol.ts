/**
 * The messages between the API (on the page's main thread, or in Node) and the engine that owns
 * the database (in a Worker, possibly another tab's, or in the same Node process). Every value
 * in them survives structured cloning: `bigint`, `Uint8Array`, plain objects and arrays.
 */

import type { EncryptionParts } from "./encryption-data.ts";
import type { ErrorData } from "./errors.ts";

/** One write of a transaction. */
export type WriteOp =
  | { op: "insert" | "upsert"; collection: string; values: object }
  | { op: "bulkInsert" | "bulkUpsert"; collection: string; records: object[] }
  | { op: "bulkDelete"; collection: string; keys: string[] }
  | { op: "update"; collection: string; key: string; values: object }
  | { op: "delete"; collection: string; key: string }
  | { op: "add"; collection: string; key: string; field: string; amount: unknown }
  | { op: "setAdd" | "setRemove"; collection: string; key: string; field: string; value: unknown }
  | { op: "resolve"; collection: string; key: string; field: string; value: unknown }
  | { op: "resolveDelete"; collection: string; key: string; keep: boolean }
  | { op: "restore"; collection: string; key: string; field: string; write: WriteId };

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
  /** Sends the export's text as `exportChunk` events of stream `stream`; answers the count. */
  | { op: "export"; collections?: string[] | undefined; stream: number }
  /** Reads an export's UTF-8 text, given in order; answers the number of records. */
  | { op: "import"; chunks: Uint8Array[] }
  /** Closes the database and deletes it. */
  | { op: "deleteDatabase" }
  /**
   * Between a browser's tabs: the bytes of the database's key file (`undefined` if it has none),
   * which a tab that does not hold the database checks its own `encryption` against.
   */
  | { op: "keyFile" }
  | { op: "close" };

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
export interface DeleteOptions {
  name: string;
  storage: "opfs" | "file" | "memory";
  path?: string | undefined;
  deviceFolder?: string | undefined;
}

/** What a connector needs to open a database. */
export interface ConnectOptions {
  name: string;
  storage: "opfs" | "file" | "memory";
  path?: string | undefined;
  deviceFolder?: string | undefined;
  rules?: unknown;
  /** Custom migration functions: an object of functions (Node), or a module URL. */
  migrations?: unknown;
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
}
