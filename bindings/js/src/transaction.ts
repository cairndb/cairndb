/**
 * Transactions: the writes a transaction's body lists, collection by collection, and the
 * results it gives once it commits.
 */

import {
  type AttachmentVersion,
  choiceOf,
  handleOf,
  handlesOf,
  type PreparedAttachment,
} from "./attachments.ts";
import type {
  CounterOf,
  FieldOf,
  InsertOptions,
  SetItemOf,
  SetOf,
  UpsertOf,
} from "./collection.ts";
import { type CairnDBError, InvalidValueError, toError } from "./errors.ts";
import type { BulkItemData, WriteId, WriteOp } from "./protocol.ts";
import type { AnyShape, Shape } from "./schema.ts";

/** What one item of a bulk write gives: its key, or the error that left it out. */
export type BulkResult = { ok: true; key: string } | { ok: false; error: CairnDBError };

/** What one write of a transaction gives: an insert's or upsert's key, a bulk write's results. */
export type WriteResult = string | undefined | BulkResult[];

/** Type only: what a {@link TransactionWrite} gives once its transaction commits. */
declare const writeResult: unique symbol;

/**
 * A write listed in a transaction, which gives `R` once the transaction commits. Return a list
 * of them from the transaction's body to get just their results, typed (see
 * {@link Database.transaction}).
 */
export class TransactionWrite<R = WriteResult> {
  declare readonly [writeResult]?: R;
  readonly #ops: readonly WriteOp[];
  readonly #index: number;

  /** @internal */
  constructor(ops: readonly WriteOp[], index: number) {
    this.#ops = ops;
    this.#index = index;
  }

  /** @internal The place of `write` in `ops`, or -1 if it is not a write of theirs. */
  static indexIn(write: unknown, ops: readonly WriteOp[]): number {
    return write instanceof TransactionWrite && write.#ops === ops ? write.#index : -1;
  }
}

/** The results of a list of {@link TransactionWrite}s, in the same order. */
export type TransactionResults<W extends readonly TransactionWrite<unknown>[]> = {
  -readonly [I in keyof W]: W[I] extends TransactionWrite<infer R> ? R : never;
};

/**
 * The writes of a transaction on one collection. Each is stored when the transaction commits,
 * and each returns a {@link TransactionWrite} for its result.
 */
export interface TransactionCollection<S extends Shape = AnyShape> {
  insert(values: S["insert"], options?: InsertOptions): TransactionWrite<string>;
  upsert(record: UpsertOf<S>): TransactionWrite<string>;
  bulkInsert(records: readonly S["insert"][]): TransactionWrite<BulkResult[]>;
  bulkUpsert(records: readonly UpsertOf<S>[]): TransactionWrite<BulkResult[]>;
  bulkDelete(keys: readonly string[]): TransactionWrite<BulkResult[]>;
  update(key: string, values: S["update"]): TransactionWrite<undefined>;
  delete(key: string): TransactionWrite<undefined>;
  add(
    key: string,
    field: CounterOf<S>,
    amount: bigint | number | string,
  ): TransactionWrite<undefined>;
  setAdd<F extends SetOf<S>>(
    key: string,
    field: F,
    value: SetItemOf<S, F>,
  ): TransactionWrite<undefined>;
  setRemove<F extends SetOf<S>>(
    key: string,
    field: F,
    value: SetItemOf<S, F>,
  ): TransactionWrite<undefined>;
  resolve(key: string, field: FieldOf<S>, value: unknown): TransactionWrite<undefined>;
  resolveDelete(key: string, keep: boolean): TransactionWrite<undefined>;
  restore(key: string, field: FieldOf<S>, write: WriteId): TransactionWrite<undefined>;
  /** Puts an attachment made by the collection's `prepareAttachment`; gives its id. */
  putAttachment(
    key: string,
    id: string | undefined,
    attachment: PreparedAttachment,
  ): TransactionWrite<string>;
  removeAttachment(key: string, id: string): TransactionWrite<undefined>;
  resolveAttachment(
    key: string,
    id: string,
    choice: AttachmentVersion | PreparedAttachment | null,
  ): TransactionWrite<undefined>;
}

