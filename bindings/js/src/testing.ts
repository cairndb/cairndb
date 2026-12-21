/**
 * What `cairndb/testing` offers on every platform (`testing-node.ts` and `testing-browser.ts` add
 * `createTestDatabase` for theirs): databases with a clock the test sets, and an in-process sync
 * that connects databases directly, so tests can show merging without a network. Not for apps:
 * test databases use a random source that is not secure.
 */

import type { Database } from "./database.ts";
import { type ErrorCode, StorageError } from "./errors.ts";
import { internal } from "./internals.ts";
import { toJson } from "./json.ts";
import { type DatabaseOptions, openDatabase, type StorageKind } from "./open.ts";
import type { Connector, ReadKind } from "./protocol.ts";
import type { CollectionsInput, SchemaVersion, Shape, Shapes } from "./schema.ts";

/** Options of `createTestDatabase` (from `cairndb/testing`). */
export interface TestDatabaseOptions<C extends CollectionsInput> {
  /** The device's letter: its device id starts with this byte, so devices sort as letters. */
  device?: string;
  /** The clock, in milliseconds; change it with {@link setTime}. Defaults to 0. */
  time?: number;
  /** The database name. Defaults to `test`. */
  name?: string;
  /**
   * Where the database lives, as `createDatabase` takes it. Defaults to `"memory"`; `"opfs"` in
   * browsers or `"file"` with `path` in Node test the storage too.
   */
  storage?: StorageKind;
  /** Node: the database file, for `storage: "file"`. */
  path?: string;
  /** Where the database runs, as `createDatabase` takes it. */
  thread?: DatabaseOptions["thread"];
  collections?: C;
  schemas?: readonly SchemaVersion[];
  /** Custom merge rules, as `createDatabase` takes them. */
  rules?: Record<string, (input: never) => unknown> | URL | string;
  /** Custom migration functions, as `createDatabase` takes them. */
  migrations?: DatabaseOptions["migrations"];
  /** Gives the keys of records inserted without one, as `createDatabase` takes it. */
  keyGenerator?: DatabaseOptions["keyGenerator"];
  /** As `createDatabase` takes it. */
  functionsBuild?: string;
  /** Development mode, as `createDatabase` takes it. */
  development?: boolean;
  /** As `createDatabase` takes it: 1 makes every change of a migration its own batch. */
  batchWrites?: number;
  /** As `createDatabase` takes it. */
  statementCache?: number;
  /** As `createDatabase` takes it. */
  cacheSize?: number;
  /** As `createDatabase` takes it. */
  pageSize?: number;
  /** Attachments, as `createDatabase` takes them. */
  attachments?: DatabaseOptions["attachments"];
  /** A log callback, as `createDatabase` takes it. */
  log?: DatabaseOptions["log"];
  /** Event listeners connected before the database opens, as `createDatabase` takes them. */
  on?: DatabaseOptions["on"];
}

let seed = 1;

/** Opens a test database through `connector`. Used by each platform's `createTestDatabase`. */
export function openTestDatabase<const C extends CollectionsInput>(
  options: TestDatabaseOptions<C>,
  connector: Connector,
): Promise<Database<Shapes<C>>> {
  const letter = options.device ?? "A";
  return openDatabase(
    {
      name: options.name ?? "test",
      storage: options.storage ?? "memory",
      ...(options.path ? { path: options.path } : {}),
      ...(options.thread ? { thread: options.thread } : {}),
      ...(options.collections ? { collections: options.collections } : {}),
      ...(options.schemas ? { schemas: options.schemas } : {}),
      ...(options.rules ? { rules: options.rules } : {}),
      ...(options.migrations ? { migrations: options.migrations } : {}),
      ...(options.keyGenerator ? { keyGenerator: options.keyGenerator } : {}),
      ...(options.functionsBuild !== undefined ? { functionsBuild: options.functionsBuild } : {}),
      ...(options.development !== undefined ? { development: options.development } : {}),
      ...(options.batchWrites !== undefined ? { batchWrites: options.batchWrites } : {}),
      ...(options.statementCache !== undefined ? { statementCache: options.statementCache } : {}),
      ...(options.cacheSize !== undefined ? { cacheSize: options.cacheSize } : {}),
      ...(options.pageSize !== undefined ? { pageSize: options.pageSize } : {}),
      ...(options.attachments ? { attachments: options.attachments } : {}),
      ...(options.log ? { log: options.log } : {}),
      ...(options.on ? { on: options.on } : {}),
    },
    connector,
    "memory",
    { time: options.time ?? 0, seed: seed++, deviceByte: letter.charCodeAt(0) & 0xff },
  );
}

