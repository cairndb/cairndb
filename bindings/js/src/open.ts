/**
 * Opening and deleting a database by its location, through a platform's {@link Connector}: what
 * each platform's `createDatabase` and `deleteDatabase` run.
 */

import { type AttachmentsSupport, attachmentsParts } from "./attachments-data.ts";
import { Database, type DatabaseEvents } from "./database.ts";
import { isRequestTimeout, MAX_DELAY, openTimedOut } from "./deadline.ts";
import { type Encryption, encryptionParts } from "./encryption-data.ts";
import { InvalidValueError, type ListenerErrorHandler, typed } from "./errors.ts";
import { internal } from "./internals.ts";
import { checkLogOptions, type LogOptions, logSettings } from "./log.ts";
import type { Connector, PlaceOptions } from "./protocol.ts";
import type { CollectionsInput, SchemaVersion, Shapes } from "./schema.ts";
import { ADMISSION_TOKEN, type Sync, syncParts } from "./sync-data.ts";

/** How a database is stored. */
export type StorageKind = "opfs" | "file" | "memory";

/**
 * Where the package finds its own files, and where a browser keeps its databases: options of
 * `createDatabase`, `deleteDatabase` and the copies of `cairndb/encryption`. Give the same
 * `folder` for one database every time.
 */
export interface LocationOptions {
  /**
   * Browsers: the folder of OPFS that holds the databases, each in a folder of its own named
   * after it. One or more names separated by `/`, such as `"myapp/data"`; default `"cairndb"`.
   * Give a folder of its own, not one the app keeps other files in: deleting a database removes
   * its folder when nothing else is in it.
   */
  folder?: string;
  /**
   * Browsers: while another tab's Worker still holds a database's files in OPFS (for a few
   * seconds after it closed), opening tries `tries` times in all (1 to 1000), `delay`
   * milliseconds apart (0 or more), then fails with `storage`. Each is optional; default
   * `{ tries: 8, delay: 1000 }`.
   */
  opfsRetry?: { tries?: number; delay?: number };
  /**
   * The address of the module the database's Worker runs (`worker.js` in the package's `dist`
   * folder, or in Node `node-worker.js`), for a bundler that moves the package's files. It loads
   * the files beside it, so serve the whole `dist` folder there. In browsers it must be on the
   * page's own origin; in Node it is a `file:` URL. Default: next to the package's own module.
   */
  workerUrl?: URL | string;
  /**
   * The address of the default build's WebAssembly file (`wasm/cairndb_wasm_bg.wasm` in
   * the package's `dist` folder), for a bundler or a CDN that moves it. An encrypted database
   * uses the encryption build instead, whose address `encryption({ wasmUrl })` gives. In Node it
   * is a `file:` URL. Default: next to the package's own module. In the app's thread in Node and
   * with `thread: "main"`, the first database opened loads it and later ones use the same; each
   * Worker or worker thread loads its own.
   */
  wasmUrl?: URL | string;
}

