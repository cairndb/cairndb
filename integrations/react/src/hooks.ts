/**
 * The provider and hooks. {@link createHooks} makes a set typed by one database; the package
 * also exports a set made with no types, for apps that do not need them.
 */
// biome-ignore-all lint/correctness/noComponentHookFactories: `createHooks` runs once per database type, at module level, so each hook keeps one identity.

import type {
  AnyShape,
  Collection,
  Database,
  DeleteConflict,
  FieldConflict,
  LiveChange,
  QueryInput,
  RecordOf,
  Shape,
} from "cairndb";
import {
  type Context,
  createContext,
  createElement,
  type ReactNode,
  use,
  useContext,
  useSyncExternalStore,
} from "react";
import {
  derivedStart,
  type ErrorResult,
  failed,
  KEEP_UNUSED_MS,
  type LiveCache,
  type LiveResult,
  LOADING,
  liveCache,
  MAX_WAIT_MS,
  MIN_KEEP_UNUSED_MS,
  queryKey,
  type ReadyResult,
  type Retry,
  ready,
  type Start,
  sameValue,
} from "./live.ts";

/** The record shapes of a database type, by collection name. */
export type ShapesOf<DB> = DB extends Database<infer S> ? S : Record<string, AnyShape>;

/** The collection names of a database type. */
export type CollectionName<DB> = keyof ShapesOf<DB> & string;

/** A record of collection `N`, as the hooks give it. */
export type CollectionRecord<DB, N extends CollectionName<DB>> = ShapesOf<DB>[N] extends Shape
  ? RecordOf<ShapesOf<DB>[N]>
  : RecordOf;

/**
 * Options every live hook takes. `enabled: false` cannot go with `suspense: true`: the types
 * refuse it, and at run time the hook throws.
 */
export type LiveOptions = RetryOption &
  (
    | {
        /**
         * Suspend while the first result is loading, and throw an error to the nearest error
         * boundary, instead of returning `loading` or `error`. On the server, where there is no
         * database, the hook throws, so React shows the Suspense fallback there and renders
         * the component in the browser.
         */
        suspense?: boolean;
        /** `false` starts no live query, and the hook gives `loading`. Default `true`. */
        enabled?: true;
      }
    | {
        suspense?: false;
        /**
         * `false` starts no live query: the hook gives `loading`. For a query that needs
         * something the component does not have yet.
         */
        enabled: boolean;
      }
  );

/** The `retry` option of the live hooks. */
export interface RetryOption {
  /**
   * Start a failed live query again, up to `times` more times (0 to 1000), `delay`
   * milliseconds (default 1000) after each failure. The hook shows what it showed until a
   * retry gives a result, or until no retry is left: then it gives the error. A result counts
   * the retries from zero again. Components that ask for the same query share it, and the
   * first one's `retry` applies. Out of range, the hook throws `RangeError`.
   */
  retry?: { times: number; delay?: number };
}

/** {@link LiveOptions} with Suspense on. */
export type SuspenseOptions = RetryOption & { suspense: true; enabled?: true };

/** Options of {@link createHooks}. */
export interface HooksOptions {
  /**
   * How long, in milliseconds, a live query no component subscribes to is kept: one started
   * while rendering for a render React then dropped, or for Suspense (kept until its first
   * result, then this long). Default 10 000; at least 1000.
   */
  keepUnused?: number;
}

/** A record's open conflicts, with the means to resolve them. */
export interface RecordConflicts {
  /** Whether the record has an open field or delete conflict. */
  readonly inConflict: boolean;
  /** The open field conflicts, by field path (empty when there are none). */
  readonly fields: Readonly<Record<string, FieldConflict>>;
  /** The open delete conflict, if any. */
  readonly delete: DeleteConflict | undefined;
  /** Resolves a field's conflict with `value`: one of the versions, or a new value. */
  resolve(field: string, value: unknown): Promise<void>;
  /** Resolves the delete conflict: keep the record, or delete it. */
  resolveDelete(keep: boolean): Promise<void>;
}

