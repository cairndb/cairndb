/**
 * The worker thread of a database opened in Node with `thread: "worker"`: it opens the database
 * as the app's thread would (`openHere` of `node-connector.ts`) and serves the app's requests,
 * with the messages of `worker-messages.ts`. The questions of `encryption` (a challenge, a key
 * store) are asked of the app's thread, which holds the app's functions.
 */

import { parentPort } from "node:worker_threads";
import type { WayRequest } from "./encryption-data.ts";
import { type ErrorData, toErrorData } from "./errors.ts";
import { openHere } from "./node-connector.ts";
import type { Connection } from "./protocol.ts";
import type { FromWorker, ToWorker } from "./worker-messages.ts";

const port = parentPort;
if (!port) throw new Error("cairndb's node-worker module runs only in a worker thread");

let connection: Connection | undefined;
/** Set once the app was told the open failed: the open stops at its next step. */
let givenUp = false;
/** This thread's copy of the app's `deviceKeysKey`, wiped when the database closes. */
let keyWrap: Uint8Array | undefined;

/** The app thread's answers this thread waits for, by number. */
const answersWaited = new Map<
  number,
  { resolve: (value: Uint8Array | undefined) => void; reject: (error: ErrorData) => void }
>();
let nextQuestion = 1;

function post(message: FromWorker): void {
  port?.postMessage(message);
}

/** Asks the app's thread, which holds the app's functions, about a way to unlock. */
function ask(request: WayRequest): Promise<Uint8Array | undefined> {
  const id = nextQuestion++;
  return new Promise((resolve, reject) => {
    answersWaited.set(id, { resolve, reject });
    post({ kind: "ask", id, side: "open", request });
  });
}

async function init(options: (ToWorker & { kind: "init" })["options"]): Promise<void> {
  const { encryption, ...rest } = options;
  keyWrap = options.sync?.keyWrap;
  const opened = await openHere(
    { ...rest, encryption: encryption ? { data: encryption, functions: new Map() } : undefined },
    {
      locked: (lock) => post({ kind: "locked", path: lock.path, token: lock.token }),
      answer: ask,
      givenUp: () => givenUp,
    },
  );
  connection = opened.connection;
  connection.listen((event) => post({ kind: "event", event }));
  post({ kind: "ready" });
}

port.on("message", (message: ToWorker) => {
  switch (message.kind) {
    case "init":
      init(message.options).catch((error: unknown) => {
        keyWrap?.fill(0);
        keyWrap = undefined;
        post({ kind: "failed", error: toErrorData(error) });
      });
      return;
    case "request": {
      const { id } = message;
      if (!connection) {
        post({ kind: "response", id, ok: false, error: notOpen() });
        return;
      }
      connection.request(message.request).then(
        (value) => post({ kind: "response", id, ok: true, value }),
        (error: unknown) => post({ kind: "response", id, ok: false, error: toErrorData(error) }),
      );
      return;
    }
    case "close": {
      const { id } = message;
      const closing = connection?.close() ?? Promise.resolve();
      connection = undefined;
      closing
        .finally(() => {
          keyWrap?.fill(0);
          keyWrap = undefined;
        })
        .then(
          () => post({ kind: "response", id, ok: true, value: undefined }),
          (error: unknown) => post({ kind: "response", id, ok: false, error: toErrorData(error) }),
        );
      return;
    }
    case "giveUp":
      givenUp = true;
      return;
    case "answer": {
      const waiting = answersWaited.get(message.id);
      answersWaited.delete(message.id);
      if ("error" in message) waiting?.reject(message.error);
      else waiting?.resolve(message.value);
      return;
    }
    case "delete":
    case "changeFiles":
      // Done in the app's thread: they hold up nothing for long.
      return;
  }
});

function notOpen(): ErrorData {
  return { code: "databaseClosed", message: "the database is closed" };
}
