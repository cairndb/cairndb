/**
 * `cairndb/testing` in browsers: databases with a clock the test sets, and an in-process sync that
 * connects databases directly, so tests can show merging without a network. Not for apps: test
 * databases use a random source that is not secure.
 *
 * ```ts
 * const a = await createTestDatabase({ device: "A", collections });
 * const b = await createTestDatabase({ device: "B", collections });
 * await a.collections.products.insert({ id: "tea", name: "Green tea" });
 * await sync(a, b);
 * ```
 */

import { browserConnector } from "./browser-connector.ts";
import type { Database } from "./database.ts";
import type { CollectionsInput, Shapes } from "./schema.ts";
import { openTestDatabase, type TestDatabaseOptions } from "./testing.ts";

/** A database whose clock the test sets; in memory unless `storage` says otherwise. */
export function createTestDatabase<const C extends CollectionsInput = Record<never, never>>(
  options: TestDatabaseOptions<C> = {},
): Promise<Database<Shapes<C>>> {
  return openTestDatabase(options, browserConnector);
}

export {
  type ApplyReport,
  applyEntries,
  checkDerivedTables,
  deviceId,
  entries,
  explain,
  type SyncReport,
  setTime,
  sync,
  type TestDatabaseOptions,
} from "./testing.ts";
