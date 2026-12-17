/**
 * The live queries behind the hooks, shared by every component that asks for the same query of
 * the same database. A query starts when its first component subscribes and stops shortly after
 * its last one leaves, so React's double effects in Strict Mode do not restart it.
 */

import type { LiveQuery } from "cairndb";

/** What a hook gives: the result once it is ready, or the error that ended the live query. */
export type LiveResult<T> = LoadingResult | ReadyResult<T> | ErrorResult;

/**
 * No result yet: the database is opening, the first result has not come, or there is no database
 * (as on the server).
 */
export interface LoadingResult {
  readonly status: "loading";
  readonly data: undefined;
  readonly error: undefined;
}

/** The current result. */
export interface ReadyResult<T> {
  readonly status: "ready";
  readonly data: T;
  readonly error: undefined;
}

/** The live query failed and ended, or the database could not be opened. */
export interface ErrorResult {
  readonly status: "error";
  readonly data: undefined;
  readonly error: Error;
}

export const LOADING: LoadingResult = Object.freeze({
  status: "loading",
  data: undefined,
  error: undefined,
});

export function ready<T>(data: T): ReadyResult<T> {
  return Object.freeze({ status: "ready", data, error: undefined });
}

export function failed(error: unknown): ErrorResult {
  return Object.freeze({
    status: "error",
    data: undefined,
    error: error instanceof Error ? error : new Error(String(error)),
  });
}

/** Starts a live query: `next` gets each result, `fail` the error that ends it. */
export type Start<T> = (next: (value: T) => void, fail: (error: unknown) => void) => LiveQuery;

/**
 * How long, by default, a live query no component subscribes to is kept: one made while
 * rendering for a render React then abandoned, or one started for Suspense. A query still
 * waiting for its first result is kept until that result comes, then this long, so a suspended
 * component never waits for a query that was stopped. `createHooks({ keepUnused })` sets it.
 */
export const KEEP_UNUSED_MS = 10_000;

/**
 * The shortest `keepUnused`. A suspended component renders again some tasks after its first
 * result comes; a query stopped before then would be started again for that render, and the
 * component would suspend again, over and over.
 */
export const MIN_KEEP_UNUSED_MS = 1_000;

/** The longest wait `setTimeout` keeps: a longer one fires at once. */
export const MAX_WAIT_MS = 2_147_483_647;

/**
 * How long a failed live query is kept, when no component subscribes to it, after a render with
 * `suspense: true` first threw its error to an error boundary. React renders again after an
 * error, and that render must get the same error, not start the query again; a component that
 * mounts later (an error boundary's "Try again") starts it again. The window cannot be much
 * shorter: React's render after an error comes once the render that threw is done, which with
 * time slicing can be several tasks later, and a query stopped before then would start, fail and
 * be thrown again, over and over. No React API tells the cache when the boundary has shown the
 * error, so the window is a time.
 */
export const ERROR_KEPT_MS = 1_000;

/** Starting a failed live query again: up to `times` times, `delay` milliseconds after it fails. */
export interface Retry {
  times: number;
  delay: number;
}

/** How a live query of the cache compares results and starts again after it fails. */
export interface EntryOptions<T> {
  /** Whether a new result equals the one before; the result then stays as it was. */
  equal?: ((a: T, b: T) => boolean) | undefined;
  retry?: Retry | undefined;
}

/** One live query and the components that use it. */
export class LiveEntry<T> {
  #snapshot: LiveResult<T> = LOADING;
  readonly #listeners = new Set<() => void>();
  readonly #start: Start<T>;
  readonly #equal: ((a: T, b: T) => boolean) | undefined;
  readonly #retry: Retry | undefined;
  readonly #keepUnused: number;
  readonly #removeFromCache: () => void;
  #liveQuery: LiveQuery | undefined;
  #firstResult: Promise<void> | undefined;
  #settleFirst: (() => void) | undefined;
  #timer: ReturnType<typeof setTimeout> | undefined;
  /** Set while the query waits to start again after it failed. */
  #retryTimer: ReturnType<typeof setTimeout> | undefined;
  /** How many more times the query starts again after it fails, before it shows the error. */
  #retriesLeft: number;
  /** Release once the first result or an error is there. */
  #releaseWhenSettled = false;
  /** Stopped and taken out of the cache: never started again. */
  #released = false;
  /** A render threw the error, and the release {@link ERROR_KEPT_MS} later is set. */
  #errorReleaseSet = false;

