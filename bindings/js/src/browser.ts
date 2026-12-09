/**
 * CairnDB in browsers: each database runs in a dedicated Worker (`worker.ts`), stored in OPFS
 * (the origin private file system). The tabs of a site share a database: one tab's Worker holds
 * it and the others forward to it.
 *
 * OPFS needs a secure context (https, or localhost). `storage: "memory"` keeps a database in
 * this tab's memory instead, gone when it is closed.
 */

import {
  type DatabaseOptions,
  type DatabaseWith,
  type DeleteDatabaseOptions,
  openDatabase,
  removeDatabase,
  setConnector,
} from "./database.ts";
import { type ErrorData, InvalidValueError } from "./errors.ts";
import type {
  Connection,
  ConnectOptions,
  Connector,
  DeleteOptions,
  EngineEvent,
} from "./protocol.ts";
import type { CollectionsInput, Shapes } from "./schema.ts";
import type { FromWorker, ToWorker } from "./worker.ts";

/** Opens databases in a dedicated Worker per database. */
export const browserConnector: Connector = {
  async connect(options: ConnectOptions): Promise<Connection> {
    const { rules, migrations, ...rest } = options;
    for (const [name, given] of [
      ["rules", rules],
      ["migrations", migrations],
    ] as const) {
      if (given !== undefined && !(given instanceof URL) && typeof given !== "string") {
        throw new InvalidValueError(
          "invalidValue",
          `in browsers, \`${name}\` is the URL of a module that exports them: functions cannot reach the database's Worker`,
        );
      }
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
        case "deleted":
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
            rules: rules === undefined ? undefined : new URL(rules as string, location.href).href,
            migrations:
              migrations === undefined
                ? undefined
                : new URL(migrations as string, location.href).href,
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

  async deleteDatabase(options: DeleteOptions): Promise<void> {
    if (options.storage === "file") {
      throw new InvalidValueError(
        "invalidValue",
        'storage "file" is for Node: use "opfs" or "memory" in browsers',
      );
    }
    // A database in memory is gone once it is closed.
    if (options.storage === "memory") return;
    const worker = new Worker(new URL("./worker.js", import.meta.url), {
      type: "module",
      name: `cairndb:${options.name}:delete`,
    });
    try {
      await new Promise<void>((resolve, reject) => {
        worker.onmessage = (event: MessageEvent<FromWorker>) => {
          if (event.data.kind === "deleted") resolve();
          else if (event.data.kind === "failed") reject(event.data.error);
        };
        worker.onerror = (event) =>
          reject({ code: "storage", message: `the database's Worker failed: ${event.message}` });
        worker.postMessage({ kind: "delete", options } satisfies ToWorker);
      });
    } finally {
      worker.terminate();
    }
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

/**
 * Deletes a database that no tab has open: its storage in OPFS and its write-number record
 * (`spec/data-model.md` section 2). To delete an open database, use its `deleteDatabase` method.
 *
 * @throws {DatabaseLockedError} if a tab has the database open.
 */
export function deleteDatabase(options: DeleteDatabaseOptions): Promise<void> {
  return removeDatabase(options, browserConnector, "opfs");
}

export * from "./index.ts";
