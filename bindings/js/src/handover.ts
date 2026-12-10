/**
 * The results of a tab's live queries across a change of leading tab. A new leader starts each
 * live query again, and its first result is a whole result, not the changes from the last one
 * the page got. The tab's Worker keeps the last result given of each live query here; the first
 * result after a restart then carries the changes from it, which the core computes
 * (`liveChanges` of the wasm module), and the same result as the last one is not given again.
 */

import type { ChangeData, EngineEvent, RecordData } from "./protocol.ts";

/** The changes from one list of records to another, as the core computes them. */
export type LiveChanges = (before: RecordData[], after: RecordData[]) => ChangeData[];

interface Delivered {
  /** The last result the page got, if any. */
  last: RecordData[] | number | undefined;
  /** Whether a new leader started the query again since. */
  restarted: boolean;
}

/** The last result the page got of each of a tab's live queries. */
export class Handover {
  readonly #delivered = new Map<number, Delivered>();
  readonly #liveChanges: LiveChanges;

  constructor(liveChanges: LiveChanges) {
    this.#liveChanges = liveChanges;
  }

  /** The tab started the live query `subscription`. */
  started(subscription: number): void {
    this.#delivered.set(subscription, { last: undefined, restarted: false });
  }

  /** The live query `subscription` ended, or its start failed. */
  stopped(subscription: number): void {
    this.#delivered.delete(subscription);
  }

  /** A new leader started the live query `subscription` again. */
  restarted(subscription: number): void {
    const state = this.#delivered.get(subscription);
    if (state) state.restarted = true;
  }

  /**
   * The event to give the page for `event`: as it is, with the changes from the last result
   * given, or `undefined` for the same result as that one.
   *
   * @throws the core's error if a result cannot be compared; the live query then ends.
   */
  filter(event: EngineEvent): EngineEvent | undefined {
    if (event.type === "ended") this.stopped(event.subscription);
    if (event.type !== "live") return event;
    const state = this.#delivered.get(event.subscription);
    if (!state) return event;
    const result = event.records ?? event.count;
    const { last, restarted } = state;
    state.restarted = false;
    state.last = result;
    if (!restarted || last === undefined) return event;
    if (typeof last === "number" || event.records === undefined) {
      return last === result ? undefined : event;
    }
    const changes = this.#liveChanges(last, event.records);
    return changes.length === 0 ? undefined : { ...event, changes };
  }
}
