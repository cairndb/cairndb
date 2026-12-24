/**
 * The messages between the app's thread and a Worker that hosts a database's engine: the
 * browser's dedicated Worker (`worker.ts`) and Node's worker thread (`node-worker.ts`). The app's
 * side of them is `worker-client.ts`. Every value in them survives structured cloning.
 */

import type { EncryptionData, WayRequest } from "./encryption-data.ts";
import type { ErrorData } from "./errors.ts";
import type {
  ChangeFilesOptions,
  ConnectOptions,
  DeleteOptions,
  EngineEvent,
  LogLevel,
  Request,
} from "./protocol.ts";

/** Log settings as they cross to a Worker: the app's callback stays in the app's thread. */
export interface LogSettings {
  level: LogLevel;
  recordData: boolean;
}

/** A database's location as it crosses to a Worker. */
export type WorkerLocation = Omit<DeleteOptions, "log"> & { log?: LogSettings | undefined };

/** What the app's thread sends the Worker. */
export type ToWorker =
  | {
      kind: "init";
      options: Omit<ConnectOptions, "rules" | "migrations" | "keyGenerator" | "encryption"> & {
        rules?: string | undefined;
        migrations?: string | undefined;
        keyGenerator?: string | undefined;
        encryption?: EncryptionData | undefined;
      };
    }
  | { kind: "request"; id: number; request: Request }
  | { kind: "close"; id: number }
  /** Browsers: the page goes away for good (`page-leaving.ts`): let the database go at once. */
  | { kind: "pageGone" }
  /** Node: the app was told the open failed (its `timeout` passed): stop at the next step. */
  | { kind: "giveUp" }
  | { kind: "delete"; options: WorkerLocation }
  | {
      kind: "changeFiles";
      options: Omit<ChangeFilesOptions, "location" | "from" | "to"> & {
        location: WorkerLocation;
        from?: EncryptionData | undefined;
        to?: EncryptionData | undefined;
      };
    }
  /** The app's answer to question `id` (`ask`): a challenge's answer, or a key. */
  | { kind: "answer"; id: number; value: Uint8Array | undefined }
  | { kind: "answer"; id: number; error: ErrorData };

/** What the Worker sends the app's thread. */
export type FromWorker =
  | { kind: "ready" }
  /**
   * Node: the worker thread took the database's lock file, which the app's thread removes if
   * the process exits, or the thread is ended, while it still holds it.
   */
  | { kind: "locked"; path: string; token: string }
  /** Browsers: whether this Worker holds the database and other tabs use it. */
  | { kind: "shared"; shared: boolean }
  | { kind: "deleted" }
  | { kind: "changed" }
  | { kind: "failed"; error: ErrorData }
  /**
   * A question for the app's functions of a way to unlock (a challenge, a key store), for the
   * database this Worker opens (`open`), or for the database a copy reads (`from`) or makes
   * (`to`).
   */
  | { kind: "ask"; id: number; side: "open" | "from" | "to"; request: WayRequest }
  | { kind: "response"; id: number; ok: true; value: unknown }
  | { kind: "response"; id: number; ok: false; error: ErrorData }
  /** An engine event; for a delete or a copy, its log entries. */
  | { kind: "event"; event: EngineEvent };