  constructor(
    start: Start<T>,
    options: EntryOptions<T>,
    keepUnused: number,
    removeFromCache: () => void,
  ) {
    this.#start = start;
    this.#equal = options.equal;
    this.#retry = options.retry;
    this.#retriesLeft = options.retry?.times ?? 0;
    this.#keepUnused = keepUnused;
    this.#removeFromCache = removeFromCache;
  }

  readonly getSnapshot = (): LiveResult<T> => this.#snapshot;

  readonly subscribe = (listener: () => void): (() => void) => {
    if (this.#released) {
      // A component read this query while rendering, and it was released before the component
      // subscribed. Its snapshot is new since then, so React renders the component again, and
      // that render finds the query the cache has now. That one may still be loading, so the
      // component shows `loading` (or its Suspense fallback) again: a rare race, and better
      // than running the query twice.
      listener();
      return () => {};
    }
    if (this.#listeners.size === 0 && this.#snapshot.status === "error") {
      // A failed live query has ended; the first component to use it again starts it again. A
      // component without Suspense subscribes, so it restarts the query here. One with Suspense
      // never subscribes after an error (it throws), so the query is released instead
      // (`errorThrown`) and the cache makes a new one.
      this.#snapshot = LOADING;
      this.#firstResult = undefined;
      this.#settleFirst = undefined;
      this.#retriesLeft = this.#retry?.times ?? 0;
    }
    this.#listeners.add(listener);
    this.#cancelRelease();
    this.#run();
    return () => {
      this.#listeners.delete(listener);
      if (this.#listeners.size === 0) this.#scheduleRelease(0);
    };
  };

  /**
   * Starts the live query during rendering, for Suspense. Resolves once the first result or an
   * error is there, or the query is stopped; the same promise every time, as React's `use`
   * needs.
   */
  firstResult(): Promise<void> {
    this.#run();
    if (this.#listeners.size === 0 && this.#timer === undefined && !this.#releaseWhenSettled) {
      this.#scheduleRelease(this.#keepUnused);
    }
    return this.#firstResult ?? Promise.resolve();
  }

  /**
   * A render threw this query's error to an error boundary. Unless a component subscribes, the
   * query is released {@link ERROR_KEPT_MS} after the first such render, so the next component
   * to mount starts it again. Later throws do not put the release off, so retries come through.
   */
  errorThrown(): void {
    if (this.#listeners.size > 0 || this.#errorReleaseSet) return;
    this.#scheduleRelease(ERROR_KEPT_MS);
    this.#errorReleaseSet = true;
  }

  /** Stops the query unless a component subscribes within the cache's `keepUnused`. */
  releaseIfUnclaimed(): void {
    if (this.#listeners.size === 0) this.#scheduleRelease(this.#keepUnused);
  }

  #run(): void {
    if (
      this.#released ||
      this.#liveQuery ||
      this.#retryTimer !== undefined ||
      this.#snapshot.status === "error"
    ) {
      return;
    }
    if (!this.#firstResult) {
      let resolve: () => void = () => {};
      const promise = new Promise<void>((r) => {
        resolve = r;
      });
      this.#settleFirst = () => {
        // Marked as React marks the promises `use` is given, so that it reads them at once.
        Object.assign(promise, { status: "fulfilled", value: undefined });
        resolve();
      };
      this.#firstResult = promise;
    }
    // Whether this start has ended with an error, perhaps before it returned.
    let ended = false;
    const next = (value: T): void => {
      this.#retriesLeft = this.#retry?.times ?? 0;
      this.#settled();
      const before = this.#snapshot;
      if (
        before.status === "ready" &&
        (before.data === value || this.#equal?.(before.data, value))
      ) {
        return;
      }
      this.#snapshot = ready(value);
      this.#emit();
    };
    const fail = (error: unknown): void => {
      ended = true;
      this.#liveQuery = undefined;
      if (this.#retry && this.#retriesLeft > 0) {
        // Started again after the delay; until then the hook shows what it showed. The error
        // shows only once no retry is left, so a Suspense boundary never holds an error that a
        // retry then replaces.
        this.#retriesLeft--;
        this.#retryTimer = setTimeout(() => {
          this.#retryTimer = undefined;
          this.#run();
        }, this.#retry.delay);
        if (this.#releaseWhenSettled) {
          // Nobody subscribes: retries go on for `keepUnused` at most.
          this.#releaseWhenSettled = false;
          this.#scheduleRelease(this.#keepUnused);
        }
        return;
      }
      this.#snapshot = failed(error);
      this.#settled();
      this.#emit();
    };
    try {
      const liveQuery = this.#start(next, fail);
      // A start may fail before it returns (a derived query whose source has failed): then
      // nothing runs, and a retry or the next component starts it again.
      if (ended) liveQuery.unsubscribe();
      else this.#liveQuery = liveQuery;
    } catch (error) {
      fail(error);
    }
    if (this.#snapshot.status !== "loading") this.#settleFirst?.();
  }

  #settled(): void {
    this.#settleFirst?.();
    if (this.#releaseWhenSettled) {
      this.#releaseWhenSettled = false;
      this.releaseIfUnclaimed();
    }
  }

  #emit(): void {
    for (const listener of this.#listeners) listener();
  }

  #scheduleRelease(ms: number): void {
    this.#cancelRelease();
    this.#timer = setTimeout(() => {
      this.#timer = undefined;
      if (this.#listeners.size > 0) return;
      if (this.#retryTimer !== undefined && this.#snapshot.status === "loading") {
        // A suspended component may be waiting for a retry's result: wait `keepUnused` for it,
        // then stop. That settles its promise, so it renders again and starts the query anew.
        if (ms < this.#keepUnused) this.#scheduleRelease(this.#keepUnused);
        else this.#releaseNow();
        return;
      }
      if (this.#liveQuery && this.#snapshot.status === "loading") {
        // A suspended component may be waiting for the first result: wait for it too.
        this.#releaseWhenSettled = true;
        return;
      }
      this.#releaseNow();
    }, ms);
  }

