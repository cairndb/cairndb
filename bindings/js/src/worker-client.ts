/**
 * The app's side of a Worker that hosts a database's engine: the browser's dedicated Worker
 * (`browser-connector.ts`) and Node's worker thread (`node-connector.ts`). It sends the
 * messages of `worker-messages.ts`, answers the Worker's questions of `encryption` with the
 * app's functions, and applies `timeout`.
 */

import {
  closeTimedOut,
  DEFAULT_LEADER_WAIT,
  MAX_DELAY,
  openTimedOut,
  requestTimedOut,
} from "./deadline.ts";
import { type ErrorData, toErrorData } from "./errors.ts";
import { type LogOptions, passLogEntry } from "./log.ts";
import type { Connection, EngineEvent } from "./protocol.ts";
import type { FromWorker, ToWorker } from "./worker-messages.ts";

/** A Worker as this module uses it, whatever the platform. */
export interface WorkerPort {
  post(message: ToWorker): void;
  /** Gives each message of the Worker, and its failure. Called once. */
  listen(message: (message: FromWorker) => void, failure: (message: string) => void): void;
  /** Ends the Worker at once. */
  end(): void;
  /**
   * Whether ending a Worker that holds the database leaves something behind (Node's lock file):
   * then a Worker whose open took too long is ended only once it opened and closed again.
   */
  closeBeforeEnd: boolean;
  /**
   * Node: whether the Worker keeps the process running. It does while it opens and while a
   * request waits for its answer, as a database in the app's own thread would.
   */
  ref?(): void;
  unref?(): void;
  /** Tells the Worker that the app was told its open failed, so that it stops soon. */
  giveUp?(): void;
}

/** Answers the Worker's question of `encryption` with the app's functions. */
/**
 * Answers the Worker's question of `encryption` with the app's functions. `givenUp` says whether
 * the app was told the open failed: then no function is called any more, such as a prompt the
 * answer waited to show until the page was shown.
 */
export type Answerer = (
  message: FromWorker & { kind: "ask" },
  givenUp: () => boolean,
) => Promise<Uint8Array | undefined>;

/**
 * Opens a database in the Worker behind `port` with `init`, and gives the connection to it.
 * `locked` gets the lock file a Node worker thread took. With `timeout`, an open that takes
 * longer fails with `databaseLocked`, and each request with `storage`.
 */