/** Props of the provider. */
export interface ProviderProps<DB> {
  /**
   * The database, or the promise `createDatabase` returns. Leave it out where there is no
   * database, such as on the server: the hooks then stay `loading`. (`useRecord` and
   * `useConflicts` given `undefined` as the key give `ready` with `undefined` instead, unless
   * they use Suspense.)
   */
  database: DB | PromiseLike<DB> | undefined;
  children?: ReactNode;
}

/** The provider and hooks for one database type. */
export interface Hooks<DB> {
  /** Makes a database available to the hooks below it. */
  CairnDBProvider(props: ProviderProps<DB>): ReactNode;
  /** The database, or `undefined` while it opens and on the server. For writes. */
  useDatabase(): DB | undefined;
  /**
   * The records of a live `find` query (`spec/query.md`), kept up to date. A record that did
   * not change keeps its object from the result before, so `memo` components skip it.
   */
  useQuery<N extends CollectionName<DB>>(
    collection: N,
    query: QueryInput | undefined,
    options: SuspenseOptions,
  ): ReadyResult<CollectionRecord<DB, N>[]>;
  useQuery<N extends CollectionName<DB>>(
    collection: N,
    query?: QueryInput,
    options?: LiveOptions,
  ): LiveResult<CollectionRecord<DB, N>[]>;
  /** One record by its key, kept up to date; `undefined` if there is no such record or key. */
  useRecord<N extends CollectionName<DB>>(
    collection: N,
    key: string | undefined,
    options: SuspenseOptions,
  ): ReadyResult<CollectionRecord<DB, N> | undefined>;
  useRecord<N extends CollectionName<DB>>(
    collection: N,
    key: string | undefined,
    options?: LiveOptions,
  ): LiveResult<CollectionRecord<DB, N> | undefined>;
  /** How many records match a query, kept up to date. */
  useCount<N extends CollectionName<DB>>(
    collection: N,
    query: QueryInput | undefined,
    options: SuspenseOptions,
  ): ReadyResult<number>;
  useCount<N extends CollectionName<DB>>(
    collection: N,
    query?: QueryInput,
    options?: LiveOptions,
  ): LiveResult<number>;
  /**
   * A record's open conflicts, kept up to date; `undefined` if there is no such record or key.
   * Changes to the record that leave its conflicts as they were do not re-render.
   */
  useConflicts<N extends CollectionName<DB>>(
    collection: N,
    key: string | undefined,
    options: SuspenseOptions,
  ): ReadyResult<RecordConflicts | undefined>;
  useConflicts<N extends CollectionName<DB>>(
    collection: N,
    key: string | undefined,
    options?: LiveOptions,
  ): LiveResult<RecordConflicts | undefined>;
}

type AnyDatabase = Database<Record<string, Shape>>;
type AnyRecord = RecordOf<Shape>;

/** Where the provider's database is. */
type DatabaseState =
  | { status: "none" }
  | { status: "opening"; promise: Promise<AnyDatabase> }
  | { status: "open"; database: AnyDatabase; promise: Promise<AnyDatabase> }
  | { status: "failed"; result: ErrorResult };

const NONE: DatabaseState = { status: "none" };
const READY_NONE = ready(undefined);

/**
 * A promise that is already fulfilled, marked so that React's `use` reads its value at once
 * instead of suspending (React reads `status` and `value` on the promises it is given).
 */
function fulfilled<T>(value: T): Promise<T> {
  return Object.assign(Promise.resolve(value), { status: "fulfilled", value });
}

const DONE = fulfilled(undefined);

/** What is known of each promise a provider was given, and how to hear when it settles. */
interface Tracked {
  state: DatabaseState;
  subscribe: (listener: () => void) => () => void;
  getState: () => DatabaseState;
}

const promises = new WeakMap<object, Tracked>();

