/**
 * How databases open in browsers: each database runs in a dedicated Worker (`worker.ts`),
 * stored in OPFS. The tabs of a site share a database: one tab's Worker holds it and the others
 * forward to it.
 */

import { answerWay, type EncryptionParts, type WayRequest } from "./encryption-data.ts";
import { type ErrorData, InvalidValueError, toErrorData } from "./errors.ts";
import type {
  ChangeFilesOptions,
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
    const { rules, migrations, encryption, ...rest } = options;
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
        case "changed":
          return;
        case "ask":
          answer(worker, message, encryption);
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
            encryption: encryption?.data,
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

  async changeFiles({ location, change, from, to }: ChangeFilesOptions): Promise<void> {
    refuseFileStorage(location.storage);
    const worker = new Worker(new URL("./worker.js", import.meta.url), {
      type: "module",
      name: `cairndb:${String(location.name)}:change`,
    });
    try {
      await new Promise<void>((resolve, reject) => {
        worker.onmessage = (event: MessageEvent<FromWorker>) => {
          const message = event.data;
          if (message.kind === "changed") resolve();
          else if (message.kind === "failed") reject(message.error);
          else if (message.kind === "ask") {
            answer(worker, message, message.side === "from" ? from : to);
          }
        };
        worker.onerror = (event) =>
          reject({ code: "storage", message: `the database's Worker failed: ${event.message}` });
        worker.postMessage({
          kind: "changeFiles",
          options: { location, change, from: from?.data, to: to?.data },
        } satisfies ToWorker);
      });
    } finally {
      worker.terminate();
    }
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

/**
 * Answers the Worker's question with the app's functions, in this thread, where a passkey prompt
 * can show; a failure goes back to the Worker, which goes on to the next way or fails with it.
 * A challenge is answered only while the page is shown, unless the app's `answerWhenHidden`
 * says otherwise: a tab in the background waits until it is, so that no prompt comes from a tab
 * the person does not see.
 */
function answer(
  worker: Worker,
  message: FromWorker & { kind: "ask" },
  parts: EncryptionParts | undefined,
): void {
  const answered = parts
    ? whenShown(waitsForShown(parts, message.request)).then(() => answerWay(parts, message.request))
    : Promise.reject({ code: "invalidValue", message: "no encryption to answer with" });
  answered.then(
    (value) => worker.postMessage({ kind: "answer", id: message.id, value } satisfies ToWorker),
    (error: unknown) =>
      worker.postMessage({
        kind: "answer",
        id: message.id,
        error: toErrorData(error),
      } satisfies ToWorker),
  );
}

/** Whether `request` is a challenge that is answered only while the page is shown. */
function waitsForShown(parts: EncryptionParts, request: WayRequest): boolean {
  const given = parts.functions.get(request.way);
  return "challenge" in request && !(given && "answer" in given && given.answerWhenHidden);
}

/** Settles at once, or, if `wait` and the page is in the background, once it is shown. */
function whenShown(wait: boolean): Promise<void> {
  if (!wait || typeof document === "undefined" || document.visibilityState !== "hidden") {
    return Promise.resolve();
  }
  return new Promise((resolve) => {
    const shown = () => {
      if (document.visibilityState === "hidden") return;
      document.removeEventListener("visibilitychange", shown);
      resolve();
    };
    document.addEventListener("visibilitychange", shown);
  });
}

/** @throws {InvalidValueError} for `storage: "file"`, which only Node has. */
function refuseFileStorage(storage: string | undefined): void {
  if (storage === "file") {
    throw new InvalidValueError(
      "invalidValue",
      'storage "file" is for Node: use "opfs" or "memory" in browsers',
    );
  }
}