/** The collections of a transaction, by name. */
export type Transaction<Shapes extends Record<string, Shape>> = {
  readonly [K in Exclude<keyof Shapes, "collection">]: TransactionCollection<Shapes[K]>;
} & {
  /** A collection by name, for names TypeScript does not know. */
  collection(name: string): TransactionCollection;
};

/**
 * Runs `body` on a transaction over the collections `names`, then stores the writes it listed
 * with `write`. See {@link Database.transaction} for what it resolves with.
 */
export async function runTransaction(
  names: Iterable<string>,
  body: (tx: Transaction<Record<string, Shape>>) => unknown,
  write: (ops: WriteOp[]) => Promise<WriteResult[]>,
): Promise<unknown> {
  const ops: WriteOp[] = [];
  const tx = { collection: (name: string) => transactionCollection(name, ops) };
  for (const name of names) {
    if (name !== "collection") {
      Object.defineProperty(tx, name, {
        value: transactionCollection(name, ops),
        enumerable: true,
      });
    }
  }
  const returned: unknown = body(tx as unknown as Transaction<Record<string, Shape>>);
  if (returned instanceof Promise) {
    throw new InvalidValueError(
      "invalidValue",
      "a transaction's body must be synchronous: list the writes, then await the transaction",
    );
  }
  // A list that holds no write (`items.map(...)` with a block body) is ignored, as before.
  if (!Array.isArray(returned) || !returned.some((w) => w instanceof TransactionWrite)) {
    return write(ops);
  }
  const chosen = returned.map((w: unknown) => TransactionWrite.indexIn(w, ops));
  if (chosen.includes(-1)) {
    throw new InvalidValueError(
      "invalidValue",
      "a transaction's body returns a list of writes it listed, and nothing else in that list",
    );
  }
  const results = await write(ops);
  return chosen.map((index) => results[index]);
}

/** The results of a write request as the API gives them. */
export function writeResults(results: (string | null | BulkItemData[])[]): WriteResult[] {
  return results.map((r) => (Array.isArray(r) ? r.map(bulkResult) : (r ?? undefined)));
}

/** A bulk item's result as the API gives it. */
function bulkResult(item: BulkItemData): BulkResult {
  return "key" in item ? { ok: true, key: item.key } : { ok: false, error: toError(item.error) };
}

function transactionCollection(name: string, ops: WriteOp[]): TransactionCollection {
  /** Lists `op` and returns its {@link TransactionWrite}. */
  // biome-ignore lint/suspicious/noExplicitAny: each method gives its own result type.
  const list = (op: WriteOp): TransactionWrite<any> => new TransactionWrite(ops, ops.push(op) - 1);
  return {
    insert: (values, options = {}) => {
      const attachments = handlesOf(options.attachments);
      const op: WriteOp = { op: "insert", collection: name, values };
      return list(attachments ? { ...op, attachments } : op);
    },
    upsert: (values) => list({ op: "upsert", collection: name, values }),
    bulkInsert: (records) => list({ op: "bulkInsert", collection: name, records: [...records] }),
    bulkUpsert: (records) => list({ op: "bulkUpsert", collection: name, records: [...records] }),
    bulkDelete: (keys) => list({ op: "bulkDelete", collection: name, keys: [...keys] }),
    update: (key, values) => list({ op: "update", collection: name, key, values }),
    delete: (key) => list({ op: "delete", collection: name, key }),
    add: (key, field, amount) => list({ op: "add", collection: name, key, field, amount }),
    setAdd: (key, field, value) => list({ op: "setAdd", collection: name, key, field, value }),
    setRemove: (key, field, value) =>
      list({ op: "setRemove", collection: name, key, field, value }),
    resolve: (key, field, value) => list({ op: "resolve", collection: name, key, field, value }),
    resolveDelete: (key, keep) => list({ op: "resolveDelete", collection: name, key, keep }),
    restore: (key, field, write) => list({ op: "restore", collection: name, key, field, write }),
    putAttachment: (key, id, attachment) =>
      list({ op: "putAttachment", collection: name, key, id, attachment: handleOf(attachment) }),
    removeAttachment: (key, id) => list({ op: "removeAttachment", collection: name, key, id }),
    resolveAttachment: (key, id, choice) =>
      list({ op: "resolveAttachment", collection: name, key, id, ...choiceOf(choice) }),
  };
}
