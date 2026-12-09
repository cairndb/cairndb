/**
 * CairnDB in browsers: each database runs in a dedicated Worker (`worker.ts`), stored in OPFS
 * (the origin private file system). The tabs of a site share a database: one tab's Worker holds
 * it and the others forward to it.
 *
 * OPFS needs a secure context (https, or localhost). `storage: "memory"` keeps a database in
 * this tab's memory instead, gone when it is closed.
 */

import { type DatabaseOptions, type DatabaseWith, openDatabase, setConnector } from "./database.ts";
import { type ErrorData, InvalidValueError } from "./errors.ts";
import type { Connection, ConnectOptions, Connector, EngineEvent } from "./protocol.ts";
import type { CollectionsInput, Shapes } from "./schema.ts";
import type { FromWorker, ToWorker } from "./worker.ts";

/** Opens databases in a dedicated Worker per database. */
export const browserConnector: Connector = {
  async connect(options: ConnectOptions): Promise<Connection> {
    const { rules, ...rest } = options;
    if (rules !== undefined && !(rules instanceof URL) && typeof rules !== "string") {
      throw new InvalidValueError(
        "invalidValue",
        "in browsers, rules are the URL of a module that exports them: functions cannot reach the database's Worker",
      );
    }
    if (rest.storage === "file") {
      throw new InvalidValueError(
        "invalidValue",
        'storage "file" is for Node: use "opfs" or "memory" in browsers',
      );
    }
    const worker = new Worker(new URL("./worker.js", import.meta.url), {
      type: "module",
      name: `cairndb:${options.name}`,
    });
    const send = (message: ToWorker) => worker.postMessage(message);
    const waiting = new Map<
      number,
      { resolve: (value: unknown) => void; reject: (error: ErrorData) => void }
    >();
    let nextId = 1;
    let listener: (event: EngineEvent) => void = () => {};
    let restart: (subscription: number) => void = () => {};
    let ready: { resolve: () => void; reject: (error: ErrorData) => void } | undefined;
    worker.onmessage = (event: MessageEvent<FromWorker>) => {
      const message = event.data;
      switch (message.kind) {
        case "ready":
          ready?.resolve();
          return;
        case "failed":
          ready?.reject(message.error);
          return;
        case "response": {
          const entry = waiting.get(message.id);
          if (!entry) return;
          waiting.delete(message.id);
          if (message.ok) entry.resolve(message.value);
          else entry.reject(message.error);
          return;
        }
        case "event":
          listener(message.event);
          return;
        case "restart":
          restart(message.subscription);
          return;
      }
    };
    worker.onerror = (event) => {
      const error = { code: "storage", message: `the database's Worker failed: ${event.message}` };
      ready?.reject(error);
      for (const entry of waiting.values()) entry.reject(error);
      waiting.clear();
    };
    const call = (message: ToWorker & { id: number }): Promise<unknown> =>
      new Promise((resolve, reject) => {
        waiting.set(message.id, { resolve, reject });
        send(message);
      });
    try {
      await new Promise<void>((resolve, reject) => {
        ready = { resolve, reject };
        send({
          kind: "init",
          options: {
            ...rest,
            // A relative URL is the page's, not the Worker's.
            rules: rules === undefined ? undefined : new URL(rules, location.href).href,
          },
        });
      });
    } catch (error) {
      worker.terminate();
      throw error;
    }
    let closed = false;
    return {
      request(request) {
        return call({ kind: "request", id: nextId++, request });
      },
      listen(next) {
        listener = next;
      },
      onRestart(next) {
        restart = next;
      },
      async close() {
        if (closed) return;
        closed = true;
        try {
          await call({ kind: "close", id: nextId++ });
        } finally {
          worker.terminate();
          // Requests the Worker never answered.
          const error = { code: "storage", message: "the database is closed" };
          for (const entry of waiting.values()) entry.reject(error);
          waiting.clear();
        }
      },
    };
  },
};

setConnector(browserConnector);

/**
 * Opens a database, creating it if it does not exist.
 *
 * ```ts
 * const db = await createDatabase({ name: "shop" });
 * const shop = await db.addCollections({ products: { schema: { primaryKey: "id", fields: { ... } } } });
 * ```
 */
export function createDatabase<const C extends CollectionsInput = Record<never, never>>(
  options: DatabaseOptions<C>,
): Promise<DatabaseWith<Shapes<C>>> {
  return openDatabase(options, browserConnector, "opfs");
}

export * from "./index.ts";