/** Options of {@link createDatabase}. */
export interface DatabaseOptions<C extends CollectionsInput = CollectionsInput>
  extends LocationOptions {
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
   * which the database's Worker imports. Rules are synchronous, deterministic functions that must
   * not use the database. In browsers every tab must give the same rules: the tab that holds the
   * database uses its own.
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
   * Gives the key of a record inserted without one, in place of a new UUIDv7: a synchronous
   * function that gets the collection's name and returns a string, and must not use the
   * database. Its keys are checked as keys
   * the app gives: an invalid one fails the insert with `invalidValue`, one in use with
   * `exists`. A function that throws, or returns something that is not a string, fails the
   * insert with `invalidValue`. In Node or with `thread: "main"`, a function or the URL of a
   * module exporting `keyGenerator` (or as its default export); in a Worker or worker thread,
   * the URL of such a module, which the Worker imports. In browsers the tab that holds the
   * database uses its own, so every tab must give the same one.
   */
  keyGenerator?: ((collection: string) => string) | URL | string;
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
   * collections keep the id, and their write ids are given again to later changes. A database that
   * syncs needs `"full"`. Not used for a database in memory. In browsers the tab that holds the
   * database uses its own value.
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
   * more when encrypted, even for a database that exists), default 4096. Larger pages can make the
   * file larger: measure with your own records before you change it. A database that already exists
   * keeps its own page size, whatever this says.
   */
  pageSize?: number;
  /** A log callback (`spec/data-model.md` section 13). Without it, nothing is logged. */
  log?: LogOptions;
  /**
   * Encryption at rest: the database file is sealed page by page, with a key kept in a key file
   * beside it that the ways given unlock. Make it with the `encryption` function of
   * `cairndb/encryption`, whose import loads the build of CairnDB that encrypts. A database in
   * memory is never encrypted. A database file that syncs must be encrypted: give `false` to
   * keep it plain on disk on purpose.
   */
  encryption?: Encryption | false;
  /**
   * Sync with a relay: make it with the `sync` function of `cairndb/sync`, whose import loads
   * the build of CairnDB that syncs. Then `db.sync` turns it on. A database that syncs needs
   * `durability: "full"`, the default.
   */
  sync?: Sync;
  /**
   * Attachments, files kept with records: make it with the `attachments` function of
   * `cairndb/attachments`, whose import loads the build of CairnDB that encrypts them, the
   * same as `encryption` and `sync` load. A schema that turns attachments on needs it.
   */
  attachments?: AttachmentsSupport;
  /**
   * Event listeners, connected before the database opens, so that events of opening are not
   * missed: `migrationProgress` while a move translates, `migrationFailed`, `quarantine`.
   * {@link Database.on} adds more later.
   */
  on?: { [K in keyof DatabaseEvents]?: (event: DatabaseEvents[K]) => void };
  /**
   * Gets each error thrown by your own functions that the database calls: event listeners, live
   * query listeners, and the log callback; and the error of a live query that has no error
   * listener. The database carries on either way. Default: the global `reportError`, or
   * `console.error` where there is none.
   */
  onListenerError?: ListenerErrorHandler;
  /**
   * Where the database runs. In browsers, `"worker"` (the default): in a Worker of its own; or
   * `"main"`: in the page's own thread, for tests and pages that cannot start a Worker, with
   * `storage: "memory"` only (OPFS needs a Worker). In Node, `"main"` (the default): in the app's
   * own thread; or `"worker"`: in a worker thread, so that opening and large reads and writes do
   * not hold up the app's thread.
   */
  thread?: "worker" | "main";
  /**
   * How long, in milliseconds, opening and each call to the database may take. Opening that
   * takes longer fails with `databaseLocked` (another tab or process may hold the database);
   * a call that takes longer fails with `storage`, although a write may still have been saved.
   * In browsers it covers starting the Worker, waiting for the tab that holds the database, and
   * each request sent to it; `db.deleteDatabase()` gets its `wait` on top. Every call counts,
   * a large import or export and a move to a new schema version included: give more time than
   * the longest of them takes. Opening includes creating the given collections. An open that
   * timed out, in any thread, asks `encryption` nothing more and stops at its next step: it lets
   * go of the database once the step it is on and the app's answers still running end; until
   * then, opening it again in this process fails with `databaseLocked`, saying to try again
   * shortly. With `thread: "main"`, the calls
   * run at once and only opening can time out. 1 to 2,147,483,647; default none: wait as long
   * as it takes.
   */
  timeout?: number;
  /**
   * Browsers: how long, in milliseconds, a page that goes away for good stays busy, so that the
   * database's Worker stores its last writes and closes the database, which another tab then
   * takes over at once. It does so only if a write has no answer yet or other tabs use the
   * database this tab holds; the page blocks for that time. With 0 it never does: a browser may
   * then drop the last writes, and other tabs may wait for seconds. More than about 500 gains
   * nothing when a tab closes in Chromium, which ends the page by then. 0 to 2,147,483,647;
   * default 60.
   */
  leaveWait?: number;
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
export interface DeleteDatabaseOptions extends LocationOptions {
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
    options.encryption === undefined || options.encryption === false
      ? undefined
      : encryptionParts(options.encryption);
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
  const sync =
    options.sync === undefined
      ? undefined
      : { ...syncParts(options.sync), plainOnDisk: options.encryption === false };
  const attachments =
    options.attachments === undefined ? undefined : attachmentsParts(options.attachments);
  if (sync && options.encryption === undefined && storage !== "memory") {
    throw new InvalidValueError(
      "invalidValue",
      "a database that syncs is encrypted on disk: give `encryption`, or `encryption: false` to keep its file plain on purpose",
    );
  }
  if (sync && options.durability === "normal") {
    throw new InvalidValueError(
      "invalidValue",
      '`durability: "normal"` can lose the last writes in a power cut, which a database that syncs must never do: leave `durability` out, or give "full"',
    );
  }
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
  const place = placeOptions(options);
  if (options.thread !== undefined && options.thread !== "worker" && options.thread !== "main") {
    throw new InvalidValueError(
      "invalidValue",
      `\`thread\` must be "worker" or "main"; got ${String(options.thread)}`,
    );
  }
  checkWholeNumber("timeout", options.timeout, 1, MAX_DELAY);
  checkWholeNumber("leaveWait", options.leaveWait, 0, MAX_DELAY);
  if (options.onListenerError !== undefined && typeof options.onListenerError !== "function") {
    throw new InvalidValueError("invalidValue", "`onListenerError` must be a function");
  }
  // The connector checks the name before it makes anything named after it.
  const connection = await connector
    .connect({
      name: options.name,
      storage,
      path: options.path,
      deviceFolder: options.deviceFolder,
      rules: options.rules,
      migrations: options.migrations,
      keyGenerator: options.keyGenerator,
      functionsBuild: options.functionsBuild,
      log: logSettings(log),
      development: options.development ?? false,
      batchWrites: options.batchWrites,
      statementCache: options.statementCache,
      durability: options.durability,
      checkpoint: options.checkpoint,
      cacheSize: options.cacheSize,
      pageSize: options.pageSize,
      test,
      encryption,
      sync,
      attachments: attachments && { build: attachments.build },
      thread: options.thread,
      timeout: options.timeout,
      leaveWait: options.leaveWait,
      ...place,
    })
    .catch(typed);
  const db = Database[internal](
    options.name,
    connection,
    rules,
    { requireIndex: options.requireIndex ?? false, development: options.development ?? false },
    {
      log,
      onListenerError: options.onListenerError,
      attachments: attachments !== undefined,
      paddingMinimum: attachments?.paddingMinimum,
      admissionToken: options.sync?.[ADMISSION_TOKEN],
    },
  );
  for (const [type, listener] of Object.entries(options.on ?? {})) {
    if (listener) db.on(type as "quarantine", listener as (event: unknown) => void);
  }
  try {
    if (options.schemas) await db[internal].setSchemas(options.schemas);
    else if (options.collections) await db.addCollections(options.collections);
  } catch (error) {
    // Opening includes its schema step: one that took longer than `timeout` is an open that
    // timed out, which stops at its next step and says it is letting go until it has.
    if (isRequestTimeout(error)) {
      connection.giveUp?.();
      db.close().catch(() => {});
      typed(openTimedOut(options.timeout ?? 0));
    }
    await db.close().catch(() => {});
    throw error;
  }
  return db as unknown as Database<Shapes<C>>;
}

