/**
 * CairnDB in Node: the same wasm file as in browsers, in the app's own process, with
 * databases stored as files through `node:fs`.
 *
 * One process opens a database file at a time: a lock file next to it (`<path>.lock`) refuses a
 * second opening, in this process or another, with `databaseLocked`. Each database's
 * write-number record is kept in a per-user folder (`deviceFolder`), away from the database
 * file.
 */

import { createHash, randomBytes } from "node:crypto";
import {
  closeSync,
  existsSync,
  fstatSync,
  fsyncSync,
  ftruncateSync,
  mkdirSync,
  openSync,
  readFileSync,
  readSync,
  unlinkSync,
  writeFileSync,
  writeSync,
} from "node:fs";
import { homedir, tmpdir } from "node:os";
import { join, resolve } from "node:path";
import {
  type DatabaseOptions,
  type DatabaseWith,
  type DeleteDatabaseOptions,
  openDatabase,
  removeDatabase,
  setConnector,
} from "./database.ts";
import { Engine, type MigrationFunction, type RuleFunction } from "./engine.ts";
import { DatabaseLockedError, InvalidValueError, StorageError } from "./errors.ts";
import type {
  Connection,
  ConnectOptions,
  Connector,
  DeleteOptions,
  EngineEvent,
} from "./protocol.ts";
import type { CollectionsInput, Shapes } from "./schema.ts";
import { importGlue, type WasmModule, wasmFileUrl } from "./wasm.ts";

/** What `write`, `truncate` and `sync` return: done, failed, or failed because the disk is full. */
const FS_OK = 0;
const FS_FAILED = 1;
const FS_FULL = 2;

/** A failed write, truncate or sync: a full disk or quota is `SQLITE_FULL`, so `storageFull`. */
function fsFailure(error: unknown): number {
  const code = (error as NodeJS.ErrnoException).code;
  return code === "ENOSPC" || code === "EDQUOT" ? FS_FULL : FS_FAILED;
}

/**
 * The file system functions the wasm file calls (see `crates/cairndb-wasm/src/nodefs.rs`). None
 * may throw: an exception would pass through SQLite and Rust and leave them broken, so each
 * failure is a return value.
 */
const nodeFs = {
  open(path: string, create: boolean, exclusive: boolean): number {
    try {
      if (create && exclusive) return openSync(path, "wx+");
      try {
        return openSync(path, "r+");
      } catch (error) {
        if (create && (error as NodeJS.ErrnoException).code === "ENOENT") {
          return openSync(path, "w+");
        }
        throw error;
      }
    } catch {
      return -1;
    }
  },
  close(fd: number): void {
    try {
      closeSync(fd);
    } catch {
      // Nothing to do: the descriptor is gone either way.
    }
  },
  /** The bytes read (fewer at the end of the file), or -1. */
  read(fd: number, buffer: Uint8Array, offset: number): number {
    try {
      let done = 0;
      while (done < buffer.length) {
        const n = readSync(fd, buffer, done, buffer.length - done, offset + done);
        if (n === 0) break;
        done += n;
      }
      return done;
    } catch {
      return -1;
    }
  },
  write(fd: number, buffer: Uint8Array, offset: number): number {
    try {
      let done = 0;
      while (done < buffer.length) {
        done += writeSync(fd, buffer, done, buffer.length - done, offset + done);
      }
      return FS_OK;
    } catch (error) {
      return fsFailure(error);
    }
  },
  truncate(fd: number, size: number): number {
    try {
      ftruncateSync(fd, size);
      return FS_OK;
    } catch (error) {
      return fsFailure(error);
    }
  },
  sync(fd: number): number {
    try {
      fsyncSync(fd);
      return FS_OK;
    } catch (error) {
      return fsFailure(error);
    }
  },
  /** The file's size, or -1. */
  size(fd: number): number {
    try {
      return fstatSync(fd).size;
    } catch {
      return -1;
    }
  },
  exists(path: string): boolean {
    try {
      return existsSync(path);
    } catch {
      return false;
    }
  },
  unlink(path: string): void {
    try {
      unlinkSync(path);
    } catch {
      // Already gone.
    }
  },
  tempPath(n: number): string {
    return join(tmpdir(), `cairndb-${process.pid}-${n}-${randomBytes(6).toString("hex")}`);
  },
};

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
export function defaultDeviceFolder(): string {
  const home = homedir();
  const base =
    process.platform === "win32"
      ? (process.env.LOCALAPPDATA ?? join(home, "AppData", "Local"))
      : process.platform === "darwin"
        ? join(home, "Library", "Application Support")
        : (process.env.XDG_STATE_HOME ?? join(home, ".local", "state"));
  return join(base, "cairndb", "devices");
}

