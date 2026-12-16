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
 */

import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, realpathSync } from "node:fs";
import { homedir } from "node:os";
import { basename, dirname, join, resolve } from "node:path";
import {
  answerWay,
  type EncryptionBuild,
  type EncryptionParts,
  type EncryptionWire,
} from "./encryption-data.ts";
import { waysForNew, waysForOpen } from "./encryption-unlock.ts";
import { Engine, type MigrationFunction, type RuleFunction } from "./engine.ts";
import { InvalidValueError, StorageError } from "./errors.ts";
import { type HeldLock, takeLock } from "./lock-file.ts";
import { FS_OK, nodeFs } from "./node-fs.ts";
import type {
  ChangeFilesOptions,
  Connection,
  ConnectOptions,
  Connector,
  DeleteOptions,
  EngineEvent,
} from "./protocol.ts";
import { importGlue, type WasmModule, wasmFileUrl, wasmGlueUrl } from "./wasm.ts";

/** The wasm builds loaded in this process, by the address of their glue. */
const loaded = new Map<string, WasmModule>();

/**
 * Loads a wasm build once per process and installs the file system: the default build, or the
 * encryption build at `build`.
 */
async function loadWasm(build?: EncryptionBuild): Promise<WasmModule> {
  const glue = build?.glue ?? wasmGlueUrl.href;
  let module = loaded.get(glue);
  if (!module) {
    module = await importGlue(glue);
    module.initSync({ module: readFileSync(build ? new URL(build.wasm) : wasmFileUrl) });
    (globalThis as Record<string, unknown>).__cairndbNodeFs = nodeFs;
    module.installNodefs();
    loaded.set(glue, module);
  }
  return module;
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
): Promise<EncryptionWire> {
  if (!module.keyFileForOpen) {
    throw new InvalidValueError("invalidValue", "this wasm build has no encryption at rest");
  }
  const ask = (request: Parameters<typeof answerWay>[1]) => answerWay(parts, request);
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
 * Functions given as an object, or as the URL of a module that exports them under `name` (or as
 * its default export, for rules).
 */
async function loadFunctions<F>(
  given: unknown,
  name: "rules" | "migrations",
): Promise<Record<string, F> | undefined> {
  if (given === undefined) return undefined;
  if (given instanceof URL || typeof given === "string") {
    const module = (await import(given instanceof URL ? given.href : given)) as Record<
      string,
      Record<string, F> | undefined
    >;
    return module[name] ?? (name === "rules" ? module.default : undefined);
  }
  if (typeof given === "object" && given !== null) {
    for (const [key, value] of Object.entries(given)) {
      if (typeof value !== "function") {
        throw new InvalidValueError("invalidValue", `\`${name}.${key}\` is not a function`);
      }
    }
    return given as Record<string, F>;
  }
  throw new InvalidValueError(
    "invalidValue",
    `\`${name}\` is an object of functions or a module URL`,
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

/** Opens databases in this process. */
export const nodeConnector: Connector = {
  async connect(options: ConnectOptions): Promise<Connection> {
    const module = await loadWasm(options.encryption?.data.build);
    // Before anything is made for the database: its lock file and write-number record.
    module.checkDatabaseName(options.name);
    const rules = await loadFunctions<RuleFunction>(options.rules, "rules");
    const migrations = await loadFunctions<MigrationFunction>(options.migrations, "migrations");
    const path = filePath(module, options.storage, options.path);
    let recordPath: string | undefined;
    let lock: HeldLock | undefined;
    if (path !== undefined) {
      const folder = resolve(options.deviceFolder ?? defaultDeviceFolder());
      mkdirSync(folder, { recursive: true });
      recordPath = recordFile(path, folder);
      lock = await takeLock(path);
    }
    let encryption: EncryptionWire | undefined;
    try {
      encryption =
        options.encryption && path !== undefined
          ? await unlockFile(module, options.encryption, path)
          : undefined;
    } catch (error) {
      lock?.release();
      throw error;
    }
    let listener: (event: EngineEvent) => void = () => {};
    const pending: EngineEvent[] = [];
    const engine = new Engine(
      (config) => {
        const db = new module.Db(config);
        // Only once the open found a CairnDB database at the path, or made one, and while this
        // process holds it: a file that is not CairnDB's is left with whatever is beside it.
        try {
          if (path !== undefined) module.removeTemporaryFiles(path);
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
        functionsBuild: options.functionsBuild,
        batchWrites: options.batchWrites,
        statementCache: options.statementCache,
        durability: options.durability,
        checkpoint: options.checkpoint,
        cacheSize: options.cacheSize,
        pageSize: options.pageSize,
        log: options.log,
        encryption,
      },
      (_session, event) => pending.push(event),
      () => {
        if (path !== undefined) {
          module.deleteDatabaseFile(
            path,
            recordPath !== undefined && existsSync(recordPath) ? recordPath : undefined,
          );
        }
      },
    );
    let closed = false;
    const release = () => {
      forget(module, encryption);
      lock?.release();
    };
    return {
      request(request) {
        // A later microtask: a listener that writes never re-enters the engine.
        return new Promise((resolvePromise, reject) => {
          queueMicrotask(() => {
            let result: unknown;
            let failure: unknown;
            let failed = false;
            try {
              if (closed) throw { code: "databaseClosed", message: "the database is closed" };
              result = engine.handle("local", request);
              // A deleted database leaves no write-number record behind.
              if (request.op === "deleteDatabase" && recordPath) removeRecordFile(recordPath);
            } catch (error) {
              failed = true;
              failure = error;
            }
            for (const event of pending.splice(0)) listener(event);
            if (failed) reject(failure);
            else resolvePromise(result);
          });
        });
      },
      listen(next) {
        listener = next;
      },
      async close() {
        if (closed) return;
        closed = true;
        try {
          engine.close();
        } finally {
          release();
        }
      },
    };
  },

  async changeFiles({ location, change, from, to }: ChangeFilesOptions): Promise<void> {
    const build = (from ?? to)?.data.build;
    const module = await loadWasm(build);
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
      if (change === "encrypt" && next) encryptDatabaseFile(path, next);
      else if (change === "decrypt" && current) decryptDatabaseFile(path, current);
      else if (change === "changeKey" && current && next) changeFileKey(path, current, next);
      else throw new InvalidValueError("invalidValue", `${change} needs other encryption options`);
    } finally {
      forget(module, current);
      lock.release();
    }
  },

  async deleteDatabase(options: DeleteOptions): Promise<void> {
    const module = await loadWasm();
    module.checkDatabaseName(options.name);
    const path = filePath(module, options.storage, options.path);
    if (path === undefined) return;
    const recordPath = recordFile(path, resolve(options.deviceFolder ?? defaultDeviceFolder()));
    const lock = await takeLock(path);
    try {
      module.deleteDatabaseFile(path, existsSync(recordPath) ? recordPath : undefined);
      module.removeTemporaryFiles(path);
      removeRecordFile(recordPath);
    } finally {
      lock.release();
    }
  },
};
