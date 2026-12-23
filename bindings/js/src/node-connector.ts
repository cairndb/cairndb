/**
 * How databases open in Node: the same wasm file as in browsers, in the app's own process, with
 * databases stored as files through `node:fs`.
 *
 * One process opens a database file at a time: a lock file next to it (`<path>.lock`,
 * `lock-file.ts`) refuses a second opening, in this process or another, with `databaseLocked`.
 * Each database's write-number record is kept in a per-user folder (`deviceFolder`), away from
 * the database file.
 *
 * An encrypted database is opened through the encryption build, loaded only when the app gives
 * `encryption` (from `cairndb/encryption`); a challenge is answered here, in the app's process,
 * before the database opens.
 *
 * With `thread: "worker"`, the database runs in a worker thread (`node-worker.ts`), which opens
 * it as below; the app's functions (challenges, key stores, the log callback) stay in the app's
 * thread. The worker thread takes the lock file, and the app's thread removes it if the process
 * exits with the database still open, which the worker thread cannot do (`adoptLock`).
 */

import { createHash } from "node:crypto";
import {
  chmodSync,
  existsSync,
  lstatSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  realpathSync,
  type Stats,
  statSync,
} from "node:fs";
import { homedir } from "node:os";
import { basename, dirname, join, resolve } from "node:path";
import { Worker } from "node:worker_threads";
import { functionsAsUrls, loadFunctions, loadKeyGenerator } from "./app-functions.ts";
import { openTimedOut, withDeadline } from "./deadline.ts";
import {
  answerWay,
  type EncryptionBuild,
  type EncryptionParts,
  type EncryptionWire,
  type WayRequest,
} from "./encryption-data.ts";
import { waysForNew, waysForOpen } from "./encryption-unlock.ts";
import { Engine, type EngineConfig, type MigrationFunction, type RuleFunction } from "./engine.ts";
import { InvalidValueError, StorageError } from "./errors.ts";
import { localConnection } from "./local-connection.ts";
import {
  adoptLock,
  checkNotLettingGo,
  type HeldLock,
  markLettingGo,
  markMaybeHeld,
  takeLock,
} from "./lock-file.ts";
import { type LogOptions, logSettings, passLogEntry } from "./log.ts";
import { FS_OK, nodeFs } from "./node-fs.ts";
import type {
  ChangeFilesOptions,
  Connection,
  ConnectOptions,
  Connector,
  DeleteOptions,
  SyncWire,
} from "./protocol.ts";
import type { OpenSocket } from "./sync-driver.ts";
import {
  buildFor,
  type CallLog,
  checkEncryptionBuild,
  importGlue,
  type WasmModule,
  wasmFileUrl,
  wasmGlueUrl,
} from "./wasm.ts";
import { connectWorker, type WorkerPort } from "./worker-client.ts";
import type { ToWorker } from "./worker-messages.ts";

/** The wasm builds loaded in this process, by the address of their glue. */
const loaded = new Map<string, WasmModule>();

/**
 * Loads a wasm build once per thread and installs the file system: the default build, or the
 * encryption build at `build`; the default build's wasm file from `wasmUrl` if the app gives one.
 * A build already
 * loaded is used as it is.
 */
async function loadWasm(build?: EncryptionBuild, wasmUrl?: string): Promise<WasmModule> {
  const glue = build?.glue ?? wasmGlueUrl.href;
  let module = loaded.get(glue);
  if (!module) {
    module = await importGlue(glue);
    const file = new URL(build ? build.wasm : (wasmUrl ?? wasmFileUrl));
    let bytes: Buffer<ArrayBuffer>;
    try {
      bytes = readFileSync(file) as Buffer<ArrayBuffer>;
    } catch (error) {
      throw new StorageError(
        "storage",
        `cannot read the WebAssembly file ${file.href} (${(error as Error).message}): check \`wasmUrl\``,
      );
    }
    const exports = module.initSync({ module: bytes });
    if (build) checkEncryptionBuild(exports, file.href);
    (globalThis as Record<string, unknown>).__cairndbNodeFs = nodeFs;
    module.installNodefs();
    loaded.set(glue, module);
  }
  return module;
}

/** Sync for the engine, run by the build's `Sync` class. */
export function syncConfig(
  module: WasmModule,
  wire: SyncWire | undefined,
  openSocket?: OpenSocket,
): EngineConfig["sync"] {
  if (!wire) return undefined;
  const Sync = module.Sync;
  if (!Sync) throw new InvalidValueError("invalidValue", "this wasm build has no sync");
  return { wire, makeSync: () => new Sync(), openSocket };
}

