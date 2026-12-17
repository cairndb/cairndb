/**
 * The live queries of one database on the API's side: each subscription's listeners, and what
 * happens when the engine sends a result or ends a query. In browsers, the tab's Worker has
 * already turned a result after a change of leading tab into changes from the last one given.
 */

import type { Collection } from "./collection.ts";
import { CairnDBError, isErrorData, toError } from "./errors.ts";
import type { EngineEvent, QueryOptions, ReadKind, Request } from "./protocol.ts";
import type { Shape } from "./schema.ts";

/** A running live query, as `subscribe` gives it. */
export interface LiveQuery {
  /** Stops the updates. */
  unsubscribe(): void;
}

/** An error listener of a live query. It ends the subscription (`spec/query.md` section 11). */
export type ErrorListener = (error: CairnDBError) => void;

/** @internal Gets each result of a live query, as the engine sent it. */
export type LiveListener = (event: Extract<EngineEvent, { type: "live" }>) => void;

/** The state of one live query on the API's side. */
interface LiveState {
  next: LiveListener;
  error: ErrorListener | undefined;
}

/** @internal The live queries of one database. */
export class LiveQueries {
  readonly #live = new Map<number, LiveState>();
  #nextSubscription = 1;
  readonly #request: (request: Request) => Promise<unknown>;
  readonly #queryOptions: () => QueryOptions;
  readonly #closed: () => boolean;
  readonly #report: (error: unknown) => void;

  /**
   * `request` sends a request to the engine; `queryOptions` gives the options reads carry now;
   * `closed` tells whether the database is closed; `report` takes what listeners throw, and the
   * errors of live queries with no error listener.
   */
  constructor(
    request: (request: Request) => Promise<unknown>,
    queryOptions: () => QueryOptions,
    closed: () => boolean,
    report: (error: unknown) => void,
  ) {
    this.#request = request;
    this.#queryOptions = queryOptions;
    this.#closed = closed;
    this.#report = report;
  }

  /** Starts a live query. */
  subscribe(
    collection: Collection<Shape>,
    read: ReadKind,
    query: string,
    next: LiveListener,
    error: ErrorListener | undefined,
  ): LiveQuery {
    const subscription = this.#nextSubscription++;
    this.#live.set(subscription, { next, error });
    this.#request({
      op: "subscribe",
      subscription,
      collection: collection.name,
      query,
      read,
      options: this.#queryOptions(),
    }).catch((e: unknown) => {
      const state = this.#live.get(subscription);
      this.#live.delete(subscription);
      if (state) this.#fail(state, e);
    });
    return {
      unsubscribe: () => {
        if (!this.#live.delete(subscription) || this.#closed()) return;
        this.#request({ op: "unsubscribe", subscription }).catch(() => {});
      },
    };
  }

  /** Delivers a result the engine sent. */
  deliver(event: Extract<EngineEvent, { type: "live" }>): void {
    const state = this.#live.get(event.subscription);
    if (!state) return;
    try {
      state.next(event);
    } catch (e) {
      this.#report(e);
    }
  }

  /** Ends a live query the engine ended. */
  ended(event: Extract<EngineEvent, { type: "ended" }>): void {
    const state = this.#live.get(event.subscription);
    this.#live.delete(event.subscription);
    if (state) this.#fail(state, event.error);
  }

  /** Ends every live query with `error`, which goes only to those with an error listener. */
  endAll(error: CairnDBError): void {
    const live = [...this.#live.values()];
    this.#live.clear();
    for (const state of live) {
      // Ended by the app itself: nothing to report without a listener.
      if (state.error) this.#fail(state, error);
    }
  }

  #fail(state: LiveState, error: unknown): void {
    const typedError =
      error instanceof CairnDBError
        ? error
        : isErrorData(error)
          ? toError(error)
          : toError({ code: "storage", message: String(error) });
    if (state.error) {
      try {
        state.error(typedError);
      } catch (e) {
        this.#report(e);
      }
    } else {
      this.#report(typedError);
    }
  }
}
