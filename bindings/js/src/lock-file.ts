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
  accessSync,
  closeSync,
  constants,
  linkSync,
  openSync,
  readFileSync,
  readlinkSync,
  statSync,
  unlinkSync,
  writeSync,
} from "node:fs";
import { hostname } from "node:os";
import { dirname } from "node:path";
import { DatabaseLockedError, StorageError } from "./errors.ts";

/** A lock this process holds. */
export interface HeldLock {
  /** The lock file's path. */
  readonly path: string;
  /** The random token written in the lock file, which tells this lock apart from a later one. */
  readonly token: string;
  /** Removes the lock file, if it is still this one. Calling it again does nothing. */
  release(): void;
}

/**
 * Makes this thread answer for a lock a worker thread of this process took (`token` is the
 * lock's): it is removed when this thread releases it, or when the process exits normally, if
 * it is still that lock. A worker thread runs no exit code when the process exits, and leaves
 * its lock if it is ended by `terminate()`.
 */
export function adoptLock(path: string, token: string): HeldLock {
  held.set(path, token);
  return { path, token, release: () => release(path, token) };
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
  const marker = `${lock}.break`;
  for (let attempt = 0; attempt < ATTEMPTS; attempt++) {
    if (attempt === ATTEMPTS - 1) {
      refused.delete(lock);
      refused.delete(marker);
    }
    if (create(lock, text, token)) {
      held.set(lock, token);
      return { path: lock, token, release: () => release(lock, token) };
    }
    const found = read(lock, RACING);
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
      checkNotLettingGo(path);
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
  const error = refused.get(lock) ?? refused.get(marker);
  refused.delete(lock);
  refused.delete(marker);
  if (error !== undefined) {
    // Refused at every try, not only while another process removed it.
    throw new StorageError(
      "storage",
      `cannot take the lock file ${lock} (${(error as Error).message}): another program, such as an antivirus or backup tool, may hold it, or this account may lack the rights to it`,
    );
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

/** Lock files of opens that timed out and are still letting go of them. */
const lettingGo = new Set<string>();

/**
 * Marks `lock` as held by an open that timed out: until it is released, opening the database
 * again in this process says to try again shortly, not to delete the lock file.
 */
export function markLettingGo(lock: HeldLock): void {
  if (held.get(lock.path) === lock.token) lettingGo.add(lock.path);
}

/** Lock files that worker threads told to give up may hold unknown to this thread: how many. */
const maybeHeld = new Map<string, number>();

/**
 * Says that a worker thread was told to give up opening the database at `path` before this
 * thread knew of its lock: it may hold one, or still take it. Until the function returned is
 * called, opening the database again in this process says to try again shortly.
 */
export function markMaybeHeld(path: string): () => void {
  const lock = `${path}.lock`;
  maybeHeld.set(lock, (maybeHeld.get(lock) ?? 0) + 1);
  let known = false;
  return () => {
    if (known) return;
    known = true;
    const left = (maybeHeld.get(lock) ?? 1) - 1;
    if (left > 0) maybeHeld.set(lock, left);
    else maybeHeld.delete(lock);
  };
}

/**
 * @throws {DatabaseLockedError} if an open of the database at `path` in this process timed out
 * and still lets go of it.
 */
export function checkNotLettingGo(path: string): void {
  const lock = `${path}.lock`;
  if (!lettingGo.has(lock) && !maybeHeld.has(lock)) return;
  throw new DatabaseLockedError(
    "databaseLocked",
    `an open of the database ${path} in this process timed out and is still letting go of it: try again shortly. Do not delete its lock file`,
  );
}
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
    return createFile(lock, text, RACING);
  } finally {
    try {
      unlinkSync(draft);
    } catch {
      // A draft left behind is never read.
    }
  }
}

/**
 * Passed for a file that other processes race to create and remove (the lock, and the marker
 * of a take-over), where on Windows a refusal may be a race lost ({@link isBeingRemoved}).
 */
const RACING = true;

/**
 * Creates the file `path` holding `text`; false if it exists. A file this call created but
 * could not write (a full disk) is removed, so it never stays behind empty.
 */
function createFile(path: string, text: string, racing = false): boolean {
  let fd: number;
  try {
    // Its owner's only, as every file beside the database (`spec/storage.md` section 3).
    fd = openSync(path, "wx", 0o600);
  } catch (error) {
    if (code(error) === "EEXIST" || (racing && isBeingRemoved(error, path))) return false;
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
  if (!createFile(marker, token, RACING)) {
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
    if (read(lock, RACING) === text) remove(lock, RACING);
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
  lettingGo.delete(lock);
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
function read(path: string, racing = false): string | undefined {
  try {
    return readFileSync(path, "utf8");
  } catch (error) {
    if (code(error) === "ENOENT" || (racing && isBeingRemoved(error, path))) return undefined;
    throw new StorageError(
      "storage",
      `cannot read the lock file ${path} (${(error as Error).message}): check that it can be read`,
    );
  }
}

function remove(path: string, racing = false): void {
  try {
    unlinkSync(path);
  } catch (error) {
    if (code(error) !== "ENOENT" && !(racing && isBeingRemoved(error, path))) {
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

/**
 * The last error {@link isBeingRemoved} took for a race lost, by file: if the last try to take
 * a lock ends so, the error is reported as it is.
 */
const refused = new Map<string, unknown>();

/**
 * Whether `error`, from opening or removing the file `path`, may mean that another process is
 * removing a file of that name: on Windows a deleted file stays until every process has closed
 * it, and meanwhile opening, creating or removing one of its name fails with `EPERM` (sometimes
 * `EACCES` or `EBUSY`). The lock and its take-over marker are removed by the processes that race
 * for them, so this is taken for a race lost. A folder that is missing or marked read-only is
 * not a race; Windows cannot tell a race from a lack of rights otherwise, so a lock still
 * refused at the last try is reported as the error it is (`takeLock`).
 */
function isBeingRemoved(error: unknown, path: string): boolean {
  const kind = code(error);
  if (process.platform !== "win32") return false;
  if (kind !== "EPERM" && kind !== "EACCES" && kind !== "EBUSY") return false;
  try {
    // On Windows this checks that the folder exists and is not read-only, not its rights.
    accessSync(dirname(path), constants.W_OK);
  } catch {
    return false;
  }
  refused.set(path, error);
  return true;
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