/**
 * The encryption to open the database at `path` with: its key file unlocked by `parts`' ways
 * (`encryption-unlock.ts`), or, for a database not made yet, the ways its key file is made with.
 * The app's functions run here, in the app's process.
 */
async function unlockFile(
  module: WasmModule,
  parts: EncryptionParts,
  path: string,
  existing = false,
  answer?: (request: WayRequest) => Promise<Uint8Array | undefined>,
): Promise<EncryptionWire> {
  if (!module.keyFileForOpen) {
    throw new InvalidValueError("invalidValue", "this wasm build has no encryption at rest");
  }
  const ask = answer ?? ((request: WayRequest) => answerWay(parts, request));
  // The source of a change that is not there is refused before the app is asked anything.
  return waysForOpen(parts.data, module.keyFileForOpen(path), ask, module, existing);
}

/** Forgets the key file unlocked ahead of the open, if `wire` holds one. */
function forget(module: WasmModule, wire: EncryptionWire | undefined): void {
  if (wire?.unlocked !== undefined) module.forgetUnlocked?.(wire.unlocked);
}

/** The default folder for write-number records: a per-user state folder. */
function defaultDeviceFolder(): string {
  const home = homedir();
  const base =
    process.platform === "win32"
      ? (process.env.LOCALAPPDATA ?? join(home, "AppData", "Local"))
      : process.platform === "darwin"
        ? join(home, "Library", "Application Support")
        : (process.env.XDG_STATE_HOME ?? join(home, ".local", "state"));
  return join(base, "cairndb", "devices");
}

/**
 * Takes away the group's and others' permissions on `path`, keeping the owner's: on a regular
 * file, or on a folder when `folder` is true. A link in place of a file is not followed (a link
 * the app gave as the folder is), and anything else at the path is left as it is. A mode that cannot change (a file that is gone, not the
 * process's own, or on a file system without modes) is left as it is.
 */
function keepPrivate(path: string, folder = false): void {
  if (process.platform === "win32") return;
  let stats: Stats;
  try {
    stats = folder ? statSync(path) : lstatSync(path);
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return;
    throw error;
  }
  if (!(folder ? stats.isDirectory() : stats.isFile())) return;
  const mode = stats.mode & 0o7777;
  if (!(mode & 0o077)) return;
  try {
    chmodSync(path, mode & 0o7700);
  } catch {
    // Any failure leaves the mode as it is (`spec/storage.md` section 3).
  }
}

/**
 * A write-number record's files, as `recordFile` names them, with SQLite's files beside. The
 * native platform's records are named otherwise (`crates/cairndb/src/system.rs`).
 */
const RECORD_FILE = /^[0-9a-f]{32}\.sqlite(-wal|-shm|-journal)?$/;

/**
 * Makes the device folder `folder` if it is not there, and keeps it for its owner only: the
 * folder, and the records in it, lose the group's and others' permissions (new files are made
 * 0o600 by `node-fs.ts`). The records, and the sync device keys when `deviceKeysKey` is not
 * given, must not be read by other users of the computer. Other files in a folder the app chose
 * are left as they are. Windows has no such modes: there the folder's place (a per-user folder
 * by default) decides who may read it.
 */
function privateDeviceFolder(folder: string): void {
  mkdirSync(folder, { recursive: true, mode: 0o700 });
  if (process.platform === "win32") return;
  keepPrivate(folder, true);
  for (const entry of readdirSync(folder, { withFileTypes: true })) {
    if (entry.isFile() && RECORD_FILE.test(entry.name)) keepPrivate(join(folder, entry.name));
  }
}

/**
 * Makes an open database's files at `path` (absolute) its owner's only: the file, its log and
 * shared memory, its key file and lock file. Called once the open found CairnDB's database.
 */
function privateDatabaseFiles(path: string): void {
  for (const suffix of ["", "-wal", "-shm", "-key", ".lock"]) keepPrivate(`${path}${suffix}`);
}

/** Warned once per thread: sync device keys kept unsealed in the device folder. */
let warnedUnsealed = false;

/**
 * Tells the app once, through Node's warnings, that a database syncs without `deviceKeysKey`:
 * its device's sync keys are then kept unsealed in the device folder. `deviceKeysKey: false`
 * says so on purpose, and is not warned about.
 */
