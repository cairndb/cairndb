/**
 * CairnDB in Node: the same wasm file as in browsers, in the app's own process, with
 * databases stored as files through `node:fs`.
 *
 * One process opens a database file at a time: a lock file next to it (`<path>.lock`) refuses a
 * second process with `storage`. Each database's write-number record is kept in a per-user
 * folder (`deviceFolder`), away from the database file.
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
import { type DatabaseOptions, type DatabaseWith, openDatabase, setConnector } from "./database.ts";
import { Engine, type RuleFunction } from "./engine.ts";
import { InvalidValueError, StorageError } from "./errors.ts";
import type { Connection, ConnectOptions, Connector, EngineEvent } from "./protocol.ts";
import type { CollectionsInput, Shapes } from "./schema.ts";
import { importGlue, type WasmModule, wasmFileUrl } from "./wasm.ts";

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
  write(fd: number, buffer: Uint8Array, offset: number): boolean {
    try {
      let done = 0;
      while (done < buffer.length) {
        done += writeSync(fd, buffer, done, buffer.length - done, offset + done);
      }
      return true;
    } catch {
      return false;
    }
  },
  truncate(fd: number, size: number): boolean {
    try {
      ftruncateSync(fd, size);
      return true;
    } catch {
      return false;
    }
  },
  sync(fd: number): boolean {
    try {
      fsyncSync(fd);
      return true;
    } catch {
      return false;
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
        throw new StorageError(
          "storage",
          `the database ${path} is open in ${pid === process.pid ? "this" : "another"} process (${lock})`,
        );
      }
      // Left by a process that ended without closing the database.
      unlinkSync(lock);
    }
  }
  throw new StorageError("storage", `cannot take ${lock}`);
}

async function loadRules(rules: unknown): Promise<Record<string, RuleFunction> | undefined> {
  if (rules === undefined) return undefined;
  if (rules instanceof URL || typeof rules === "string") {
    const module = (await import(rules instanceof URL ? rules.href : rules)) as {
      rules?: Record<string, RuleFunction>;
      default?: Record<string, RuleFunction>;
    };
    return module.rules ?? module.default;
  }
  if (typeof rules === "object" && rules !== null) {
    for (const [name, rule] of Object.entries(rules)) {
      if (typeof rule !== "function") {
        throw new InvalidValueError("invalidValue", `the rule \`${name}\` is not a function`);
      }
    }
    return rules as Record<string, RuleFunction>;
  }
  throw new InvalidValueError("invalidValue", "rules are an object of functions or a module URL");
}

/** Opens databases in this process. */
export const nodeConnector: Connector = {
  async connect(options: ConnectOptions): Promise<Connection> {
    const module = await loadWasm();
    const rules = await loadRules(options.rules);
    let path: string | undefined;
    let recordPath: string | undefined;
    let lock: string | undefined;
    if (options.storage === "file") {
      if (options.path === undefined) {
        throw new InvalidValueError("invalidValue", "a database in a file needs `path`");
      }
      path = resolve(options.path);
      const folder = resolve(options.deviceFolder ?? defaultDeviceFolder());
      mkdirSync(folder, { recursive: true });
      const id = createHash("sha256").update(path).digest("hex").slice(0, 32);
      recordPath = join(folder, `${id}.sqlite`);
      lock = takeLock(path);
    } else if (options.storage !== "memory") {
      throw new InvalidValueError(
        "invalidValue",
        `storage \`${options.storage}\` is not available in Node: use "file" or "memory"`,
      );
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

export * from "./index.ts";
