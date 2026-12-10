/** One collection of a database: its writes, its reads, and the types they take. */

import { type DatabaseInternals, internal } from "./internals.ts";
import type { ConflictsData, RecordData, WriteId, WriteOp } from "./protocol.ts";
import { CountQuery, FindOneQuery, FindQuery, type QueryInput } from "./queries.ts";
import { type DeleteConflict, type FieldConflict, makeRecord, type RecordOf } from "./record.ts";
import type { AnyShape, Shape } from "./schema.ts";
import type { BulkResult, WriteResult } from "./transaction.ts";

/**
 * What an upsert takes: a record with its key. A new record needs what an insert needs; for a
 * record that exists, the fields given change and the others keep their values.
 */
export type UpsertOf<S extends Shape> = S extends { upsert: infer U }
  ? U
  : S["insert"] | S["update"];

/** The field paths of a collection, for `resolve`: any string when TypeScript has no schema. */
export type FieldOf<S extends Shape> = S extends { field: infer F } ? F : string;

/** The paths of a collection's counters, for `add`. */
export type CounterOf<S extends Shape> = S extends { counter: infer F } ? F : string;

/** The paths of a collection's sets, for `setAdd` and `setRemove`. */
export type SetOf<S extends Shape> = S extends { set: infer P }
  ? P extends [infer F, unknown]
    ? F
    : never
  : string;

/** The items of set `F` as writes take them. */
export type SetItemOf<S extends Shape, F> = S extends { set: infer P }
  ? P extends [F, infer I]
    ? I
    : never
  : unknown;

/** One entry of a record's history (`spec/data-model.md` section 8). */
export interface HistoryEntry {
  write: { device: string; number: number };
  kind: "insert" | "update" | "delete" | "resolve" | "keep";
  author: string | undefined;
  device: string;
  time: number;
  changes: Record<string, { op: "set" | "add" | "setAdd" | "setRemove"; value: unknown }>;
}

/** One collection of a database: its writes and reads. */
export class Collection<S extends Shape = AnyShape> {
  /** The collection's name. */
  readonly name: string;
  readonly #database: DatabaseInternals;

  /** @internal The collection `name` of a database. */
  static [internal]<S extends Shape>(database: DatabaseInternals, name: string): Collection<S> {
    return new Collection(database, name);
  }

  // Private, so that the published types refuse `new Collection()`: use `db.collection(name)`.
  private constructor(database: DatabaseInternals, name: string) {
    this.#database = database;
    this.name = name;
  }

  /** @internal The database's internals, for the queries of this collection. */
  get [internal](): DatabaseInternals {
    return this.#database;
  }