function warnUnsealedKeys(): void {
  if (warnedUnsealed) return;
  warnedUnsealed = true;
  process.emitWarning(
    "a database syncs without `deviceKeysKey`: this device's sync keys are kept unsealed in the device folder, readable by anyone who can read that folder. Give `deviceKeysKey` to `sync` to seal them, or `deviceKeysKey: false` to keep them unsealed on purpose.",
    { code: "CAIRNDB_UNSEALED_DEVICE_KEYS" },
  );
}

/** The write-number record of the database file at `path` (absolute), in `folder`. */
function recordFile(path: string, folder: string): string {
  const id = createHash("sha256").update(path).digest("hex").slice(0, 32);
  return join(folder, `${id}.sqlite`);
}

/** Removes a write-number record file and SQLite's files beside it. */
function removeRecordFile(recordPath: string): void {
  for (const suffix of ["", "-wal", "-shm", "-journal"]) {
    const file = `${recordPath}${suffix}`;
    if (nodeFs.unlink(file) !== FS_OK) {
      throw new StorageError(
        "storage",
        `cannot remove ${file}, this database's write-number record: close any program that has it open, check that its folder can be written, then delete the database again`,
      );
    }
  }
}

/**
 * Checks a Node storage kind and gives the real path of a database in a file: absolute, with
 * links resolved and, where the file exists, spelled as the file system stores it. Every spelling
 * of one file then gives one lock file and one write-number record. On Windows a path with a `:`
 * after its drive, which names a data stream inside another file, is refused.
 */
function filePath(
  module: WasmModule,
  storage: string,
  path: string | undefined,
): string | undefined {
  if (storage === "memory") return undefined;
  if (storage !== "file") {
    throw new InvalidValueError(
      "invalidValue",
      `storage \`${storage}\` is not available in Node: use "file" or "memory"`,
    );
  }
  if (path === undefined) {
    throw new InvalidValueError("invalidValue", "a database in a file needs `path`");
  }
  const absolute = resolve(path);
  if (process.platform === "win32") module.checkWindowsPath(absolute);
  const real = realPath(absolute);
  // The path a link leads to is checked too.
  if (process.platform === "win32") module.checkWindowsPath(real);
  return real;
}

/** The real path of `absolute`, as {@link filePath} gives it. */
function realPath(absolute: string): string {
  try {
    return realpathSync.native(absolute);
  } catch {
    // No such file yet: its folder's real path, and the name as given.
    try {
      return join(realpathSync.native(dirname(absolute)), basename(absolute));
    } catch {
      // No such folder either: opening fails and says so.
      return absolute;
    }
  }
}

/** A database opened in this thread, and the lock file it holds (none in memory). */
export interface OpenedHere {
  connection: Connection;
  lock: HeldLock | undefined;
}

/**
 * What the worker thread of `thread: "worker"` adds to {@link openHere}: `locked` is told the
 * lock file as soon as it is taken, and `answer` answers the questions of `encryption` in place
 * of its functions, which stay in the app's thread.
 */
export interface HereHooks {
  locked?(lock: HeldLock): void;
  answer?(request: WayRequest): Promise<Uint8Array | undefined>;
  /**
   * Whether the app was told this open failed (its `timeout` passed): then the open lets go of
   * the lock file and stops before it opens anything.
   */
  givenUp?(): boolean;
}

/**
 * Opens a database in this thread: what `thread: "main"` does, and what the worker thread of
 * `thread: "worker"` does.
 */
