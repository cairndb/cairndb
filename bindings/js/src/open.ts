/**
 * Opening and deleting a database by its location, through a platform's {@link Connector}: what
 * each platform's `createDatabase` and `deleteDatabase` run.
 */

import { Database, type DatabaseEvents } from "./database.ts";
import { type Encryption, encryptionParts } from "./encryption-data.ts";
import { InvalidValueError, typed } from "./errors.ts";
import { internal } from "./internals.ts";
import { checkLogOptions, type LogOptions } from "./log.ts";
import type { Connector } from "./protocol.ts";
import type { CollectionsInput, SchemaVersion, Shapes } from "./schema.ts";

/** How a database is stored. */
export type StorageKind = "opfs" | "file" | "memory";

/** Options of {@link createDatabase}. */
export interface DatabaseOptions<C extends CollectionsInput = CollectionsInput> {
  /** The database name: 1 to 64 characters from `a-z`, `0-9`, `-` and `_`, starting with a letter. */
  name: string;
  /**
   * Where the database lives. In browsers `"opfs"` (the default) or `"memory"`; in Node
   * `"file"` (the default when `path` is given) or `"memory"`.
   */
  storage?: StorageKind;
  /** Node: the database file. */
  path?: string;
  /**
   * Node: the folder for this device's write-number record, which must not be copied or backed
   * up with the database file. Defaults to a per-user state folder.
   */
  deviceFolder?: string;
  /** Collections to add at once, as {@link Database.addCollections} adds them. */
  collections?: C;
  /**
   * The full list of schema versions, oldest first, in the form of `spec/data-model.md`. For
   * apps that change their schema over time; instead of `collections`.
   */
  schemas?: readonly SchemaVersion[];
  /**
   * Custom merge rules by name (the schema names them `custom:<name>`). In Node, an object of
   * functions or the URL of a module exporting `rules`; in browsers, the URL of such a module,
   * which the database's Worker imports. Rules are synchronous, deterministic functions. In
   * browsers every tab must give the same rules: the tab that holds the database uses its own.
   */
  rules?: Record<string, (input: never) => unknown> | URL | string;
  /**
   * Custom migration functions by name, for the `run` and `delete` steps of the schemas'
   * `migrate` lists (`spec/migrations.md` section 3.4). In Node, an object of functions or the
   * URL of a module exporting `migrations`; in browsers, the URL of such a module, which the
   * database's Worker imports. Each is synchronous and deterministic: it gets the step's input
   * fields by path, with `integer` and `date` values as `bigint` and `number` values as
   * numbers, and returns an object of the step's outputs (a value step) or `true` or `false` (a
   * delete step). Results are read the same way: an `integer` output must be a `bigint`. The
   * examples of every step run when the database opens. In browsers every tab must give the
   * same functions: the tab that holds the database uses its own.
   */
  migrations?: Record<string, (input: Record<string, unknown>) => unknown> | URL | string;
  /**
   * The app's **functions build**: change it whenever the custom migration functions or merge
   * rules change. Opening with another build tries the failed translations again
   * (`spec/migrations.md` section 4.4).
   */
  functionsBuild?: string;
  /**
   * Queries with conditions or a sort fail with `noIndex` when no index is usable. In browsers it
   * applies to this tab's reads; change it later with {@link Database.setQueryOptions}.
   */
  requireIndex?: boolean;
  /**
   * Development mode: queries with no usable index give `slowQuery` warnings, and a migration
   * function that fails while the database moves to a new schema version makes opening fail
   * with `migrationFailed` (the database stays on the version it had). Never turn it on in
   * release builds. In browsers the warnings are for this tab's reads, and the tab that holds the
   * database decides how a failing migration function is handled.
   */
  development?: boolean;
  /**
   * About how many changes one batch translates when the database moves to a schema version with
   * migration steps, each batch saved on its own. A whole number, at least 1; default 1000.
   * Smaller batches use less memory and report progress more often; larger ones finish sooner.
   * In browsers the tab that holds the database uses its own value.
   */
  batchWrites?: number;
  /**
   * How many prepared SQL statements (database commands made ready to run again) the database
   * keeps. A whole number, 0 or more; default 128. More helps an app that writes to many
   * collections in turn; fewer saves memory. In browsers the tab that holds the database uses
   * its own value.
   */
  statementCache?: number;
  /**
   * How durable a saved change is. `"full"` (default): every change is on the disk before the
   * call that saves it returns. `"normal"`: the database file no longer waits for the disk at each
   * save (the small write-number record still does), but a power cut or a crash of the operating
   * system may lose the changes since the last checkpoint (see `checkpoint`; with `pages: 0`,
   * since the database opened), never damage the file. In Node a crash of the app alone
   * loses nothing; in browsers a crash of the browser may count as a power cut. If changes of this
   * device were lost, the database takes a new device id when it opens; lost changes to local-only
   * collections keep the id, and their write ids are given again to later changes. Sync (planned) will need `"full"`. Not used
   * for a database in memory. In browsers the tab that holds the database uses its own value.
   */
  durability?: Durability;
  /**
   * When the database copies its log of recent changes (the write-ahead log) back into its file.
   * `pages`: once the log holds about this many pages, default 1000; 0 copies it back only when
   * the database closes, so the log grows until then. `sizeLimit`: the size in bytes the log
   * file is cut back to after each copy, default none (it stays at the largest size it reached).
   * In browsers the tab that holds the database uses its own value.
   */
  checkpoint?: CheckpointOptions;
  /**
   * The memory, in KiB, the database keeps for pages of its file it has read. A whole number,
   * 0 or more; default 2000 (about 2 MB). More helps reads over large collections; less saves
   * memory. In browsers the tab that holds the database uses its own value.
   */
  cacheSize?: number;
  /**
   * The page size of a new database file, in bytes: a power of two from 512 to 65536 (1024 or
   * more when encrypted, even for a database that exists), default 4096. Larger pages suit large
   * records; smaller ones suit small records changed one at a time. A database that already exists
   * keeps its own page size, whatever this says.
   */
  pageSize?: number;
  /** A log callback (`spec/data-model.md` section 13). Without it, nothing is logged. */
  log?: LogOptions;
  /**
   * Encryption at rest: the database file is sealed page by page, with a key kept in a key file
   * beside it that the ways given unlock. Make it with the `encryption` function of
   * `cairndb/encryption`, whose import loads the build of CairnDB that encrypts. A database in
   * memory is never encrypted.
   */
  encryption?: Encryption;
  /**
   * Event listeners, connected before the database opens, so that events of opening are not
   * missed: `migrationProgress` while a move translates, `migrationFailed`, `quarantine`.
   * {@link Database.on} adds more later.
   */
  on?: { [K in keyof DatabaseEvents]?: (event: DatabaseEvents[K]) => void };
}

