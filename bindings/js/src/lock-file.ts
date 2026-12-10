/**
 * The lock file that keeps a database file in Node to one process at a time (`<path>.lock`).
 * The Node file layer takes no SQLite locks, so this file is the only thing that keeps a second
 * process out.
 *
 * - **Taking it is atomic.** The lock's text (the process id and a random token) is written to a
 *   file of its own first, then linked to the lock's name, which fails if the lock exists. So a
 *   lock file is never seen half written. Where the file system has no hard links, the lock is
 *   created and then written; another process that reads it empty meanwhile counts it as held.
 * - **A lock left by a process that ended is taken over**, if the lock was written where its
 *   process id can be checked: on this host (by host name) and, on Linux, in this process-id
 *   namespace since the host last started. Any other lock is never taken over, so a container
 *   (each has a namespace of its own, also with host networking) never takes over another's
 *   lock, and neither does a container restarted after a crash, nor any process after the host
 *   restarted. Nor is a lock with this process's own id: the worker threads of one process share
 *   its id but not their locks, and an earlier process with the same id cannot be told apart. In
 *   those cases, and for a lock that cannot be read as one, the error says to delete it by hand
 *   if no process uses the database.
 * - **One process at a time takes over a left lock.** It holds `<path>.lock.break` while it
 *   checks that the lock is still the one it judged left, and removes it. Without that, two
 *   processes could each remove the other's new lock. Only the process that made a marker
 *   removes it; one left by a process that ended in the middle of a take-over is never removed
 *   automatically: the error says to delete it by hand.
 * - **A lock is removed when its process closes the database, or exits normally.** Node runs no
 *   exit code when a signal ends a process (as `docker stop` or a system shutdown sends): an
 *   app that does not close its database on `SIGTERM` leaves its lock, which is taken over only
 *   where its process id can be checked (see above).
 */

import { randomBytes } from "node:crypto";
import {
  closeSync,
  linkSync,
  openSync,
  readFileSync,
  readlinkSync,
  statSync,
  unlinkSync,
  writeSync,
} from "node:fs";
import { hostname } from "node:os";
import { DatabaseLockedError, StorageError } from "./errors.ts";

/** A lock this process holds. */
export interface HeldLock {
  /** The lock file's path. */
  readonly path: string;
  /** Removes the lock file, if it is still this one. Calling it again does nothing. */
  release(): void;
}

/**
 * Takes the lock of the database file at `path`.
 *
 * @throws {DatabaseLockedError} if a running process, this one included, holds it, or the lock
 * file cannot be read as a lock.
 * @throws {StorageError} if the lock file cannot be created.
 */
export async function takeLock(path: string): Promise<HeldLock> {
  const lock = `${path}.lock`;
  const token = randomBytes(16).toString("hex");
  const text = `${process.pid}\n${token}\n${HOST}\n${SPACE}\n`;
  for (let attempt = 0; attempt < ATTEMPTS; attempt++) {
    if (create(lock, text, token)) {
      held.set(lock, token);
      return { path: lock, release: () => release(lock, token) };
    }
    const found = read(lock);
    // Removed meanwhile: try again.
    if (found === undefined) continue;
    const owner = parse(found);
    if (!owner) {
      throw new DatabaseLockedError(
        "databaseLocked",
        `the database ${path} has a lock file that does not name a process (${lock}): another process may be opening it right now. If no process uses the database, delete ${lock}`,
      );
    }
    if (owner.host !== HOST || owner.space !== SPACE) {
      throw new DatabaseLockedError(
        "databaseLocked",
        `the database ${path} is open on another host, in another container, or was left open before this host or container restarted (lock of process ${owner.pid} on ${owner.host}): close it there first. If no process uses it, delete ${lock}`,
      );
    }
    if (owner.pid === process.pid) {
      throw new DatabaseLockedError(
        "databaseLocked",
        held.get(lock) === owner.token
          ? `the database ${path} is open in this process already: use the open database, or close it first`
          : `the database ${path} is open in this process already, in another worker thread (also one ended by terminate(), which leaves its lock), or was left by an earlier process with this process's id: close it there first. If no process or worker thread uses it, delete ${lock}`,
      );
    }
    if (isRunning(owner.pid)) {
      throw new DatabaseLockedError(
        "databaseLocked",
        `the database ${path} is open in another process (process id ${owner.pid}): close it there first. If no such process uses it, delete ${lock}`,
      );
    }
    // Left by a process that ended without closing the database.
    await takeOver(lock, found, token);
  }
  throw new DatabaseLockedError(
    "databaseLocked",
    `the lock file ${lock} kept changing while this process tried to take it: other processes keep opening and closing the database, or taking over ${lock}.break; try again`,
  );
}

/** How many times taking a lock looks again after it changed. */
const ATTEMPTS = 50;
/** How long to wait while another process takes over a left lock. */
const WAIT_MS = 20;
/** A take-over lock older than this was left by a process that ended in the middle of one. */
const STALE_TAKE_OVER_MS = 10_000;

/** The host this process runs on, as its lock names it: the host name, on one line. */
export const HOST = oneLine(hostname()) || "unknown host";

/**
 * Where this process's id means something, on Linux: its process-id namespace (one per
 * container) and the id of the host's current start. `-` elsewhere.
 */
