/**
 * Sync as `createDatabase` takes it: what the `sync` function of `cairndb/sync` makes. Apart
 * from that module, so that an app that does not import it never names the build that syncs.
 */

import { InvalidValueError } from "./errors.ts";
import type { SyncWire } from "./protocol.ts";

export const SYNC = Symbol.for("cairndb.sync");

/** Sync for one database, made by the `sync` function of `cairndb/sync`. */
export interface Sync {
  readonly [SYNC]: SyncWire;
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