export async function connectWorker(
  port: WorkerPort,
  init: ToWorker & { kind: "init" },
  answer: Answerer,
  locked?: (message: FromWorker & { kind: "locked" }) => void,
): Promise<Connection> {
  const { timeout } = init.options;
  const waiting = new Map<
    number,
    { resolve: (value: unknown) => void; reject: (error: ErrorData) => void }
  >();
  let nextId = 1;
  let listener: (event: EngineEvent) => void = () => {};
  let opening: { resolve: () => void; reject: (error: ErrorData) => void } | undefined;
  /** Set once the open took longer than `timeout`: the app has been told it failed. */
  let gaveUp = false;
  /** Set once the Worker failed or ended: nothing sent to it is answered any more. */
  let dead: ErrorData | undefined;
  /** The Worker's questions the app's functions are answering now, by number. */
  const asking = new Set<number>();
  const failAll = (error: ErrorData) => {
    for (const entry of waiting.values()) entry.reject(error);
    waiting.clear();
  };
  /** Forgets request `id`; with none left, the Worker no longer keeps the process running. */
  const done = (id: number): boolean => {
    const found = waiting.delete(id);
    if (waiting.size === 0) port.unref?.();
    return found;
  };
  const call = (message: ToWorker & { id: number }, limit = timeout): Promise<unknown> =>
    new Promise((resolve, reject) => {
      if (dead) {
        reject(dead);
        return;
      }
      let timer: ReturnType<typeof setTimeout> | undefined;
      port.ref?.();
      waiting.set(message.id, {
        resolve: (value) => {
          clearTimeout(timer);
          resolve(value);
        },
        reject: (error) => {
          clearTimeout(timer);
          reject(error);
        },
      });
      if (limit !== undefined) {
        timer = setTimeout(() => {
          if (done(message.id)) {
            reject(message.kind === "close" ? closeTimedOut(limit) : requestTimedOut(limit));
          }
        }, limit);
      }
      try {
        port.post(message);
      } catch (error) {
        // Not a value the Worker can be sent, such as a Proxy or a function.
        clearTimeout(timer);
        done(message.id);
        reject({
          code: "invalidValue",
          message: `a value that cannot be sent to the database's Worker (${(error as Error).message}): give plain values`,
        });
      }
    });
  port.listen(
    (message) => {
      switch (message.kind) {
        case "locked":
          locked?.(message);
          return;
        case "ready":
          // Opened after the app was told it failed: closed again, then ended.
          if (gaveUp) call({ kind: "close", id: nextId++ }).finally(() => port.end());
          else opening?.resolve();
          return;
        case "failed":
          if (gaveUp) port.end();
          else opening?.reject(message.error);
          return;
        case "ask":
          // An open the app was told failed asks the app nothing more: no prompt, no key put.
          if (gaveUp) {
            port.post({ kind: "answer", id: message.id, error: openTimedOut(timeout ?? 0) });
            return;
          }
          asking.add(message.id);
          answerAsk(port, message, (asked) =>
            answer(asked, () => gaveUp)
              .then((value) => {
                // Answered after the app was told the open failed: not used.
                if (gaveUp) throw openTimedOut(timeout ?? 0);
                return value;
              })
              .finally(() => {
                asking.delete(message.id);
                if (gaveUp && asking.size === 0 && !port.closeBeforeEnd) port.end();
              }),
          );
          return;
        case "response": {
          const entry = waiting.get(message.id);
          if (!entry) return;
          done(message.id);
          if (message.ok) entry.resolve(message.value);
          else entry.reject(message.error);
          return;
        }
        case "event":
          listener(message.event);
          return;
        case "deleted":
        case "changed":
          return;
      }
    },
    (text) => {
      const error = { code: "storage", message: `the database's Worker failed: ${text}` };
      dead ??= error;
      opening?.reject(error);
      failAll(error);
    },
  );
  let openTimer: ReturnType<typeof setTimeout> | undefined;
  try {
    await new Promise<void>((resolve, reject) => {
      opening = { resolve, reject };
      if (timeout !== undefined) {
        openTimer = setTimeout(() => {
          gaveUp = true;
          port.giveUp?.();
          reject(openTimedOut(timeout));
        }, timeout);
      }
      port.post(init);
    });
    clearTimeout(openTimer);
    if (waiting.size === 0) port.unref?.();
  } catch (error) {
    clearTimeout(openTimer);
    // An open that timed out keeps the database until the questions the app is still
    // answering settle (a key store's `put` must not land after another open took over), and
    // in Node until the thread let go of its lock file; then it is ended.
    if (gaveUp && (port.closeBeforeEnd || asking.size > 0)) port.unref?.();
    else port.end();
    throw error;
  }
  let closed = false;
  return {
    request(request) {
      // Deleting may first wait `wait` for tabs that have just closed: that time is its own.
      const limit =
        timeout !== undefined && request.op === "deleteDatabase"
          ? Math.min(timeout + (request.wait ?? DEFAULT_LEADER_WAIT), MAX_DELAY)
          : timeout;
      return call({ kind: "request", id: nextId++, request }, limit);
    },
    listen(next) {
      listener = next;
    },
    giveUp() {
      port.giveUp?.();
    },
    async close() {
      if (closed) return;
      closed = true;
      try {
        // A Worker that ended has closed nothing more to close.
        if (!dead) await call({ kind: "close", id: nextId++ });
      } finally {
        port.end();
        // Requests the Worker never answered.
        failAll({ code: "databaseClosed", message: "the database is closed" });
      }
    },
  };
}

/**
 * Runs `message` (a delete or a change of a closed database's files) in the Worker behind `port`,
 * until it sends `done`; then ends the Worker. Log entries go to `log`.
 */
export async function runInWorker(
  port: WorkerPort,
  message: ToWorker,
  done: "deleted" | "changed",
  answer: Answerer,
  log: LogOptions | undefined,
): Promise<void> {
  try {
    await new Promise<void>((resolve, reject) => {
      port.listen(
        (reply) => {
          if (reply.kind === done) resolve();
          else if (reply.kind === "failed") reject(reply.error);
          else if (reply.kind === "ask")
            answerAsk(port, reply, (asked) => answer(asked, () => false));
          else if (reply.kind === "event" && reply.event.type === "log") {
            passLogEntry(log, reply.event);
          }
        },
        (text) => reject({ code: "storage", message: `the database's Worker failed: ${text}` }),
      );
      port.post(message);
    });
  } finally {
    port.end();
  }
}

/** Answers the Worker's question; a failure goes back to it, which tries the next way or fails. */
function answerAsk(
  port: WorkerPort,
  message: FromWorker & { kind: "ask" },
  answer: (message: FromWorker & { kind: "ask" }) => Promise<Uint8Array | undefined>,
): void {
  answer(message).then(
    (value) => port.post({ kind: "answer", id: message.id, value }),
    (error: unknown) => port.post({ kind: "answer", id: message.id, error: toErrorData(error) }),
  );
}
