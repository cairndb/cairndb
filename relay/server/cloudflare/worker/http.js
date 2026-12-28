/** What the Worker's requests share: answers, CORS, the requests of one address, short bodies. */
import { code, refusal, rules } from "./pkg/cairndb_relay_cloudflare.js";

/** The limits and headers that every server of the relay has. */
export const RULES = {};

/** Reads them, once the relay's code is loaded. */
export function loadRules() {
  Object.assign(RULES, JSON.parse(rules()));
}

/** An answer without a body. */
export function empty(status, headers) {
  return new Response(null, { status, headers });
}

/** The answer for `[status, body]`, as the relay's code gives a refusal. */
export function refused([status, body]) {
  return new Response(body, { status, headers: { "content-type": "application/cbor" } });
}

/** A request refused with `rateLimited`: `wait` is the milliseconds until it may come again. */
export class TooMany extends Error {
  constructor(wait) {
    super("too many");
    this.wait = wait;
  }
}

/**
 * The answer for what a request threw: the number of a refusal, or `TooMany`. Anything else is a
 * fault, and is thrown on.
 */
export function refusalOf(error, maxBlob) {
  if (error instanceof TooMany) return refused(refusal(code("rateLimited"), error.wait));
  if (typeof error !== "number") throw error;
  return refused(refusal(error, error === code("tooLarge") ? maxBlob : undefined));
}

/** The answer to a preflight request from a listed origin. */
export function preflight(origin) {
  return empty(204, {
    "access-control-allow-origin": origin,
    "access-control-allow-methods": RULES.corsMethods,
    "access-control-allow-headers": RULES.corsRequestHeaders,
    "access-control-max-age": RULES.corsMaxAge,
    vary: "origin",
  });
}

/** `answer` with the headers a page on a listed origin needs to read it. */
export function withCors(answer, origin) {
  answer.headers.set("access-control-allow-origin", origin);
  answer.headers.set("access-control-expose-headers", RULES.corsExposedHeaders);
  answer.headers.append("vary", "origin");
  return answer;
}

/** `promise`, or `late` when it takes more than `ms`. */
export async function within(ms, promise, late) {
  let timer;
  const time = new Promise((resolve) => {
    timer = setTimeout(resolve, Math.max(0, ms), late);
  });
  try {
    return await Promise.race([promise, time]);
  } finally {
    clearTimeout(timer);
  }
}

/**
 * Reads a body to its end: its bytes, or nothing when it is longer than `most`, takes longer than
 * `ms` or breaks off.
 */
export async function readShort(body, most, ms) {
  if (!body) return new Uint8Array(0);
  const reader = body.getReader();
  const pieces = [];
  let length = 0;
  const all = (async () => {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) return new Uint8Array(await new Blob(pieces).arrayBuffer());
      length += value.byteLength;
      if (length > most) return undefined;
      pieces.push(value);
    }
  })().catch(() => undefined);
  const bytes = await within(ms, all);
  if (!bytes) reader.cancel().catch(() => {});
  return bytes;
}

/** Reads a body and drops it, for as long as `readShort` would read it. */
export async function drain(body, most, ms) {
  const reader = body?.getReader();
  if (!reader) return;
  let length = 0;
  const all = (async () => {
    while (length <= most) {
      const { done, value } = await reader.read();
      if (done) return;
      length += value.byteLength;
    }
  })().catch(() => {});
  await within(ms, all);
  reader.cancel().catch(() => {});
}

/**
 * How many requests each address made. It is kept in memory only: an address used up is full again
 * after 10 seconds, which is how long the object is quiet before it sleeps and forgets.
 */
export class RequestRates {
  #left = new Map();

  /** Counts one request: 0, or the milliseconds to wait when there are too many. */
  count(label, now) {
    const [most, each] = [RULES.requestBurst, RULES.requestsPerSecond];
    const before = this.#left.get(label) ?? { left: most, at: now };
    const left = Math.min(most, before.left + (Math.max(0, now - before.at) * each) / 1000);
    if (left < 1) {
      this.#left.set(label, { left, at: now });
      return Math.ceil(((1 - left) * 1000) / each);
    }
    this.#left.set(label, { left: left - 1, at: now });
    return 0;
  }
}
