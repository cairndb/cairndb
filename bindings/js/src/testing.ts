/**
 * Tools for tests: databases with a clock the test sets, and an in-process sync that connects
 * databases directly, so tests can show merging without a network. Import from
 * `cairndb/testing`. Not for apps: test databases use a random source that is not secure.
 *
 * ```ts
 * const a = await createTestDatabase({ device: "A", collections });
 * const b = await createTestDatabase({ device: "B", collections });
 * await a.products.insert({ id: "tea", name: "Green tea" });
 * await sync(a, b);
 * ```
 */

import {
  type Database,
  type DatabaseOptions,
  type DatabaseWith,
  getConnector,
  internal,
  openDatabase,
  type StorageKind,
} from "./database.ts";
import { StorageError } from "./errors.ts";
import { toJson } from "./json.ts";
import type { ReadKind } from "./protocol.ts";
import type { CollectionsInput, SchemaVersion, Shape, Shapes } from "./schema.ts";

/** Options of {@link createTestDatabase}. */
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
  collections?: C;
  schemas?: readonly SchemaVersion[];
  /** Custom merge rules, as `createDatabase` takes them. */
  rules?: Record<string, (input: never) => unknown> | URL | string;
  /** Custom migration functions, as `createDatabase` takes them. */
  migrations?: DatabaseOptions["migrations"];
  /** As `createDatabase` takes it. */
  functionsBuild?: string;
  /** Development mode, as `createDatabase` takes it. */
  development?: boolean;
  /** A log callback, as `createDatabase` takes it. */
  log?: DatabaseOptions["log"];
  /** Event listeners connected before the database opens, as `createDatabase` takes them. */
  on?: DatabaseOptions["on"];
}

let seed = 1;

/** A database in memory whose clock the test sets. */
export function createTestDatabase<const C extends CollectionsInput = Record<never, never>>(
  options: TestDatabaseOptions<C> = {},
): Promise<DatabaseWith<Shapes<C>>> {
  const letter = options.device ?? "A";
  return openDatabase(
    {
      name: options.name ?? "test",
      storage: options.storage ?? "memory",
      ...(options.path ? { path: options.path } : {}),
      ...(options.collections ? { collections: options.collections } : {}),
      ...(options.schemas ? { schemas: options.schemas } : {}),
      ...(options.rules ? { rules: options.rules } : {}),
      ...(options.migrations ? { migrations: options.migrations } : {}),
      ...(options.functionsBuild !== undefined ? { functionsBuild: options.functionsBuild } : {}),
      ...(options.development !== undefined ? { development: options.development } : {}),
      ...(options.log ? { log: options.log } : {}),
      ...(options.on ? { on: options.on } : {}),
    },
    getConnector(),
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
          throw new StorageError("storage", `sync: ${JSON.stringify(report)}`);
        }
        applied += report.applied;
        moved ||= report.applied > 0;
      }
    }
    if (!moved) return { applied };
  }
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
