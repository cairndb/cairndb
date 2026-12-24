/**
 * Time limits: the `timeout` of `createDatabase`, and the longest wait a timer can hold
 * (`setTimeout` takes at most 2^31 - 1 milliseconds, about 24.8 days).
 */

import type { ErrorData } from "./errors.ts";

/** The longest wait, in milliseconds, a time option can give. */
export const MAX_DELAY = 2 ** 31 - 1;

/**
 * How long a browser tab that deletes a database waits, by default, for tabs that hold it and do
 * not answer: they have just closed, or are frozen (`db.deleteDatabase({ wait })`).
 */
export const DEFAULT_LEADER_WAIT = 5_000;

/**
 * Settles as `promise` does, or rejects with `error()` once `milliseconds` have passed first.
 * Without `milliseconds`, gives `promise` as it is. `late` gets the value of a `promise` that
 * settles after the time ran out, for the caller to free.
 */
export function withDeadline<T>(
  promise: Promise<T>,
  milliseconds: number | undefined,
  error: () => ErrorData,
  late?: (value: T) => void,
): Promise<T> {
  if (milliseconds === undefined) return promise;
  return new Promise<T>((resolve, reject) => {
    let timedOut = false;
    const timer = setTimeout(() => {
      timedOut = true;
      reject(error());
    }, milliseconds);
    promise.then(
      (value) => {
        if (timedOut) late?.(value);
        else {
          clearTimeout(timer);
          resolve(value);
        }
      },
      (failure: unknown) => {
        if (timedOut) return;
        clearTimeout(timer);
        reject(failure);
      },
    );
  });
}

/** The error of an open that did not finish within `timeout`. */
export function openTimedOut(timeout: number): ErrorData {
  return {
    code: "databaseLocked",
    message: `the database did not open within ${timeout} ms (\`timeout\`): another tab or process may hold it, or the app did not answer a question of \`encryption\` in time; try again`,
  };
}

/** The error of a close that got no answer within `timeout`: the Worker is ended anyway. */
export function closeTimedOut(timeout: number): ErrorData {
  return {
    code: "storage",
    message: `the database did not close within ${timeout} ms (\`timeout\`); its Worker was ended, so changes saved before are kept`,
  };
}

/** The start of the message of a request that got no answer within `timeout`. */
const NO_ANSWER = "the database gave no answer within ";

/** Whether `error` is that of a request that got no answer within `timeout`. */
export function isRequestTimeout(error: unknown): boolean {
  const found = error as { code?: unknown; message?: unknown } | null;
  return found?.code === "storage" && String(found.message).startsWith(NO_ANSWER);
}

/** The error of a request that got no answer within `timeout`. */
export function requestTimedOut(timeout: number): ErrorData {
  return {
    code: "storage",
    message: `${NO_ANSWER}${timeout} ms (\`timeout\`); a write may still have been saved, so read before writing it again`,
  };
}
