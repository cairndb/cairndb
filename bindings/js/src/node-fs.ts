/**
 * The file system functions the wasm file calls in Node (`crates/cairndb-wasm/src/nodefs.rs`),
 * over `node:fs`.
 */

import { randomBytes } from "node:crypto";
import {
  closeSync,
  existsSync,
  fstatSync,
  fsyncSync,
  ftruncateSync,
  lstatSync,
  openSync,
  readSync,
  renameSync,
  unlinkSync,
  writeSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";

/**
 * The mode of every file the wasm file makes (a database, its log, its key file, a
 * write-number record, a temporary file): its owner's only. Ignored on Windows.
 */
const NEW_FILE_MODE = 0o600;

/**
 * What `write`, `truncate`, `sync` and `unlink` return: done, failed, or failed because the disk
 * is full.
 */
export const FS_OK = 0;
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
export const nodeFs = {
  open(path: string, create: boolean, exclusive: boolean, readOnly: boolean): number {
    try {
      if (readOnly) return openSync(path, "r");
      if (create && exclusive) return openSync(path, "wx+", NEW_FILE_MODE);
      try {
        return openSync(path, "r+");
      } catch (error) {
        if (create && (error as NodeJS.ErrnoException).code === "ENOENT") {
          return openSync(path, "w+", NEW_FILE_MODE);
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
  /** Whether a file SQLite may read is at the path, following links, as SQLite asks. */
  exists(path: string): boolean {
    try {
      return existsSync(path);
    } catch {
      return false;
    }
  },
  /**
   * Whether anything is at the path, for deleting: 1 for a file, a folder, or a link, even one
   * to nothing; 0 for nothing (a path under a file holds nothing); -1 if the file system cannot
   * say.
   */
  present(path: string): number {
    try {
      return lstatSync(path, { throwIfNoEntry: false }) === undefined ? 0 : 1;
    } catch (error) {
      return (error as NodeJS.ErrnoException).code === "ENOTDIR" ? 0 : -1;
    }
  },
  /** Removes a file: done (also when there is no such file) or failed. */
  unlink(path: string): number {
    try {
      unlinkSync(path);
      return FS_OK;
    } catch (error) {
      return (error as NodeJS.ErrnoException).code === "ENOENT" ? FS_OK : FS_FAILED;
    }
  },
  /**
   * Renames a file, replacing the target, then syncs the folder: done or failed. Node cannot
   * open a folder to sync it on Windows, so there the rename is left to the file system's own
   * journal.
   */
  rename(from: string, to: string): number {
    try {
      renameSync(from, to);
    } catch {
      return FS_FAILED;
    }
    if (process.platform !== "win32") {
      try {
        const fd = openSync(dirname(to), "r");
        try {
          fsyncSync(fd);
        } finally {
          closeSync(fd);
        }
      } catch {
        return FS_FAILED;
      }
    }
    return FS_OK;
  },
  tempPath(n: number): string {
    return join(tmpdir(), `cairndb-${process.pid}-${n}-${randomBytes(6).toString("hex")}`);
  },
};
