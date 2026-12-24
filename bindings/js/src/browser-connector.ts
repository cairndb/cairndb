/**
 * How databases open in browsers: each database runs in a dedicated Worker (`worker.ts`),
 * stored in OPFS. The tabs of a site share a database: one tab's Worker holds it and the others
 * forward to it. With `thread: "main"`, a database in memory runs in the page itself instead.
 */

import { functionsAsUrls, loadFunctions, loadKeyGenerator } from "./app-functions.ts";
import { openTimedOut, withDeadline } from "./deadline.ts";
import {
  answerWay,
  type EncryptionBuild,
  type EncryptionParts,
  type WayRequest,
} from "./encryption-data.ts";
import { Engine, type MigrationFunction, type RuleFunction } from "./engine.ts";
import { InvalidValueError, StorageError } from "./errors.ts";
import { localConnection } from "./local-connection.ts";
import { logSettings } from "./log.ts";
import { toldWhenPageGoes } from "./page-leaving.ts";
import type {
  ChangeFilesOptions,
  Connection,
  ConnectOptions,
  Connector,
  DeleteOptions,
} from "./protocol.ts";
import {
  checkEncryptionBuild,
  importGlue,
  type WasmModule,
  wasmFileUrl,
  wasmGlueUrl,
} from "./wasm.ts";
import { type Answerer, connectWorker, runInWorker, type WorkerPort } from "./worker-client.ts";
import type { FromWorker, WorkerLocation } from "./worker-messages.ts";

/** Opens databases in a dedicated Worker per database, or in the page (`thread: "main"`). */
export const browserConnector: Connector = {
  async connect(options: ConnectOptions): Promise<Connection> {
    const { rules, migrations, keyGenerator, encryption, leaveWait, ...rest } = options;
    refuseFileStorage(rest.storage);
    if (options.thread === "main") return openInPage(options);
    // A relative URL is the page's, not the Worker's.
    const addresses = functionsAsUrls(
      { rules, migrations, keyGenerator },
      "In a Worker",
      location.href,
    );
    const port = workerPort(options.workerUrl, `cairndb:${String(options.name)}`);
    const connection = await connectWorker(
      // A database in memory is gone with its page.
      rest.storage === "memory" ? port : toldWhenPageGoes(port, leaveWait),
      {
        kind: "init",
        options: {
          ...rest,
          encryption: encryption?.data,
          ...addresses,
        },
      },
      answerer(encryption),
    );
    return options.sync ? flushedWhenHidden(connection) : connection;
  },

  async changeFiles({ location, change, from, to }: ChangeFilesOptions): Promise<void> {
    refuseFileStorage(location.storage);
    await runInWorker(
      workerPort(location.workerUrl, `cairndb:${String(location.name)}:change`),
      {
        kind: "changeFiles",
        options: { location: sendable(location), change, from: from?.data, to: to?.data },
      },
      "changed",
      (message, givenUp) => answerer(message.side === "from" ? from : to)(message, givenUp),
      location.log,
    );
  },

  async deleteDatabase(options: DeleteOptions): Promise<void> {
    refuseFileStorage(options.storage);
    // The Worker checks the name, even for a database in memory, which is gone once closed.
    await runInWorker(
      workerPort(options.workerUrl, `cairndb:${String(options.name)}:delete`),
      { kind: "delete", options: sendable(options) },
      "deleted",
      answerer(undefined),
      options.log,
    );
  },
};

/**
 * `connection`, whose sync sends the writes it still gathers as soon as the page is hidden: a
 * browser may stop a page in the background, or end it, without another word.
 */
export function flushedWhenHidden(connection: Connection): Connection {
  if (typeof document === "undefined") return connection;
  const changed = () => {
    if (document.visibilityState !== "hidden") return;
    // A database that does not sync yet refuses; there is nothing to send then.
    connection.request({ op: "sync", call: "flush", args: [] }).catch(() => {});
  };
  document.addEventListener("visibilitychange", changed);
  return {
    request: (request) => connection.request(request),
    listen: (listener) => connection.listen(listener),
    giveUp: () => connection.giveUp?.(),
    close() {
      document.removeEventListener("visibilitychange", changed);
      return connection.close();
    },
  };
}

/**
 * A new Worker of the package (or of the app's `workerUrl`). The package's own is made with
 * `new URL("./worker.js", import.meta.url)` written out, the form bundlers look for.
 */