function isPromiseLike(value: unknown): value is PromiseLike<AnyDatabase> {
  return (
    typeof value === "object" &&
    value !== null &&
    typeof (value as { then?: unknown }).then === "function"
  );
}

function tracked(promise: PromiseLike<AnyDatabase>): Tracked {
  let entry = promises.get(promise);
  if (!entry) {
    // A promise of this realm for `use`, whatever kind of promise the app gave.
    const own = promise instanceof Promise ? promise : Promise.resolve(promise);
    const listeners = new Set<() => void>();
    const created: Tracked = {
      state: { status: "opening", promise: own },
      subscribe: (listener) => {
        listeners.add(listener);
        return () => listeners.delete(listener);
      },
      getState: () => created.state,
    };
    own.then(
      (database) => {
        Object.assign(own, { status: "fulfilled", value: database });
        created.state = { status: "open", database, promise: own };
        for (const listener of listeners) listener();
      },
      (error: unknown) => {
        created.state = { status: "failed", result: failed(error) };
        for (const listener of listeners) listener();
      },
    );
    promises.set(promise, created);
    entry = created;
  }
  return entry;
}

const noSubscribe = (): (() => void) => () => {};
const getNone = (): DatabaseState => NONE;

function useDatabaseState(database: unknown): DatabaseState {
  const entry = isPromiseLike(database) ? tracked(database) : undefined;
  const open = entry || !database ? undefined : openState(database as AnyDatabase);
  // The server has no database, so hydration starts from none as well, and then moves on.
  return useSyncExternalStore(
    entry ? entry.subscribe : noSubscribe,
    entry ? entry.getState : open ? () => open : getNone,
    getNone,
  );
}

const openStates = new WeakMap<AnyDatabase, DatabaseState>();

function openState(database: AnyDatabase): DatabaseState {
  let state = openStates.get(database);
  if (!state) {
    state = { status: "open", database, promise: fulfilled(database) };
    openStates.set(database, state);
  }
  return state;
}

/** A live query a hook asks for: its key among the database's live queries, and how to run it. */
interface LiveSpec<T> {
  key: string;
  start: (database: AnyDatabase) => Start<T>;
  equal?: (a: T, b: T) => boolean;
}

/** The most retries a hook may ask for. */
const MAX_RETRIES = 1_000;

/** The retry a hook asked for, checked; `undefined` for none. */
function retryOf(options: LiveOptions | undefined): Retry | undefined {
  const retry = options?.retry;
  if (retry === undefined) return undefined;
  const delay = retry.delay ?? 1_000;
  if (!Number.isInteger(retry.times) || retry.times < 0 || retry.times > MAX_RETRIES) {
    throw new RangeError(
      `retry.times must be a whole number from 0 to ${MAX_RETRIES}: got ${retry.times}`,
    );
  }
  if (!(delay >= 0 && delay <= MAX_WAIT_MS)) {
    throw new RangeError(`retry.delay must be 0 to ${MAX_WAIT_MS} milliseconds: got ${delay}`);
  }
  return retry.times === 0 ? undefined : { times: retry.times, delay };
}

