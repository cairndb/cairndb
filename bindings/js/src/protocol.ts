/**
 * The messages between the API (on the page's main thread, or in Node) and the engine that owns
 * the database (in a Worker, possibly another tab's, or in the same Node process). Every value
 * in them survives structured cloning: `bigint`, `Uint8Array`, plain objects and arrays.
 */

import type { ErrorData } from "./errors.ts";

/** One write of a transaction. */
export type WriteOp =
  | { op: "insert"; collection: string; values: object }
  | { op: "update"; collection: string; key: string; values: object }
  | { op: "delete"; collection: string; key: string }
  | { op: "add"; collection: string; key: string; field: string; amount: unknown }
  | { op: "setAdd" | "setRemove"; collection: string; key: string; field: string; value: unknown }
  | { op: "resolve"; collection: string; key: string; field: string; value: unknown }
  | { op: "resolveDelete"; collection: string; key: string; keep: boolean };

/** The three reads (`spec/query.md` section 7). */
export type ReadKind = "find" | "findOne" | "count";

/** What the API asks the engine. Queries are JSON text (see `json.ts`). */
export type Request =
  /** Opens the database with these schema versions, or moves it to them. */
  | { op: "schemas"; schemas: string; rules?: string | undefined }
  | { op: "write"; ops: WriteOp[]; request?: string | undefined }
  | { op: "get"; collection: string; key: string }
  | { op: "find" | "findOne"; collection: string; query: string; after?: string | undefined }
  | { op: "count"; collection: string; query: string }
  | { op: "subscribe"; subscription: number; collection: string; query: string; read: ReadKind }
  | { op: "unsubscribe"; subscription: number }
  | { op: "conflicts" | "history"; collection: string; key: string }
  | { op: "setQueryOptions"; requireIndex: boolean; development: boolean }
  | { op: "schemaVersion" | "deviceId" | "versionVector" | "checkDerivedTables" }
  | { op: "entriesSince"; vector: [string, number][] }
  | { op: "apply"; entries: Uint8Array[] }
  | { op: "setTestTime"; time: number }
  | { op: "explain"; collection: string; query: string; read: ReadKind }
  | { op: "close" };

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
  | {
      type: "slowQuery";
      collection: string;
      fields: string[];
      suggestedIndex: string[];
      message: string;
    };

/** How the API reaches an engine: in the same process, or through a Worker. */
export interface Connection {
  /** Sends a request; resolves with its result, or rejects with a typed error. */
  request(request: Request): Promise<unknown>;
  /** Receives the engine's events. Called once, before any request. */
  listen(listener: (event: EngineEvent) => void): void;
  /**
   * Receives the subscriptions the engine started again after the tab holding the database
   * changed. Their next result is compared with the last one delivered.
   */
  onRestart(listener: (subscription: number) => void): void;
  /** Closes the database and frees its resources. */
  close(): Promise<void>;
}

/** How a platform opens a connection. */
export interface Connector {
  connect(options: ConnectOptions): Promise<Connection>;
}

/** What a connector needs to open a database. */
export interface ConnectOptions {
  name: string;
  storage: "opfs" | "file" | "memory";
  path?: string | undefined;
  deviceFolder?: string | undefined;
  rules?: unknown;
  requireIndex: boolean;
  development: boolean;
  /** Test databases: a clock the test sets, and a device id starting with `deviceByte`. */
  test?: { time: number; seed: number; deviceByte: number } | undefined;
}