/** How durable a saved change is: see {@link DatabaseOptions.durability}. */
export type Durability = "full" | "normal";

/** When the database copies its write-ahead log back into its file: see {@link DatabaseOptions.checkpoint}. */
export interface CheckpointOptions {
  /** Copy the log back once it holds about this many pages. 0 or more; default 1000. */
  pages?: number;
  /** The size in bytes the log is cut back to after each copy. 0 or more; default none. */
  sizeLimit?: number;
}

/** Options of `deleteDatabase`: the database's location, as `createDatabase` takes it. */
export interface DeleteDatabaseOptions {
  /** The database name. In browsers it names the database's storage. */
  name: string;
  /** As in `createDatabase`. */
  storage?: StorageKind;
  /** Node: the database file. */
  path?: string;
  /** Node: the folder of the write-number records, if `createDatabase` was given one. */
  deviceFolder?: string;
}

/** Opens a database through `connector`. Used by each platform's `createDatabase`. */
export async function openDatabase<const C extends CollectionsInput>(
  options: DatabaseOptions<C>,
  connector: Connector,
  defaultStorage: StorageKind,
  test?: { time: number; seed: number; deviceByte: number },
): Promise<Database<Shapes<C>>> {
  if (options.collections && options.schemas) {
    throw new InvalidValueError("invalidValue", "give `collections` or `schemas`, not both");
  }
  const storage = options.storage ?? (options.path !== undefined ? "file" : defaultStorage);
  const encryption =
    options.encryption === undefined ? undefined : encryptionParts(options.encryption);
  if (encryption && storage === "memory") {
    throw new InvalidValueError(
      "invalidValue",
      "a database in memory is never written to disk, so it is not encrypted: give a file or OPFS storage, or leave out `encryption`",
    );
  }
  const rules =
    options.rules instanceof URL
      ? options.rules.href
      : typeof options.rules === "string"
        ? options.rules
        : undefined;
  checkWholeNumber("batchWrites", options.batchWrites, 1);
  checkWholeNumber("statementCache", options.statementCache, 0);
  checkFileSettings(options);
  if (encryption && options.pageSize !== undefined && options.pageSize < 1024) {
    throw new InvalidValueError(
      "invalidValue",
      `\`pageSize\` of an encrypted database must be at least 1024; got ${options.pageSize}`,
    );
  }
  const log = options.log;
  checkLogOptions(log);
  // The connector checks the name before it makes anything named after it.
  const connection = await connector
    .connect({
      name: options.name,
      storage,
      path: options.path,
      deviceFolder: options.deviceFolder,
      rules: options.rules,
      migrations: options.migrations,
      functionsBuild: options.functionsBuild,
      log: log ? { level: log.level ?? "info", recordData: log.recordData ?? false } : undefined,
      development: options.development ?? false,
      batchWrites: options.batchWrites,
      statementCache: options.statementCache,
      durability: options.durability,
      checkpoint: options.checkpoint,
      cacheSize: options.cacheSize,
      pageSize: options.pageSize,
      test,
      encryption,
    })
    .catch(typed);
  const db = Database[internal](
    options.name,
    connection,
    rules,
    { requireIndex: options.requireIndex ?? false, development: options.development ?? false },
    log,
  );
  for (const [type, listener] of Object.entries(options.on ?? {})) {
    if (listener) db.on(type as "quarantine", listener as (event: unknown) => void);
  }
  try {
    if (options.schemas) await db[internal].setSchemas(options.schemas);
    else if (options.collections) await db.addCollections(options.collections);
  } catch (error) {
    await db.close().catch(() => {});
    throw error;
  }
  return db as unknown as Database<Shapes<C>>;
}