function useLive<T>(
  context: Context<DatabaseState>,
  cache: LiveCache,
  live: LiveSpec<T> | undefined,
  options: LiveOptions | undefined,
): LiveResult<T> | LiveResult<undefined> {
  const state = useContext(context);
  const suspense = options?.suspense === true;
  const enabled = options?.enabled !== false;
  if (suspense && !enabled) {
    throw new Error("enabled: false cannot be used with suspense: true");
  }
  const retry = retryOf(options);
  const spec = enabled ? live : undefined;
  let database = state.status === "open" ? state.database : undefined;
  if (suspense) {
    if (state.status === "none") {
      throw new Error(
        "no CairnDB database here (a CairnDBProvider without a database, as on the server): " +
          "the Suspense boundary renders in the browser instead",
      );
    }
    if (state.status === "failed") throw state.result.error;
    // React wants the same `use` calls, with the same promises, in every render of a component
    // that suspended: so these are made even when nothing is loading. The provider may not have
    // rendered again yet when its promise settles, so the promise gives the database.
    database = use(state.promise);
  }
  const entry =
    database && spec
      ? cache(database, spec.key, spec.start(database), { equal: spec.equal, retry })
      : undefined;
  // No key gives `undefined` at once; a hook that is not enabled gives `loading`.
  const none: LiveResult<undefined> = !enabled
    ? LOADING
    : live === undefined
      ? READY_NONE
      : LOADING;
  const idle: LiveResult<undefined> = state.status === "failed" && enabled ? state.result : none;
  const result = useSyncExternalStore<LiveResult<T> | LiveResult<undefined>>(
    entry ? entry.subscribe : noSubscribe,
    entry ? entry.getSnapshot : () => idle,
    () => none,
  );
  if (!suspense) return result;
  use(entry ? entry.firstResult() : DONE);
  // Read through `useSyncExternalStore`, so one render never shows two results; the store has
  // the result by now unless `use` found the promise settled before this render read it.
  const settled = result.status === "loading" && entry ? entry.getSnapshot() : result;
  if (settled.status === "error") {
    // About a second after the first render that threw this, if no component subscribes, the
    // query is stopped, so the next component to mount starts it again.
    entry?.errorThrown();
    throw settled.error;
  }
  return settled;
}

/** The records of a live `find`, keeping the objects of records that did not change. */
function findStart(name: string, query: QueryInput | undefined) {
  return (database: AnyDatabase): Start<AnyRecord[]> =>
    (next, fail) => {
      let previous: AnyRecord[] | undefined;
      return database
        .collection(name)
        .find(query)
        .subscribe((records, changes) => {
          const kept = keepUnchanged(previous, records, changes);
          previous = kept;
          next(kept);
        }, fail);
    };
}

/**
 * The new result with the objects of the old one where a record did not change, built as
 * `spec/query.md` section 11 applies changes. Falls back to the new records if they disagree.
 */
export function keepUnchanged<T>(
  previous: T[] | undefined,
  records: T[],
  changes: readonly LiveChange<Shape>[],
): T[] {
  if (!previous) return records;
  const gone = new Set<number>();
  const coming: { index: number; value: T }[] = [];
  for (const change of changes) {
    if (change.type === "removed") gone.add(change.index);
    else if (change.type === "moved") {
      gone.add(change.from);
      coming.push({ index: change.to, value: previous[change.from] as T });
    } else if (change.type === "added") {
      coming.push({ index: change.index, value: records[change.index] as T });
    }
  }
  const result = previous.filter((_, index) => !gone.has(index));
  coming.sort((a, b) => a.index - b.index);
  for (const { index, value } of coming) result.splice(index, 0, value);
  for (const change of changes) {
    if (change.type === "changed") result[change.index] = records[change.index] as T;
  }
  if (result.length !== records.length || result.some((r) => r === undefined)) return records;
  return result;
}

function primaryKey(database: AnyDatabase, name: string): string {
  const collection = database.schemas.at(-1)?.collections[name];
  if (!collection) {
    // `collection` throws the package's own error for a missing collection.
    database.collection(name);
  }
  return collection?.primaryKey ?? "id";
}

/** The cache key of the live query of record `key`. */
function recordKey(name: string, key: string): string {
  return `record\u0000${name}\u0000${key}`;
}

function recordStart(name: string, key: string) {
  return (database: AnyDatabase): Start<AnyRecord | undefined> =>
    (next, fail) =>
      database
        .collection(name)
        .findOne({ where: { [primaryKey(database, name)]: key } })
        .subscribe((record) => next(record), fail);
}

function conflictsOf(collection: Collection<Shape>, key: string, record: AnyRecord | undefined) {
  if (!record) return undefined;
  const conflicts: RecordConflicts = {
    inConflict: record.inConflict,
    fields: record.conflicts,
    delete: record.deleteConflict,
    resolve: (field, value) => collection.resolve(key, field, value),
    resolveDelete: (keep) => collection.resolveDelete(key, keep),
  };
  return conflicts;
}

