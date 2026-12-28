/** What the Worker's requests share: answers, CORS, and the requests of one address. */

/** An address may make 20 requests a second, and 200 at once. */
const PER_SECOND = 20;
const BURST = 200;

/** An answer without a body. */
export function empty(status, headers) {
  return new Response(null, { status, headers });
}

/** The answer for `[status, body]`, as the relay's code gives a refusal. */
export function refused([status, body]) {
  return new Response(body, { status, headers: { "content-type": "application/cbor" } });
}

/** The answer to a preflight request from a listed origin. */
export function preflight(origin) {
  return empty(204, {
    "access-control-allow-origin": origin,
    "access-control-allow-methods": "GET, HEAD, PUT, DELETE",
    "access-control-allow-headers":
      "authorization, cairndb-app-token, content-range, content-type, range",
    "access-control-max-age": "600",
    vary: "origin",
  });
}

/** `answer` with the headers a page on a listed origin needs to read it. */
export function withCors(answer, origin) {
  answer.headers.set("access-control-allow-origin", origin);
  answer.headers.set("access-control-expose-headers", "content-range, content-length");
  answer.headers.append("vary", "origin");
  return answer;
}

/**
 * How many requests each address made. It is kept in memory only: an address used up is full again
 * after 10 seconds, which is how long the object is quiet before it sleeps and forgets.
 */
export class RequestRates {
  #left = new Map();

  /** Counts one request: 0, or the milliseconds to wait when there are too many. */
  count(label, now) {
    const before = this.#left.get(label) ?? { left: BURST, at: now };
    const left = Math.min(BURST, before.left + ((now - before.at) * PER_SECOND) / 1000);
    if (left < 1) {
      this.#left.set(label, { left, at: now });
      return Math.ceil(((1 - left) * 1000) / PER_SECOND);
    }
    this.#left.set(label, { left: left - 1, at: now });
    return 0;
  }
}
