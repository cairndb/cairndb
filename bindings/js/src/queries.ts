/** The three reads of a collection (`find`, `findOne`, `count`), run once or kept up to date. */

import type { Collection } from "./collection.ts";
import { InvalidQueryError } from "./errors.ts";
import { internal } from "./internals.ts";
import { toJson } from "./json.ts";
import type { ErrorListener, LiveQuery } from "./live.ts";
import type { ChangeData, RecordData } from "./protocol.ts";
import { makeRecord, type RecordOf } from "./record.ts";
import type { AnyShape, Shape } from "./schema.ts";

/** A query in the form of `spec/query.md`. */
export interface QueryInput {
  where?: Record<string, unknown>;
  hasConflicts?: boolean;
  sort?: Record<string, unknown>[];
  limit?: number;
  skip?: number;
  /**
   * A cursor from {@link Results.cursor}, or a position in the query form. `undefined` (the
   * cursor of an empty page) starts from the beginning.
   */
  after?: string | { values: unknown[]; key: string } | undefined;
  select?: string[];
}

/** The records `find` gives, in order, with the cursor of the last one. */
export type Results<S extends Shape = AnyShape> = RecordOf<S>[] & {
  /** An opaque position after the last record, for `after`; `undefined` if none was returned. */
  readonly cursor: string | undefined;
};

/** One change of a live `find` or `findOne` result (`spec/query.md` section 11). */
export type LiveChange<S extends Shape = AnyShape> =
  | { type: "added"; index: number; record: RecordOf<S> }
  | { type: "removed"; index: number; key: string }
  | { type: "moved"; key: string; from: number; to: number }
  | { type: "changed"; index: number; record: RecordOf<S> };

/** A `find` query: run it once with `exec`, or keep it up to date with `subscribe`. */
export class FindQuery<S extends Shape = AnyShape> {
  readonly #collection: Collection<S>;
  readonly #query: QueryInput | undefined;

  /** @internal A query of `collection`. */
  static [internal]<S extends Shape>(
    collection: Collection<S>,
    query: QueryInput | undefined,
  ): FindQuery<S> {
    return new FindQuery(collection, query);
  }

  // Private, so that the published types refuse `new FindQuery()`.
  private constructor(collection: Collection<S>, query: QueryInput | undefined) {
    this.#collection = collection;
    this.#query = query;
  }

  /** Runs the query once. */
  async exec(): Promise<Results<S>> {
    const [query, after] = queryParts(this.#query, false);
    const found = (await this.#collection[internal].request({
      op: "find",
      collection: this.#collection.name,
      query,
      after,
      options: this.#collection[internal].queryOptions(),
    })) as { records: RecordData[]; cursor: string | undefined };
    const records = found.records.map((r) => makeRecord(r, this.#collection)) as Results<S>;
    Object.defineProperty(records, "cursor", { value: found.cursor, enumerable: false });
    return records;
  }

  /**
   * Keeps the result up to date: `next` gets the whole result first, then again after each
   * committed transaction that changes it, with the changes since the previous result.
   */
  subscribe(
    next: (records: RecordOf<S>[], changes: LiveChange<S>[]) => void,
    error?: ErrorListener,
  ): LiveQuery {
    const [query] = queryParts(this.#query, true);
    const collection = this.#collection;
    return collection[internal].subscribe(
      collection as unknown as Collection<Shape>,
      "find",
      query,
      (event) => {
        next(
          (event.records ?? []).map((r) => makeRecord(r, collection)),
          event.changes.map((c) => toChange(c, collection)),
        );
      },
      error,
    );
  }
}

/** A `findOne` query. */
export class FindOneQuery<S extends Shape = AnyShape> {
  readonly #collection: Collection<S>;
  readonly #query: QueryInput | undefined;

  /** @internal A query of `collection`. */
  static [internal]<S extends Shape>(
    collection: Collection<S>,
    query: QueryInput | undefined,
  ): FindOneQuery<S> {
    return new FindOneQuery(collection, query);
  }

  // Private, so that the published types refuse `new FindOneQuery()`.
  private constructor(collection: Collection<S>, query: QueryInput | undefined) {
    this.#collection = collection;
    this.#query = query;
  }

  /** Runs the query once: the first record `find` would give, or `undefined`. */
  async exec(): Promise<RecordOf<S> | undefined> {
    const [query, after] = queryParts(this.#query, false);
    const found = (await this.#collection[internal].request({
      op: "findOne",
      collection: this.#collection.name,
      query,
      after,
      options: this.#collection[internal].queryOptions(),
    })) as RecordData | undefined;
    return found ? makeRecord(found, this.#collection) : undefined;
  }

  /** Keeps the result up to date, as {@link FindQuery.subscribe}. */
  subscribe(
    next: (record: RecordOf<S> | undefined, changes: LiveChange<S>[]) => void,
    error?: ErrorListener,
  ): LiveQuery {
    const [query] = queryParts(this.#query, true);
    const collection = this.#collection;
    return collection[internal].subscribe(
      collection as unknown as Collection<Shape>,
      "findOne",
      query,
      (event) => {
        const first = event.records?.[0];
        next(
          first ? makeRecord(first, collection) : undefined,
          event.changes.map((c) => toChange(c, collection)),
        );
      },
      error,
    );
  }
}

/** A `count` query. */
export class CountQuery {
  readonly #collection: Collection<Shape>;
  readonly #query: QueryInput | undefined;

  /** @internal A query of `collection`. */
  static [internal](collection: Collection<Shape>, query: QueryInput | undefined): CountQuery {
    return new CountQuery(collection, query);
  }

  // Private, so that the published types refuse `new CountQuery()`.
  private constructor(collection: Collection<Shape>, query: QueryInput | undefined) {
    this.#collection = collection;
    this.#query = query;
  }

  /** Runs the query once. */
  async exec(): Promise<number> {
    const [query] = queryParts(this.#query, true);
    return (await this.#collection[internal].request({
      op: "count",
      collection: this.#collection.name,
      query,
      options: this.#collection[internal].queryOptions(),
    })) as number;
  }

  /** Keeps the count up to date. */
  subscribe(next: (count: number) => void, error?: ErrorListener): LiveQuery {
    const [query] = queryParts(this.#query, true);
    return this.#collection[internal].subscribe(
      this.#collection,
      "count",
      query,
      (event) => next(event.count ?? 0),
      error,
    );
  }
}

/** A query's JSON text, and its cursor apart when it is one this package gave. */
function queryParts(
  query: QueryInput | undefined,
  forCount: boolean,
): [string, string | undefined] {
  let after: unknown;
  let rest: Omit<QueryInput, "after">;
  try {
    ({ after, ...rest } = query ?? {});
  } catch {
    throw new InvalidQueryError(
      "invalidQuery",
      "a value that throws when it is read, such as a Proxy: give plain values",
    );
  }
  if (typeof after === "string") {
    if (forCount) {
      // The cursor is JSON text whose numbers may not fit a JavaScript number: splice it in.
      const body = toJson(rest);
      return [`{"after":${after}${body === "{}" ? "}" : `,${body.slice(1)}`}`, undefined];
    }
    return [toJson(rest), after];
  }
  return [toJson(after === undefined ? rest : { ...rest, after }), undefined];
}

function toChange<S extends Shape>(change: ChangeData, collection: Collection<S>): LiveChange<S> {
  switch (change.type) {
    case "added":
    case "changed":
      return { ...change, record: makeRecord(change.record, collection) };
    default:
      return change;
  }
}