function sameConflicts(a: RecordConflicts | undefined, b: RecordConflicts | undefined): boolean {
  if (a === undefined || b === undefined) return a === b;
  return (
    a.inConflict === b.inConflict && sameValue(a.fields, b.fields) && sameValue(a.delete, b.delete)
  );
}

/**
 * Makes a provider and hooks typed by a database type: collection names are checked and records
 * have the schema's fields. Each call makes its own React context, so an app with several
 * databases makes one set for each.
 *
 * ```ts
 * const open = () => createDatabase({ name: "notes", collections });
 * export const { CairnDBProvider, useQuery, useRecord } =
 *   createHooks<Awaited<ReturnType<typeof open>>>();
 * ```
 *
 * Each set keeps its own live queries, so `keepUnused` applies to the queries of its hooks.
 */
export function createHooks<DB = Database<Record<string, AnyShape>>>(
  options: HooksOptions = {},
): Hooks<DB> {
  const keepUnused = options.keepUnused ?? KEEP_UNUSED_MS;
  if (!(keepUnused >= MIN_KEEP_UNUSED_MS && keepUnused <= MAX_WAIT_MS)) {
    throw new RangeError(
      `keepUnused must be ${MIN_KEEP_UNUSED_MS} to ${MAX_WAIT_MS} milliseconds: got ${keepUnused}`,
    );
  }
  const cache = liveCache(keepUnused);
  const context = createContext<DatabaseState>(NONE);
  context.displayName = "CairnDB";

  function CairnDBProvider({ database, children }: ProviderProps<DB>): ReactNode {
    const state = useDatabaseState(database);
    return createElement(context.Provider, { value: state }, children);
  }

  function useDatabase(): DB | undefined {
    const state = useContext(context);
    return state.status === "open" ? (state.database as DB) : undefined;
  }

  function useQuery(collection: string, query?: QueryInput, options?: LiveOptions) {
    return useLive<AnyRecord[]>(
      context,
      cache,
      {
        key: `find\u0000${collection}\u0000${queryKey(query)}`,
        start: findStart(collection, query),
      },
      options,
    );
  }

  function useRecord(collection: string, key: string | undefined, options?: LiveOptions) {
    const spec: LiveSpec<AnyRecord | undefined> | undefined =
      key === undefined
        ? undefined
        : { key: recordKey(collection, key), start: recordStart(collection, key) };
    return useLive(context, cache, spec, options);
  }

  function useCount(collection: string, query?: QueryInput, options?: LiveOptions) {
    return useLive<number>(
      context,
      cache,
      {
        key: `count\u0000${collection}\u0000${queryKey(query)}`,
        start: (database) => (next, fail) =>
          database.collection(collection).count(query).subscribe(next, fail),
      },
      options,
    );
  }

  function useConflicts(collection: string, key: string | undefined, options?: LiveOptions) {
    const retry = retryOf(options);
    const spec: LiveSpec<RecordConflicts | undefined> | undefined =
      key === undefined
        ? undefined
        : {
            key: `conflicts\u0000${collection}\u0000${key}`,
            // Made from the record's live query, which `useRecord` on the same key shares.
            start: (database) => (next, fail) => {
              const target = database.collection(collection);
              // The record's query gets the same retry, as if `useRecord` had asked for it.
              const record = () =>
                cache(
                  database,
                  recordKey(collection, key),
                  recordStart(collection, key)(database),
                  {
                    retry,
                  },
                );
              return derivedStart(record, (found) => conflictsOf(target, key, found))(next, fail);
            },
            equal: sameConflicts,
          };
    return useLive(context, cache, spec, options);
  }

  return {
    CairnDBProvider,
    useDatabase,
    useQuery,
    useRecord,
    useCount,
    useConflicts,
  } as unknown as Hooks<DB>;
}
