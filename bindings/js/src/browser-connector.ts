/**
 * How databases open in browsers: each database runs in a dedicated Worker (`worker.ts`),
 * stored in OPFS. The tabs of a site share a database: one tab's Worker holds it and the others
 * forward to it.
 */

import { type ErrorData, InvalidValueError } from "./errors.ts";
import type {
  Connection,
  ConnectOptions,
  Connector,
  DeleteOptions,
  EngineEvent,
} from "./protocol.ts";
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
    refuseFileStorage(rest.storage);
    const worker = new Worker(new URL("./worker.js", import.meta.url), {
      type: "module",
      name: `cairndb:${String(options.name)}`,
    });
    const send = (message: ToWorker) => worker.postMessage(message);
    const waiting = new Map<
      number,
      { resolve: (value: unknown) => void; reject: (error: ErrorData) => void }
    >();
    let nextId = 1;
    let listener: (event: EngineEvent) => void = () => {};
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
        try {
          send(message);
        } catch (error) {
          // Not a value the Worker can be sent, such as a Proxy or a function.
          waiting.delete(message.id);
          reject({
            code: "invalidValue",
            message: `a value that cannot be sent to the database's Worker (${(error as Error).message}): give plain values`,
          });
        }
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
      async close() {
        if (closed) return;
        closed = true;
        try {
          await call({ kind: "close", id: nextId++ });
        } finally {
          worker.terminate();
          // Requests the Worker never answered.
          const error = { code: "databaseClosed", message: "the database is closed" };
          for (const entry of waiting.values()) entry.reject(error);
          waiting.clear();
        }
      },
    };
  },

  async deleteDatabase(options: DeleteOptions): Promise<void> {
    refuseFileStorage(options.storage);
    // The Worker checks the name, even for a database in memory, which is gone once closed.
    const worker = new Worker(new URL("./worker.js", import.meta.url), {
      type: "module",
      name: `cairndb:${String(options.name)}:delete`,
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

/** @throws {InvalidValueError} for `storage: "file"`, which only Node has. */
function refuseFileStorage(storage: string | undefined): void {
  if (storage === "file") {
    throw new InvalidValueError(
      "invalidValue",
      'storage "file" is for Node: use "opfs" or "memory" in browsers',
    );
  }
}