export async function openHere(
  options: ConnectOptions,
  hooks: HereHooks = {},
): Promise<OpenedHere> {
  const module = await loadWasm(
    buildFor({ ...options, encryption: options.encryption?.data }),
    options.wasmUrl,
  );
  // Before anything is made for the database: its lock file and write-number record.
  module.checkDatabaseName(options.name);
  const rules = await loadFunctions<RuleFunction>(options.rules, "rules");
  const migrations = await loadFunctions<MigrationFunction>(options.migrations, "migrations");
  const keyGenerator = await loadKeyGenerator(options.keyGenerator);
  // Loaded only by an app that syncs.
  const openSocket = options.sync && (await import("./node-socket.ts")).openNodeSocket;
  const path = filePath(module, options.storage, options.path);
  let recordPath: string | undefined;
  let lock: HeldLock | undefined;
  if (path !== undefined) {
    const folder = resolve(options.deviceFolder ?? defaultDeviceFolder());
    privateDeviceFolder(folder);
    recordPath = recordFile(path, folder);
    if (options.sync && !options.sync.keyWrap && !options.sync.unsealed) warnUnsealedKeys();
    lock = await takeLock(path);
    hooks.locked?.(lock);
  }
  let encryption: EncryptionWire | undefined;
  let connection: Connection;
  // This open's own copy of `deviceKeysKey`, wiped when the database closes or the open fails.
  // The object `sync()` gave the app keeps its copy, so the same options open the database again.
  const syncWire = options.sync && {
    ...options.sync,
    keyWrap: options.sync.keyWrap && new Uint8Array(options.sync.keyWrap),
  };
  const stopIfGivenUp = async () => {
    // Lets a give-up message from the app's thread arrive first.
    if (hooks.givenUp) await new Promise((resolve) => setImmediate(resolve));
    if (hooks.givenUp?.()) throw openTimedOut(options.timeout ?? 0);
  };
  try {
    await stopIfGivenUp();
    encryption =
      options.encryption && path !== undefined
        ? await unlockFile(module, options.encryption, path, false, hooks.answer)
        : undefined;
    // Nothing is opened after the app was told the open failed: the lock is let go below.
    await stopIfGivenUp();
    connection = localConnection(
      (emit) =>
        new Engine(
          (config) => {
            const db = new module.Db(config);
            // Only once the open found a CairnDB database at the path, or made one, and while
            // this process holds it: a file that is not CairnDB's is left with whatever is
            // beside it.
            try {
              if (path !== undefined) {
                module.removeTemporaryFiles(path);
                privateDatabaseFiles(path);
              }
            } catch (error) {
              db.close();
              throw error;
            }
            return db;
          },
          {
            name: options.name,
            path,
            recordPath,
            test: options.test,
            development: options.development,
            rules,
            migrations,
            keyGenerator,
            functionsBuild: options.functionsBuild,
            batchWrites: options.batchWrites,
            statementCache: options.statementCache,
            durability: options.durability,
            checkpoint: options.checkpoint,
            cacheSize: options.cacheSize,
            pageSize: options.pageSize,
            log: options.log,
            encryption,
            sync: syncConfig(module, syncWire, openSocket),
          },
          emit,
          () => {
            if (path !== undefined) {
              module.deleteDatabaseFile(
                path,
                recordPath !== undefined && existsSync(recordPath) ? recordPath : undefined,
              );
            }
          },
        ),
      {
        // A deleted database leaves no write-number record behind.
        afterRequest(request) {
          if (request.op === "deleteDatabase" && recordPath) removeRecordFile(recordPath);
        },
        release() {
          forget(module, encryption);
          syncWire?.keyWrap?.fill(0);
          lock?.release();
        },
      },
    );
  } catch (error) {
    forget(module, encryption);
    syncWire?.keyWrap?.fill(0);
    lock?.release();
    throw error;
  }
  return { connection, lock };
}

/** Opens a database in a worker thread of its own (`thread: "worker"`). */
async function openInWorker(options: ConnectOptions): Promise<Connection> {
  const { rules, migrations, keyGenerator, encryption, ...rest } = options;
  const addresses = functionsAsUrls({ rules, migrations, keyGenerator }, 'With `thread: "worker"`');
  const url =
    options.workerUrl !== undefined
      ? new URL(options.workerUrl)
      : new URL(
          import.meta.url.endsWith(".ts") ? "./node-worker.ts" : "./node-worker.js",
          import.meta.url,
        );
  // An earlier open of this file that timed out may still be letting go of it.
  const path =
    options.storage === "file" && typeof options.path === "string"
      ? realPath(resolve(options.path))
      : undefined;
  if (path !== undefined) checkNotLettingGo(path);
  const worker = new Worker(url, { name: `cairndb:${String(options.name)}` });
  let lock: HeldLock | undefined;
  let gaveUp = false;
  /** Set while the thread, told to give up, may hold a lock it has not told of yet. */
  let lockKnown: (() => void) | undefined;
  worker.on("exit", () => lockKnown?.());
  const port: WorkerPort = {
    post: (message) => worker.postMessage(message),
    listen(message, failure) {
      worker.on("message", message);
      worker.on("error", (error: Error) => failure(error.message));
      worker.on("exit", (code) => failure(`it ended, exit code ${code}`));
    },
    end() {
      // A worker thread ended while it still held the database leaves its lock file.
      worker.terminate().finally(() => lock?.release());
    },
    closeBeforeEnd: true,
    ref: () => worker.ref(),
    unref: () => worker.unref(),
    giveUp() {
      gaveUp = true;
      worker.postMessage({ kind: "giveUp" } satisfies ToWorker);
      if (lock) markLettingGo(lock);
      else if (path !== undefined) lockKnown ??= markMaybeHeld(path);
    },
  };
  return connectWorker(
    port,
    {
      kind: "init",
      options: {
        ...rest,
        ...addresses,
        encryption: encryption?.data,
      },
    },
    (message) =>
      encryption
        ? answerWay(encryption, message.request)
        : Promise.reject({ code: "invalidValue", message: "no encryption to answer with" }),
    (message) => {
      lock = adoptLock(message.path, message.token);
      if (gaveUp) markLettingGo(lock);
      lockKnown?.();
    },
  );
}