  async #one(op: WriteOp): Promise<WriteResult> {
    const [result] = await this.#database.write([op]);
    return result;
  }

  /** Inserts a record and returns its key. A key left out is generated (a UUIDv7). */
  async insert(values: S["insert"]): Promise<string> {
    return (await this.#one({ op: "insert", collection: this.name, values })) as string;
  }

  /**
   * Inserts a record, or, if a record with its key exists, changes the fields it gives; the
   * fields it leaves out keep their values (`spec/data-model.md` section 11). Returns the key.
   *
   * @throws {InvalidValueError} if the record has no key, or gives a counter or a set for a
   * record that exists (they change only by additions).
   */
  async upsert(record: UpsertOf<S>): Promise<string> {
    return (await this.#one({ op: "upsert", collection: this.name, values: record })) as string;
  }

  /**
   * Inserts each record, in order, in one transaction. Each gets its own result: its key, or
   * the error that left it out (`exists`, `invalidValue`, `required`, …); the others are stored
   * together. Only a failure of the storage itself fails the whole call.
   */
  async bulkInsert(records: readonly S["insert"][]): Promise<BulkResult[]> {
    const op: WriteOp = { op: "bulkInsert", collection: this.name, records: [...records] };
    return (await this.#one(op)) as BulkResult[];
  }

  /** Upserts each record, as {@link Collection.bulkInsert} inserts them. */
  async bulkUpsert(records: readonly UpsertOf<S>[]): Promise<BulkResult[]> {
    const op: WriteOp = { op: "bulkUpsert", collection: this.name, records: [...records] };
    return (await this.#one(op)) as BulkResult[];
  }

  /** Deletes the record of each key, as {@link Collection.bulkInsert} inserts records. */
  async bulkDelete(keys: readonly string[]): Promise<BulkResult[]> {
    const op: WriteOp = { op: "bulkDelete", collection: this.name, keys: [...keys] };
    return (await this.#one(op)) as BulkResult[];
  }

  /**
   * Changes fields of a record: fields by name, nested objects as objects, or field paths such
   * as `"address.city"`. `null` unsets a field; a property set to `undefined` is left out.
   */
  async update(key: string, values: S["update"]): Promise<void> {
    await this.#one({ op: "update", collection: this.name, key, values });
  }

  /** Deletes a record. */
  async delete(key: string): Promise<void> {
    await this.#one({ op: "delete", collection: this.name, key });
  }

  /**
   * Adds to a counter: a whole number, or for a scaled counter a decimal string such as
   * `"-2.50"`. A negative amount subtracts.
   */
  async add(key: string, field: CounterOf<S>, amount: bigint | number | string): Promise<void> {
    await this.#one({ op: "add", collection: this.name, key, field, amount });
  }

  /** Adds a value to a set. */
  async setAdd<F extends SetOf<S>>(key: string, field: F, value: SetItemOf<S, F>): Promise<void> {
    await this.#one({ op: "setAdd", collection: this.name, key, field, value });
  }

  /** Removes a value from a set. */
  async setRemove<F extends SetOf<S>>(
    key: string,
    field: F,
    value: SetItemOf<S, F>,
  ): Promise<void> {
    await this.#one({ op: "setRemove", collection: this.name, key, field, value });
  }

  /** The record `key`, or `undefined`. */
  async get(key: string): Promise<RecordOf<S> | undefined> {
    const found = (await this.#database.request({ op: "get", collection: this.name, key })) as
      | RecordData
      | undefined;
    return found ? makeRecord(found, this) : undefined;
  }

  /** The records that match `query`, in order. */
  find(query?: QueryInput): FindQuery<S> {
    return FindQuery[internal](this, query);
  }

  /** The first record `find` would give. */
  findOne(query?: QueryInput): FindOneQuery<S> {
    return FindOneQuery[internal](this, query);
  }

  /** How many records match `query`. */
  count(query?: QueryInput): CountQuery {
    return CountQuery[internal](this as unknown as Collection<Shape>, query);
  }

  /** The open conflicts of record `key`; `undefined` if there is no such record. */
  async conflicts(
    key: string,
  ): Promise<{ fields: Record<string, FieldConflict>; delete?: DeleteConflict } | undefined> {
    return (await this.#database.request({ op: "conflicts", collection: this.name, key })) as
      | ConflictsData
      | undefined;
  }

  /** Resolves a field's conflict with `value`: one of the versions, or a new value. */
  async resolve(key: string, field: FieldOf<S>, value: unknown): Promise<void> {
    await this.#one({ op: "resolve", collection: this.name, key, field, value });
  }

  /** Resolves a record's delete conflict: keep the record, or delete it. */
  async resolveDelete(key: string, keep: boolean): Promise<void> {
    await this.#one({ op: "resolveDelete", collection: this.name, key, keep });
  }

  /**
   * Sets `field` of record `key` back to the value the write `write` gave it, taken from a
   * {@link HistoryEntry} (`spec/data-model.md` section 8.3). It is a new, ordinary update: it
   * does not undo later writes, and it can conflict with a concurrent one.
   *
   * @throws {NotFoundError} if record `key` does not exist, or `write` did not set `field` of
   * it. A write the history setting no longer shows can still be restored.
   * @throws {InvalidValueError} if `field` is a counter or a set, or `write` is not a write id.
   * @throws {RequiredError} if the old value leaves a required field empty.
   */
  async restore(key: string, field: FieldOf<S>, write: WriteId): Promise<void> {
    await this.#one({ op: "restore", collection: this.name, key, field, write });
  }

  /** The record's history, oldest first, as far as the collection's history setting keeps it. */
  async history(key: string): Promise<HistoryEntry[]> {
    return (await this.#database.request({
      op: "history",
      collection: this.name,
      key,
    })) as HistoryEntry[];
  }
}
