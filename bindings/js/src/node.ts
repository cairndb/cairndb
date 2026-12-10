/**
 * CairnDB in Node: databases in files, or in memory, in the app's own process.
 *
 * One process opens a database file at a time: a second opening, in this process or another, is
 * refused with `databaseLocked`. Each database's write-number record is kept in a per-user
 * folder (`deviceFolder`), away from the database file.
 */

import type { Database } from "./database.ts";
import { nodeConnector } from "./node-connector.ts";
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
 * const db = await createDatabase({ name: "shop", path: "shop.cairndb" });
 * const shop = await db.addCollections({ products: { schema: { primaryKey: "id", fields: { ... } } } });
 * ```
 *
 * Without `path`, the database is in memory and gone when it is closed.
 */
export function createDatabase<const C extends CollectionsInput = Record<never, never>>(
  options: DatabaseOptions<C>,
): Promise<Database<Shapes<C>>> {
  return openDatabase(options, nodeConnector, "memory");
}

/**
 * Deletes a database that is not open: its file, SQLite's files beside it, and its write-number
 * record (`spec/data-model.md` section 2). It does not open it as a database, so a database that
 * fails to open can still be deleted. A path with nothing at it is nothing to delete; files
 * SQLite left beside it are removed. To delete an open database, use its `deleteDatabase` method.
 *
 * ```ts
 * await deleteDatabase({ name: "shop", path: "shop.cairndb" });
 * ```
 *
 * @throws {DatabaseLockedError} if the database is open, in this process or another.
 * @throws {InvalidValueError} if the file is not a CairnDB database; it is left as it is.
 * @throws {StorageError} if something at the path cannot be opened, such as a file this user may
 *   not read and write, or a folder; it is left as it is.
 */
export function deleteDatabase(options: DeleteDatabaseOptions): Promise<void> {
  return removeDatabase(options, nodeConnector, "memory");
}

export * from "./index.ts";
