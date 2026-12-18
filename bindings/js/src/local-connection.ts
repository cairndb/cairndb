/**
 * A database whose engine runs in the app's own thread: in Node (`thread: "main"`, the default)
 * and in a browser page (`thread: "main"`). Each request runs in a later microtask, and the
 * engine's events reach the app once the request that made them is done; events of sync, made
 * between requests, in a later microtask.
 */

import type { Engine } from "./engine.ts";
import { isErrorData } from "./errors.ts";
import type { Connection, EngineEvent, Request } from "./protocol.ts";

/** What a connection in this thread does besides running requests. */
export interface LocalHooks {
  /** Runs after `request` succeeded, as part of it (Node removes a deleted database's record). */
  afterRequest?(request: Request): void;
  /** Frees what the database held once it is closed: a lock, an unlocked key file. */
  release(): void;
}

/**
 * The connection to the engine `open` makes; `open` gets the function the engine gives its
 * events to.
 */
export function localConnection(
  open: (emit: (session: string, event: EngineEvent) => void) => Engine,
  hooks: LocalHooks,
): Connection {
  let listener: (event: EngineEvent) => void = () => {};
  const pending: EngineEvent[] = [];
  /** Whether a request runs: its events reach the app when it is done. */
  let running = false;
  let flushing = false;
  const flush = () => {
    flushing = false;
    for (const event of pending.splice(0)) listener(event);
  };
  const engine = open((_session, event) => {
    pending.push(event);
    // An event of sync, made between requests, reaches the app in a later microtask.
    if (!running && !flushing) {
      flushing = true;
      queueMicrotask(flush);
    }
  });
  let closed = false;
  return {
    request(request) {
      // A later microtask: a listener that writes never re-enters the engine.
      return new Promise((resolvePromise, reject) => {
        queueMicrotask(() => {
          let result: unknown;
          let failure: unknown;
          let failed = false;
          running = true;
          try {
            if (closed) throw { code: "databaseClosed", message: "the database is closed" };
            result = engine.handle("local", request);
            hooks.afterRequest?.(request);
          } catch (error) {
            failed = true;
            failure = error;
          } finally {
            running = false;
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
      // A later microtask, as requests: a key generator or a rule that closes the database
      // closes it once the request that called it is done.
      await Promise.resolve();
      // Released only once the wasm database is gone: while it lives, it holds the files. The
      // core's own error comes after it was dropped; any other (the wasm database still in use)
      // leaves it holding them.
      try {
        engine.close();
      } catch (error) {
        if (isErrorData(error)) hooks.release();
        throw error;
      }
      hooks.release();
    },
  };
}
