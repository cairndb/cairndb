/**
 * How databases open in Node: the same wasm file as in browsers, in the app's own process, with
 * databases stored as files through `node:fs`.
 *
 * One process opens a database file at a time: a lock file next to it (`<path>.lock`,
 * `lock-file.ts`) refuses a second opening, in this process or another, with `databaseLocked`.
 * Each database's write-number record is kept in a per-user folder (`deviceFolder`), away from
 * the database file.
 */

import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, realpathSync } from "node:fs";
import { homedir } from "node:os";
import { basename, dirname, join, resolve } from "node:path";
import { Engine, type MigrationFunction, type RuleFunction } from "./engine.ts";
import { InvalidValueError, StorageError } from "./errors.ts";
import { type HeldLock, takeLock } from "./lock-file.ts";
import { FS_OK, nodeFs } from "./node-fs.ts";
import type {
  Connection,
  ConnectOptions,
  Connector,
  DeleteOptions,
  EngineEvent,
} from "./protocol.ts";
import { importGlue, type WasmModule, wasmFileUrl } from "./wasm.ts";

let wasm: WasmModule | undefined;

/** Loads the wasm file once per process and installs the file system. */
async function loadWasm(): Promise<WasmModule> {
  if (!wasm) {
    const module = await importGlue();
    module.initSync({ module: readFileSync(wasmFileUrl) });
    (globalThis as Record<string, unknown>).__cairndbNodeFs = nodeFs;
    module.installNodefs();
    wasm = module;
  }
  return wasm;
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
    const module = await loadWasm();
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
    let listener: (event: EngineEvent) => void = () => {};
    const pending: EngineEvent[] = [];
    const engine = new Engine(
      (config) => new module.Db(config),
      {
        name: options.name,
        path,
        recordPath,
        test: options.test,
        development: options.development,
        rules,
        migrations,
        functionsBuild: options.functionsBuild,
        log: options.log,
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
    const release = () => lock?.release();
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

  async deleteDatabase(options: DeleteOptions): Promise<void> {
    const module = await loadWasm();
    module.checkDatabaseName(options.name);
    const path = filePath(module, options.storage, options.path);
    if (path === undefined) return;
    const recordPath = recordFile(path, resolve(options.deviceFolder ?? defaultDeviceFolder()));
    const lock = await takeLock(path);
    try {
      module.deleteDatabaseFile(path, existsSync(recordPath) ? recordPath : undefined);
      removeRecordFile(recordPath);
    } finally {
      lock.release();
    }
  },
};
