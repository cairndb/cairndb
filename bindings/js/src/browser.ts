/**
 * CairnDB in browsers: each database runs in a dedicated Worker, stored in OPFS (the origin
 * private file system). The tabs of a site share a database: one tab's Worker holds it and the
 * others forward to it.
 *
 * OPFS needs a secure context (https, or localhost). `storage: "memory"` keeps a database in
 * this tab's memory instead, gone when it is closed.
 */

import { browserConnector } from "./browser-connector.ts";
import type { Database } from "./database.ts";
import {
  type DatabaseOptions,
  type DeleteDatabaseOptions,
  openDatabase,
  removeDatabase,
} from "./open.ts";
import type { CollectionsInput, Shapes } from "./schema.ts";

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
): Promise<Database<Shapes<C>>> {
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