  #releaseNow(): void {
    this.#released = true;
    clearTimeout(this.#retryTimer);
    this.#retryTimer = undefined;
    this.#liveQuery?.unsubscribe();
    this.#liveQuery = undefined;
    this.#settleFirst?.();
    // A new object, unlike any a component rendered: one that subscribes after this sees a change.
    this.#snapshot = Object.freeze({ status: "loading", data: undefined, error: undefined });
    this.#removeFromCache();
  }

  #cancelRelease(): void {
    if (this.#timer !== undefined) clearTimeout(this.#timer);
    this.#timer = undefined;
    this.#releaseWhenSettled = false;
    this.#errorReleaseSet = false;
  }
}

/**
 * Starts a live query made from another one's results, `map` of each: it uses the live query
 * `source` gives (looked up at each start, as the cache may have made it anew) as a component
 * would, so the two share one. It ends with that query's error.
 */
export function derivedStart<S, T>(source: () => LiveEntry<S>, map: (value: S) => T): Start<T> {
  return (next, fail) => {
    const entry = source();
    let ended = false;
    let leave: (() => void) | undefined;
    const end = (): void => {
      ended = true;
      leave?.();
      leave = undefined;
    };
    const update = (): void => {
      if (ended) return;
      const snapshot = entry.getSnapshot();
      if (snapshot.status === "ready") next(map(snapshot.data));
      else if (snapshot.status === "error") {
        end();
        fail(snapshot.error);
      }
    };
    const unsubscribe = entry.subscribe(update);
    if (ended) unsubscribe();
    else leave = unsubscribe;
    // A result the query had before: subscribing gives no update for it.
    update();
    return { unsubscribe: end };
  };
}