type AnyDatabase = Database<Record<string, Shape>>;

function access(db: object) {
  return (db as AnyDatabase)[internal];
}

/** Sets the clock of a test database. */
export async function setTime(db: object, time: number): Promise<void> {
  await access(db).request({ op: "setTestTime", time });
}

/** What one {@link sync} did. */
export interface SyncReport {
  /** Entries taken in, over every pair of databases and round. */
  applied: number;
}

/**
 * Exchanges log entries between `databases` until none lacks any, as devices that sync would.
 *
 * @throws {StorageError} if a database refuses an entry or holds one back.
 * @throws {NotSupportedError} for a database that `createTestDatabase` did not make when it
 *   opened it: an app's own, or a test database's file opened again.
 */
export async function sync(...databases: object[]): Promise<SyncReport> {
  let applied = 0;
  for (;;) {
    let moved = false;
    for (const from of databases) {
      for (const to of databases) {
        if (from === to) continue;
        const vector = (await access(to).request({ op: "versionVector" })) as [string, number][];
        const entries = (await access(from).request({
          op: "entriesSince",
          vector,
        })) as Uint8Array[];
        if (entries.length === 0) continue;
        const report = (await access(to).request({ op: "apply", entries })) as {
          applied: number;
          heldBack: number;
          refused: { index: number; error: { code: string; message: string } }[];
        };
        if (report.refused.length > 0 || report.heldBack > 0) {
          throw new StorageError(
            "storage",
            `sync: entries refused: ${report.refused.length}, held back: ${report.heldBack}; ` +
              "make every database with the same schemas, or sync the device whose entries " +
              `are missing first (${JSON.stringify(report)})`,
          );
        }
        applied += report.applied;
        moved ||= report.applied > 0;
      }
    }
    if (!moved) return { applied };
  }
}

/** What {@link applyEntries} did with a list of entries. */
export interface ApplyReport {
  /** Entries taken in. */
  applied: number;
  /** Entries the database held already: sent again, and ignored. */
  alreadyHeld: number;
  /** Entries not taken in yet: the database lacks a transaction before them or one they saw. */
  heldBack: number;
  /** Entries refused, by their place in the list, with the error's code and message. */
  refused: { index: number; error: { code: ErrorCode; message: string } }[];
}

/**
 * Every log entry a database holds, except those of local-only collections: each one
 * transaction in its canonical encoding (`spec/storage.md` section 5.6), in an order in which
 * they can be applied (each after every entry it saw). Unstable until sync is built.
 *
 * @throws {NotSupportedError} as {@link sync} does.
 */
export async function entries(db: object): Promise<Uint8Array[]> {
  return (await access(db).request({ op: "entriesSince", vector: [] })) as Uint8Array[];
}

/**
 * Takes in log entries as if another device sent them (`spec/storage.md` section 5.5), with the
 * same checks. Unstable until sync is built.
 *
 * @throws {NotSupportedError} as {@link sync} does.
 */
export async function applyEntries(db: object, list: Uint8Array[]): Promise<ApplyReport> {
  return (await access(db).request({ op: "apply", entries: list })) as ApplyReport;
}

/** Checks that a database's record tables equal what its change log gives. */
export async function checkDerivedTables(db: object): Promise<void> {
  await access(db).request({ op: "checkDerivedTables" });
}

/** This device's id, as 32 hex digits. */
export async function deviceId(db: object): Promise<string> {
  return (await access(db).request({ op: "deviceId" })) as string;
}

/** How a query runs: whether an index is usable, its SQL and SQLite's plan. */
export async function explain(
  db: object,
  collection: string,
  query: object,
  read: ReadKind = "find",
): Promise<{ needsIndex: boolean; indexUsable: boolean; sql: string; plan: string[] }> {
  return (await access(db).request({
    op: "explain",
    collection,
    query: toJson(query),
    read,
  })) as { needsIndex: boolean; indexUsable: boolean; sql: string; plan: string[] };
}