/**
 * The checked {@link LocationOptions} of `options`, as a connector takes them (addresses as text).
 *
 * @throws {InvalidValueError} for a value of the wrong form.
 */
export function placeOptions(options: LocationOptions): PlaceOptions {
  const { folder, opfsRetry } = options;
  if (folder !== undefined) {
    const names = typeof folder === "string" ? folder.split("/") : [];
    if (
      names.length === 0 ||
      folder.length > 1024 ||
      names.some((n) => ["", ".", "..", ".opaque", ".lock"].includes(n) || /[\\:\0]/.test(n))
    ) {
      throw new InvalidValueError(
        "invalidValue",
        `\`folder\` must be one or more folder names separated by "/", each not empty, not ".", "..", ".opaque" or ".lock", with no "\\" or ":"; got ${JSON.stringify(folder)}`,
      );
    }
  }
  if (opfsRetry !== undefined) {
    if (typeof opfsRetry !== "object" || opfsRetry === null) {
      throw new InvalidValueError("invalidValue", "`opfsRetry` must be an object");
    }
    checkWholeNumber("opfsRetry.tries", opfsRetry.tries, 1, 1000);
    checkWholeNumber("opfsRetry.delay", opfsRetry.delay, 0, MAX_DELAY);
  }
  return {
    folder,
    opfsRetry: opfsRetry && { tries: opfsRetry.tries, delay: opfsRetry.delay },
    workerUrl: address("workerUrl", options.workerUrl),
    wasmUrl: address("wasmUrl", options.wasmUrl),
  };
}

/**
 * `given` as an absolute address: a URL, or text read against the page's address. In Node, only
 * a `file:` URL.
 *
 * @throws {InvalidValueError} naming option `name` otherwise.
 */
export function address(name: string, given: URL | string | undefined): string | undefined {
  if (given === undefined) return undefined;
  const node = (globalThis as { location?: unknown }).location === undefined;
  if (given instanceof URL && (!node || given.protocol === "file:")) return given.href;
  if (typeof given === "string" && given !== "") {
    try {
      // A relative address is the page's, not the module's that uses it.
      const base = (globalThis as { location?: { href: string } }).location?.href;
      const url = new URL(given, base);
      if (base !== undefined || url.protocol === "file:") return url.href;
    } catch {
      // Refused below.
    }
  }
  const shown = withoutCredentials(given);
  throw new InvalidValueError(
    "invalidValue",
    node
      ? `\`${name}\` must be a \`file:\` URL in Node, such as \`new URL("./file", import.meta.url)\`; got ${shown}`
      : `\`${name}\` must be a URL, or an address the page can read as one; got ${shown}`,
  );
}

/** `given` as text for an error message, without a user name or password it may hold. */
function withoutCredentials(given: unknown): string {
  try {
    const url = new URL(given instanceof URL ? given.href : String(given));
    if (url.username || url.password) {
      url.username = "";
      url.password = "";
      return url.href;
    }
  } catch {
    // Not an absolute URL: shown as given, less a user name and password before an "@".
  }
  return String(given).replace(/\/\/[^/@]*@/, "//");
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
  const place = placeOptions(options);
  try {
    await connector.deleteDatabase({
      name: options.name,
      storage,
      path: options.path,
      deviceFolder: options.deviceFolder,
      ...place,
    });
  } catch (error) {
    typed(error);
  }
}