/** Gives the live query `key` of `database`, made with `start` if it is not running yet. */
export type LiveCache = <T>(
  database: object,
  key: string,
  start: Start<T>,
  options?: EntryOptions<T>,
) => LiveEntry<T>;

/**
 * A cache of live queries, by database and key, that keeps a query no component subscribes to
 * `keepUnused` milliseconds. A query's options are those it was made with: the first component
 * to ask for it sets them.
 */
export function liveCache(keepUnused = KEEP_UNUSED_MS): LiveCache {
  const entries = new WeakMap<object, Map<string, LiveEntry<unknown>>>();
  return <T>(database: object, key: string, start: Start<T>, options: EntryOptions<T> = {}) => {
    let map = entries.get(database);
    if (!map) {
      map = new Map();
      entries.set(database, map);
    }
    const found = map.get(key);
    if (found) return found as LiveEntry<T>;
    const created: LiveEntry<T> = new LiveEntry(start, options, keepUnused, () => {
      if (map.get(key) === created) map.delete(key);
    });
    map.set(key, created as LiveEntry<unknown>);
    // Made while rendering: if React abandons the render, no component ever subscribes.
    created.releaseIfUnclaimed();
    return created;
  };
}

/**
 * A query as text, to tell queries apart: two queries with the same text are the same query.
 * Keeps the values JSON cannot tell apart or cannot write: `bigint`, bytes, dates, `NaN` and the
 * infinities. Their tags start with a NUL character, which no field name or operator has; an
 * object key of the app's that starts with one gets one more, so it never looks like a tag.
 */
export function queryKey(query: unknown): string {
  return JSON.stringify(query ?? null, function (this: Record<string, unknown>, key, value) {
    const raw = this[key];
    if (isPlainObject(raw) && Object.keys(raw).some((k) => k.startsWith("\u0000"))) {
      return Object.fromEntries(
        Object.entries(raw).map(([k, v]) => [k.startsWith("\u0000") ? `\u0000${k}` : k, v]),
      );
    }
    if (typeof raw === "bigint") return { "\u0000bigint": raw.toString() };
    if (typeof raw === "number" && !Number.isFinite(raw)) return { "\u0000number": String(raw) };
    if (raw instanceof Date) return { "\u0000date": raw.getTime() };
    if (raw instanceof Uint8Array) return { "\u0000bytes": Array.from(raw) };
    return value;
  });
}

function isPlainObject(value: unknown): value is Record<string, unknown> {
  if (typeof value !== "object" || value === null) return false;
  const prototype = Object.getPrototypeOf(value);
  return prototype === Object.prototype || prototype === null;
}

/** Whether two values are equal, with `bigint` and bytes compared by value. */
export function sameValue(a: unknown, b: unknown): boolean {
  if (Object.is(a, b)) return true;
  if (a instanceof Uint8Array && b instanceof Uint8Array) {
    return a.length === b.length && a.every((x, i) => x === b[i]);
  }
  if (Array.isArray(a) && Array.isArray(b)) {
    return a.length === b.length && a.every((x, i) => sameValue(x, b[i]));
  }
  if (typeof a === "object" && typeof b === "object" && a !== null && b !== null) {
    if (Array.isArray(a) !== Array.isArray(b)) return false;
    const ka = Object.keys(a);
    const kb = Object.keys(b);
    return (
      ka.length === kb.length &&
      ka.every(
        (k) =>
          Object.hasOwn(b, k) &&
          sameValue((a as Record<string, unknown>)[k], (b as Record<string, unknown>)[k]),
      )
    );
  }
  return false;
}