/** Lock files this process holds, removed when it exits. */
const heldLocks = new Set<string>();
process.on("exit", () => {
  for (const lock of heldLocks) {
    try {
      unlinkSync(lock);
    } catch {
      // Already gone.
    }
  }
});

function isRunning(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return (error as NodeJS.ErrnoException).code === "EPERM";
  }
}

/** Takes the lock file of the database at `path`, or fails if a running process holds it. */
function takeLock(path: string): string {
  const lock = `${path}.lock`;
  for (let attempt = 0; attempt < 2; attempt++) {
    try {
      writeFileSync(lock, String(process.pid), { flag: "wx" });
      heldLocks.add(lock);
      return lock;
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "EEXIST") {
        throw new StorageError("storage", `cannot create ${lock}: ${(error as Error).message}`);
      }
      const pid = Number.parseInt(readFileSync(lock, "utf8"), 10);
      if (Number.isInteger(pid) && (pid === process.pid || isRunning(pid))) {
        throw new DatabaseLockedError(
          "databaseLocked",
          `the database ${path} is open in ${pid === process.pid ? "this" : "another"} process (${lock})`,
        );
      }
      // Left by a process that ended without closing the database.
      unlinkSync(lock);
    }
  }
  throw new StorageError("storage", `cannot take ${lock}`);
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
  for (const suffix of ["", "-wal", "-shm", "-journal"]) nodeFs.unlink(`${recordPath}${suffix}`);
}

/** Checks a Node storage kind and gives the absolute path of a database in a file. */
function filePath(storage: string, path: string | undefined): string | undefined {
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
  return resolve(path);
}

/** Opens databases in this process. */
export const nodeConnector: Connector = {
  async connect(options: ConnectOptions): Promise<Connection> {
    const module = await loadWasm();
    const rules = await loadFunctions<RuleFunction>(options.rules, "rules");
    const migrations = await loadFunctions<MigrationFunction>(options.migrations, "migrations");
    const path = filePath(options.storage, options.path);
    let recordPath: string | undefined;
    let lock: string | undefined;
    if (path !== undefined) {
      const folder = resolve(options.deviceFolder ?? defaultDeviceFolder());
      mkdirSync(folder, { recursive: true });
      recordPath = recordFile(path, folder);
      lock = takeLock(path);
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
        requireIndex: options.requireIndex,
        development: options.development,
        rules,
        migrations,
        functionsBuild: options.functionsBuild,
        log: options.log,
      },
      (_session, event) => pending.push(event),
    );
    let closed = false;
    const release = () => {
      if (lock) {
        heldLocks.delete(lock);
        nodeFs.unlink(lock);
        lock = undefined;
      }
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
              if (closed) throw { code: "storage", message: "the database is closed" };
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
      onRestart() {
        // One process: the engine never moves.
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
    const path = filePath(options.storage, options.path);
    if (path === undefined) return;
    const module = await loadWasm();
    const recordPath = recordFile(path, resolve(options.deviceFolder ?? defaultDeviceFolder()));
    const lock = takeLock(path);
    try {
      module.deleteDatabaseFile(path, existsSync(recordPath) ? recordPath : undefined);
      removeRecordFile(recordPath);
    } finally {
      heldLocks.delete(lock);
      nodeFs.unlink(lock);
    }
  },
};

setConnector(nodeConnector);

/**
 * Opens a database, creating it if it does not exist.
 *
 * ```ts
 * const db = await createDatabase({ name: "shop", path: "shop.cairndb" });
 * const shop = await db.addCollections({ products: { schema: { primaryKey: "id", fields: { ... } } } });
 * ```
 *
 * Without `path`, the database is in memory and gone when it is closed.
 */
export function createDatabase<const C extends CollectionsInput = Record<never, never>>(
  options: DatabaseOptions<C>,
): Promise<DatabaseWith<Shapes<C>>> {
  return openDatabase(options, nodeConnector, "memory");
}

/**
 * Deletes a database that is not open: its file, SQLite's files beside it, and its write-number
 * record (`spec/data-model.md` section 2). It does not open it, so a database that cannot be
 * opened can still be deleted. A path with no database is nothing to delete. To delete an open
 * database, use its `deleteDatabase` method.
 *
 * ```ts
 * await deleteDatabase({ name: "shop", path: "shop.cairndb" });
 * ```
 *
 * @throws {DatabaseLockedError} if the database is open, in this process or another.
 * @throws {InvalidValueError} if the file is not a CairnDB database; it is left as it is.
 */
export function deleteDatabase(options: DeleteDatabaseOptions): Promise<void> {
  return removeDatabase(options, nodeConnector, "memory");
}

export * from "./index.ts";