export const SPACE = processSpace();

function processSpace(): string {
  try {
    const namespace = readlinkSync("/proc/self/ns/pid");
    const boot = readFileSync("/proc/sys/kernel/random/boot_id", "utf8");
    return oneLine(`${namespace} ${boot}`) || "-";
  } catch {
    return "-";
  }
}

function oneLine(text: string): string {
  return text.replace(/\s+/g, " ").trim();
}

/** Lock files this process holds, with their tokens; removed when it exits normally. */
const held = new Map<string, string>();
process.on("exit", () => {
  for (const [lock, token] of held) release(lock, token);
});

/** Creates `lock` holding `text`, atomically; false if it exists. */
function create(lock: string, text: string, token: string): boolean {
  const draft = `${lock}.${token}`;
  if (!createFile(draft, text)) throw cannotCreate(draft, new Error("it exists"));
  try {
    linkSync(draft, lock);
    return true;
  } catch (error) {
    if (code(error) === "EEXIST") return false;
    // No hard links on this file system: create, then write.
    return createFile(lock, text);
  } finally {
    try {
      unlinkSync(draft);
    } catch {
      // A draft left behind is never read.
    }
  }
}

/**
 * Creates the file `path` holding `text`; false if it exists. A file this call created but
 * could not write (a full disk) is removed, so it never stays behind empty.
 */
function createFile(path: string, text: string): boolean {
  let fd: number;
  try {
    fd = openSync(path, "wx");
  } catch (error) {
    if (code(error) === "EEXIST") return false;
    throw cannotCreate(path, error);
  }
  try {
    // A short write, or a failure reported only on close (some network file systems), leaves
    // the file incomplete: it is removed.
    const bytes = Buffer.from(text, "utf8");
    if (writeSync(fd, bytes) !== bytes.length) throw new Error("the disk is full");
  } catch (error) {
    try {
      closeSync(fd);
    } catch {
      // Tried once; never again (see below).
    }
    remove(path);
    throw cannotCreate(path, error);
  }
  try {
    // Closed once only, even when closing fails: the number may already belong to a file
    // another worker thread opened.
    closeSync(fd);
  } catch (error) {
    remove(path);
    throw cannotCreate(path, error);
  }
  return true;
}

/**
 * Removes the left lock `lock` if it still holds `text`, while this process holds the take-over
 * marker. If another process is taking it over, waits a moment instead.
 *
 * @throws {DatabaseLockedError} if the marker is stale: left by a process that ended in the
 * middle of a take-over. It is never removed automatically, since no removal by another
 * process can tell for certain that it is not a new one.
 */
async function takeOver(lock: string, text: string, token: string): Promise<void> {
  const marker = `${lock}.break`;
  if (!createFile(marker, token)) {
    if (isStale(marker)) {
      throw new DatabaseLockedError(
        "databaseLocked",
        `a process ended while taking over the lock file ${lock}, and left ${marker}: if no process uses the database, delete ${lock} and ${marker}`,
      );
    }
    await new Promise((resolve) => setTimeout(resolve, WAIT_MS));
    return;
  }
  try {
    if (read(lock) === text) remove(lock);
  } finally {
    // Only this process removes its marker, so the marker there is this one.
    remove(marker);
  }
}

/** Whether the file at `path` was last written more than the stale time ago, or ahead. */
function isStale(path: string): boolean {
  try {
    return Math.abs(Date.now() - statSync(path).mtimeMs) > STALE_TAKE_OVER_MS;
  } catch {
    return false;
  }
}

/** Removes `lock` if it still holds this process's `token`. */
function release(lock: string, token: string): void {
  if (held.get(lock) !== token) return;
  held.delete(lock);
  const found = read(lock);
  if (found !== undefined && parse(found)?.token === token) remove(lock);
}

/** A lock's text as its owner, or `undefined` if it is not a lock's text. */
function parse(
  text: string,
): { pid: number; token: string; host: string; space: string } | undefined {
  const match = /^(\d+)\n([0-9a-f]{32})\n([^\n]+)\n([^\n]+)\n$/.exec(text);
  return match
    ? {
        pid: Number(match[1]),
        token: match[2] as string,
        host: match[3] as string,
        space: match[4] as string,
      }
    : undefined;
}

/** The text of `path`, or `undefined` if it does not exist. */
function read(path: string): string | undefined {
  try {
    return readFileSync(path, "utf8");
  } catch (error) {
    if (code(error) === "ENOENT") return undefined;
    throw new StorageError(
      "storage",
      `cannot read the lock file ${path} (${(error as Error).message}): check that it can be read`,
    );
  }
}

function remove(path: string): void {
  try {
    unlinkSync(path);
  } catch (error) {
    if (code(error) !== "ENOENT") {
      throw new StorageError(
        "storage",
        `cannot remove the lock file ${path} (${(error as Error).message}): check that its folder can be written`,
      );
    }
  }
}

function isRunning(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return code(error) === "EPERM";
  }
}

function code(error: unknown): string | undefined {
  return (error as NodeJS.ErrnoException).code;
}

function cannotCreate(path: string, error: unknown): StorageError {
  return new StorageError(
    "storage",
    `cannot create the lock file ${path} (${(error as Error).message}): check that the database's folder exists and can be written`,
  );
}