/** Refuses an option that is given but is not a whole number from `least` to `most`. */
function checkWholeNumber(
  name: string,
  value: unknown,
  least: number,
  most = Number.MAX_SAFE_INTEGER,
): void {
  if (value === undefined) return;
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < least || value > most) {
    const range =
      most === Number.MAX_SAFE_INTEGER ? `at least ${least}` : `from ${least} to ${most}`;
    throw new InvalidValueError(
      "invalidValue",
      `\`${name}\` must be a whole number ${range}; got ${String(value)}`,
    );
  }
}

/** The largest value SQLite takes for a page count or a cache size. */
const MAX_INT32 = 2 ** 31 - 1;

/** Refuses `durability`, `checkpoint`, `cacheSize` or `pageSize` given with a wrong value. */
function checkFileSettings(options: DatabaseOptions): void {
  const { durability, checkpoint, pageSize } = options;
  if (durability !== undefined && durability !== "full" && durability !== "normal") {
    throw new InvalidValueError(
      "invalidValue",
      `\`durability\` must be "full" or "normal"; got ${String(durability)}`,
    );
  }
  if (checkpoint !== undefined) {
    if (typeof checkpoint !== "object" || checkpoint === null) {
      throw new InvalidValueError("invalidValue", "`checkpoint` must be an object");
    }
    checkWholeNumber("checkpoint.pages", checkpoint.pages, 0, MAX_INT32);
    checkWholeNumber("checkpoint.sizeLimit", checkpoint.sizeLimit, 0);
  }
  checkWholeNumber("cacheSize", options.cacheSize, 0, MAX_INT32);
  if (
    pageSize !== undefined &&
    (typeof pageSize !== "number" ||
      !Number.isSafeInteger(pageSize) ||
      pageSize < 512 ||
      pageSize > 65536 ||
      (pageSize & (pageSize - 1)) !== 0)
  ) {
    throw new InvalidValueError(
      "invalidValue",
      `\`pageSize\` must be a power of two from 512 to 65536; got ${String(pageSize)}`,
    );
  }
}

/** Deletes a database that is not open through `connector`. Used by each platform. */
export async function removeDatabase(
  options: DeleteDatabaseOptions,
  connector: Connector,
  defaultStorage: StorageKind,
): Promise<void> {
  const storage = options.storage ?? (options.path !== undefined ? "file" : defaultStorage);
  try {
    await connector.deleteDatabase({
      name: options.name,
      storage,
      path: options.path,
      deviceFolder: options.deviceFolder,
    });
  } catch (error) {
    typed(error);
  }
}
