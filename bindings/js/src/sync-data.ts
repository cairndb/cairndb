/**
 * Sync as `createDatabase` takes it: what the `sync` function of `cairndb/sync` makes. Apart
 * from that module, so that an app that does not import it never names the build that syncs.
 */

import { InvalidValueError } from "./errors.ts";
import type { SyncWire } from "./protocol.ts";

export const SYNC = Symbol.for("cairndb.sync");

export const ADMISSION_TOKEN = Symbol.for("cairndb.sync.admissionToken");

/**
 * Gets the relay's admission token for the new database `syncId` (32 hex digits) from the app's
 * server.
 */
export type AdmissionTokenSource = (syncId: string) => Uint8Array | Promise<Uint8Array>;

/** Sync for one database, made by the `sync` function of `cairndb/sync`. */
export interface Sync {
  readonly [SYNC]: SyncWire;
  /** Stays where the app runs: a function does not cross to a Worker. */
  readonly [ADMISSION_TOKEN]?: AdmissionTokenSource | undefined;
}

/**
 * The plain data of `value`, which must come from the `sync` function.
 *
 * @throws {InvalidValueError} for anything else, naming the import.
 */
export function syncParts(value: unknown): SyncWire {
  const wire =
    typeof value === "object" && value !== null ? (value as Partial<Sync>)[SYNC] : undefined;
  if (!wire) {
    throw new InvalidValueError(
      "invalidValue",
      '`sync` is made by the `sync` function: `import { sync } from "cairndb/sync"`, then give `sync({ relay })`',
    );
  }
  return wire;
}