/** The log of a call with no database open, for the wasm build: entries go to `log`. */
function callLog(log: LogOptions | undefined): CallLog | undefined {
  const settings = logSettings(log);
  return (
    settings && {
      ...settings,
      notify: (event) => {
        if (event.type === "log") passLogEntry(log, event);
      },
    }
  );
}

/** Opens databases in this process: in the app's thread, or in a worker thread. */
export const nodeConnector: Connector = {
  async connect(options: ConnectOptions): Promise<Connection> {
    if (options.thread === "worker") return openInWorker(options);
    const timeout = options.timeout;
    let givenUp = false;
    let lock: HeldLock | undefined;
    const encryption = options.encryption;
    const opened = await withDeadline(
      openHere(options, {
        // Once the app was told the open failed, it is asked nothing more: no prompt, no key put.
        ...(encryption && {
          answer: (request: WayRequest) =>
            givenUp ? Promise.reject(openTimedOut(timeout ?? 0)) : answerWay(encryption, request),
        }),
        givenUp: () => givenUp,
        locked: (taken) => {
          lock = taken;
          if (givenUp) markLettingGo(taken);
        },
      }),
      timeout,
      () => {
        // The open stops after its current step, and lets go of the lock file then: not
        // before, so that a key store's `put` still running cannot overwrite the key of an
        // open tried again meanwhile.
        givenUp = true;
        if (lock) markLettingGo(lock);
        return openTimedOut(timeout ?? 0);
      },
      // Opened after the app was told it failed (it got past its last step in time): closed.
      (late) => {
        late.connection.close().catch(() => {});
      },
    );
    return opened.connection;
  },

  async changeFiles({ location, change, from, to }: ChangeFilesOptions): Promise<void> {
    const build = (from ?? to)?.data.build;
    const module = await loadWasm(build, location.wasmUrl);
    module.checkDatabaseName(location.name);
    const path = filePath(module, location.storage, location.path);
    if (path === undefined) {
      throw new InvalidValueError("invalidValue", "a database in memory has no files to change");
    }
    const lock = await takeLock(path);
    let current: EncryptionWire | undefined;
    try {
      const { encryptDatabaseFile, decryptDatabaseFile, changeFileKey } = module;
      if (!encryptDatabaseFile || !decryptDatabaseFile || !changeFileKey) {
        throw new InvalidValueError("invalidValue", "this wasm build has no encryption at rest");
      }
      if (from) {
        // A database not made yet has nothing to decrypt or change.
        current = await unlockFile(module, from, path, true);
      }
      const next = to
        ? await waysForNew(to.data, (request) => answerWay(to, request), module)
        : undefined;
      const log = callLog(location.log);
      if (change === "encrypt" && next) encryptDatabaseFile(path, location.name, next, log);
      else if (change === "decrypt" && current) decryptDatabaseFile(path, current, log);
      else if (change === "changeKey" && current && next) changeFileKey(path, current, next, log);
      else throw new InvalidValueError("invalidValue", `${change} needs other encryption options`);
    } finally {
      forget(module, current);
      lock.release();
    }
  },

  async deleteDatabase(options: DeleteOptions): Promise<void> {
    const module = await loadWasm(undefined, options.wasmUrl);
    module.checkDatabaseName(options.name);
    const path = filePath(module, options.storage, options.path);
    if (path === undefined) return;
    const recordPath = recordFile(path, resolve(options.deviceFolder ?? defaultDeviceFolder()));
    const lock = await takeLock(path);
    try {
      module.deleteDatabaseFile(
        path,
        existsSync(recordPath) ? recordPath : undefined,
        callLog(options.log),
      );
      module.removeTemporaryFiles(path);
      removeRecordFile(recordPath);
    } finally {
      lock.release();
    }
  },
};