function workerPort(workerUrl: string | undefined, name: string): WorkerPort {
  const module = workerUrl ?? "the package's worker.js";
  let worker: Worker;
  try {
    worker =
      workerUrl !== undefined
        ? new Worker(workerUrl, { type: "module", name })
        : new Worker(new URL("./worker.js", import.meta.url), { type: "module", name });
  } catch (error) {
    // Such as a module on another site, which a browser does not start as a Worker.
    throw new StorageError(
      "storage",
      `cannot start the database's Worker from ${module} (${(error as Error).message}): check \`workerUrl\`; it must be on the page's origin`,
    );
  }
  return {
    post: (message) => worker.postMessage(message),
    listen(message, failure) {
      worker.onmessage = (event: MessageEvent<FromWorker>) => message(event.data);
      // A module that cannot be loaded gives an event with no message.
      worker.onerror = (event) =>
        failure(
          event.message ||
            `cannot load the Worker module ${module}: check \`workerUrl\`, and that the whole dist folder is served there`,
        );
    },
    end: () => worker.terminate(),
    // Ending a Worker frees its locks and files.
    closeBeforeEnd: false,
  };
}

/** A location as the Worker takes it: the log callback stays in the page. */
function sendable(location: DeleteOptions): WorkerLocation {
  const { log, ...rest } = location;
  return {
    ...rest,
    log: logSettings(log),
  };
}

/** Answers the Worker's questions with the functions of `parts`. */
function answerer(parts: EncryptionParts | undefined): Answerer {
  return (message, givenUp) => answer(message, parts, givenUp);
}

/** The wasm builds loaded in the page, by their glue's address. They keep nothing in OPFS. */
const pageWasm = new Map<string, Promise<WasmModule>>();

/** Loads the default build in the page, or `build`, once each. */
function loadPageWasm(
  build: EncryptionBuild | undefined,
  wasmUrl: string | undefined,
): Promise<WasmModule> {
  const glue = build?.glue ?? wasmGlueUrl.href;
  let loading = pageWasm.get(glue);
  if (!loading) {
    loading = (async () => {
      const module = await importGlue(glue);
      const file = build ? build.wasm : (wasmUrl ?? wasmFileUrl);
      const exports = await module.default({ module_or_path: file });
      if (build) checkEncryptionBuild(exports, String(file));
      return module;
    })();
    pageWasm.set(glue, loading);
    // Tried again at the next open.
    loading.catch(() => pageWasm.delete(glue));
  }
  return loading;
}

/**
 * Opens a database in memory in the page itself (`thread: "main"`): no Worker, no other tab.
 * Rules and migration functions may be given as functions, as in Node.
 */
async function openInPage(options: ConnectOptions): Promise<Connection> {
  if (options.sync) {
    throw new InvalidValueError(
      "invalidValue",
      'a database that syncs runs in a Worker, which keeps its device keys: leave out `thread: "main"`',
    );
  }
  if (options.storage !== "memory") {
    throw new InvalidValueError(
      "invalidValue",
      'with `thread: "main"`, a database is kept in memory only: OPFS needs a Worker. Give `storage: "memory"`, or leave out `thread`',
    );
  }
  const open = async (): Promise<Connection> => {
    const module = await loadPageWasm(options.attachments?.build, options.wasmUrl);
    module.checkDatabaseName(options.name);
    // A module's relative address is the page's, as with a Worker.
    const relative = (given: unknown) =>
      typeof given === "string" ? new URL(given, location.href).href : given;
    const rules = await loadFunctions<RuleFunction>(relative(options.rules), "rules");
    const migrations = await loadFunctions<MigrationFunction>(
      relative(options.migrations),
      "migrations",
    );
    const keyGenerator = await loadKeyGenerator(relative(options.keyGenerator));
    return localConnection(
      (emit) =>
        new Engine(
          (config) => new module.Db(config),
          {
            name: options.name,
            test: options.test,
            development: options.development,
            rules,
            migrations,
            keyGenerator,
            functionsBuild: options.functionsBuild,
            batchWrites: options.batchWrites,
            statementCache: options.statementCache,
            durability: options.durability,
            checkpoint: options.checkpoint,
            cacheSize: options.cacheSize,
            pageSize: options.pageSize,
            log: options.log,
          },
          emit,
          () => {},
        ),
      { release() {} },
    );
  };
  const timeout = options.timeout;
  return withDeadline(
    open(),
    timeout,
    () => openTimedOut(timeout ?? 0),
    (late) => {
      late.close().catch(() => {});
    },
  );
}

/**
 * Answers the Worker's question with the app's functions, in this thread, where a passkey prompt
 * can show.
 * A challenge is answered only while the page is shown, unless the app's `answerWhenHidden`
 * says otherwise: a tab in the background waits until it is, so that no prompt comes from a tab
 * the person does not see.
 */
function answer(
  message: FromWorker & { kind: "ask" },
  parts: EncryptionParts | undefined,
  givenUp: () => boolean = () => false,
): Promise<Uint8Array | undefined> {
  if (!parts)
    return Promise.reject({ code: "invalidValue", message: "no encryption to answer with" });
  return whenShown(waitsForShown(parts, message.request)).then(() => {
    // The open timed out while the page was hidden: no prompt once it is shown.
    if (givenUp()) {
      return Promise.reject({ code: "databaseLocked", message: "the open timed out" });
    }
    return answerWay(parts, message.request);
  });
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
