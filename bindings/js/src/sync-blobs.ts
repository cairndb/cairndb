/**
 * The blob requests of sync (`spec/sync.md` section 4.1): snapshots, moved whole, and the
 * content of attachments, moved a part of at most 1 MiB at a time. Each gives the host its
 * outcome, and each HTTP request ends in time, whatever the relay does.
 */

/** A blob request from the host (`JsTransport::blob` in the wasm crate). */
export type BlobRequest = {
  id: number;
  /** The session token, in unpadded base64url. */
  token: string;
  syncId: string;
  address: string;
} & (
  | { kind: "put"; bytes: Uint8Array; snapshot: boolean }
  | { kind: "get"; size: number }
  | { kind: "delete" | "head" }
  | { kind: "putPart"; offset: number; size: number; bytes: Uint8Array }
  | { kind: "getPart"; offset: number; length: number; size: number }
);

/** A blob request's outcome, for the host (`blob_answer` in the wasm crate's `transport.rs`). */
export type BlobAnswer =
  | {
      ok: true;
      bytes?: Uint8Array;
      size?: number;
      stored?: number;
      marked?: true;
      /** The part is short because its time was up. */
      outOfTime?: true;
    }
  /**
   * It failed, with `brokenOff` after some bytes of a snapshot came; or the relay refused it:
   * `refusal` is its answer's body, `missing` a 404.
   */
  | { ok: false; refusal?: Uint8Array; missing?: true; brokenOff?: true };

const FAILED: BlobAnswer = { ok: false };

/** The connection broke in the middle of a body, after `got` bytes of it. */
class BrokenOff extends Error {
  readonly got: number;

  constructor(got: number, cause: unknown) {
    super("the connection broke in the middle of a body", { cause });
    this.got = got;
  }
}

/** What the driver gives the client. */
export interface BlobClientOptions {
  /** The relay's origin. */
  relay: string;
  /** The app's own sign-in token now, sent with each request. */
  appToken(): string | undefined;
  /** The session token now, if the database is logged in. */
  sessionToken(): string | undefined;
  /** Stops every request: the database closes. */
  signal: AbortSignal;
  /** The sync option `transferTimeout`, in milliseconds. */
  transferTimeout: number;
  /** The first wait before a snapshot's download goes on, in milliseconds. Default 1,000. */
  resumeWait?: number;
}

/** The longest a timer waits. */
const MAX_TIMER = 2 ** 31 - 1;

/** The bytes `transferTimeout` is for: a request that moves more has that much longer. */
const TIMED_BYTES = 1024 * 1024;

/**
 * The part of `transferTimeout` a request may take: the host forgets a transfer whose answer
 * comes after it, so the failure must be told before.
 */
const TIMED_PART = 0.9;

/** The most bytes read of the body of a refusal. */
const MAX_REFUSAL = 4096;

/** The most bytes asked in one `GET` of a blob. */
const RANGE_BYTES = 4 * 1024 * 1024;

/** The most `PUT`s of one upload: each must store more, and a relay cannot keep it going. */
const MAX_UPLOAD_TRIES = 16;

/**
 * A download may take one request for each 64 KiB of the blob, and 16 more: a relay may send
 * less than a range asks (`spec/sync.md` section 4.1), but one that sends a few bytes at a time
 * cannot make a download take millions of requests.
 */
const MIN_ANSWER_BYTES = 64 * 1024;
const EXTRA_REQUESTS = 16;

/**
 * How often in a row a snapshot's download that broke off after some bytes goes on from them,
 * each time after twice the wait: about a minute in all. The count starts again once
 * `MIN_ANSWER_BYTES` came. It goes on no more once `transferTimeout` passed without them, as
 * when the relay answers nothing. A session token that ended waits as long for the next login.
 */
const MAX_RESUMES = 6;

/** Where a blob is, and what its next request carries: tokens change while a long one runs. */
interface Target {
  readonly url: URL;
  readonly headers: Record<string, string>;
}

/** Carries out the blob requests of one database's sync. */
export class BlobClient {
  readonly #options: BlobClientOptions;

  constructor(options: BlobClientOptions) {
    this.#options = options;
  }

  /** Carries out `request`. It never throws: what fails is `{ ok: false }`. */
  async run(request: BlobRequest): Promise<BlobAnswer> {
    try {
      return await this.#run(request);
    } catch {
      return FAILED;
    }
  }

  #run(request: BlobRequest): Promise<BlobAnswer> {
    const { relay, appToken, sessionToken } = this.#options;
    const url = new URL(`/v1/blobs/${request.syncId}/${request.address}`, relay);
    let token: string | undefined;
    const to: Target = {
      url,
      get headers() {
        // The first request goes while the host runs, which cannot be asked meanwhile. With no
        // login now, the last token is still good for 10 minutes after its connection closed.
        token = token === undefined ? request.token : (sessionToken() ?? token);
        const headers: Record<string, string> = { authorization: `Bearer ${token}` };
        const app = appToken();
        if (app !== undefined) headers["cairndb-app-token"] = app;
        return headers;
      },
    };
    switch (request.kind) {
      case "put":
        if (request.snapshot) url.searchParams.set("snapshot", "1");
        return this.#upload(to, request.bytes);
      case "get":
        return this.#download(to, request.size);
      case "delete":
        return this.#inTime(0, (signal) => remove(to, signal));
      case "head":
        return this.#inTime(0, (signal) => head(to, signal));
      case "putPart":
        return this.#inTime(0, (signal) => putPart(to, request, signal));
      case "getPart":
        return this.#inTime(0, (signal) => getPart(to, request, signal));
    }
  }

  /**
   * Runs `requests`, stopping them when the database closes or their time is up:
   * `transferTimeout` for each MiB of `bytes`, less a margin.
   */
  async #inTime<T>(bytes: number, requests: (signal: AbortSignal) => Promise<T>): Promise<T> {
    const { signal, transferTimeout } = this.#options;
    signal.throwIfAborted();
    const abort = new AbortController();
    const stop = () => abort.abort(signal.reason);
    signal.addEventListener("abort", stop);
    const time = transferTimeout * TIMED_PART * Math.max(1, Math.ceil(bytes / TIMED_BYTES));
    const timer = setTimeout(
      () => abort.abort(new Error("the relay did not answer in time")),
      Math.min(time, MAX_TIMER),
    );
    // In Node, a request's time limit does not keep the process running.
    (timer as { unref?: () => void }).unref?.();
    try {
      return await requests(abort.signal);
    } finally {
      clearTimeout(timer);
      signal.removeEventListener("abort", stop);
    }
  }

  /**
   * Uploads a blob whole. A relay that answers 202, or a broken connection, leaves bytes
   * missing: the client asks `HEAD` how many are stored and sends the rest, while each try
   * stores more, at most `MAX_UPLOAD_TRIES` times.
   */
  async #upload(to: Target, bytes: Uint8Array): Promise<BlobAnswer> {
    let from = 0;
    for (let tries = 0; tries < MAX_UPLOAD_TRIES; tries++) {
      try {
        const rest = bytes.subarray(from);
        const status = await this.#inTime(rest.length, async (signal) => {
          const response = await put(to, rest, from, bytes.length, signal);
          await response.body?.cancel();
          return response.status;
        });
        if (status === 200) return { ok: true };
        if (status !== 202) return FAILED;
      } catch (error) {
        if (this.#options.signal.aborted) throw error;
      }
      const answer = await this.#inTime(0, (signal) => head(to, signal));
      const stored = storedOf(answer, bytes.length);
      // All stored: the relay checked the bytes against the address with the last part.
      if (stored === bytes.length) return { ok: true };
      if (stored === undefined || stored <= from || stored > bytes.length) return FAILED;
      from = stored;
    }
    return FAILED;
  }

  /**
   * Downloads a blob of `size` bytes in ranges, into one array of `size` bytes, so the client
   * does not hold its parts and the whole at once. Each answer must say which bytes it holds and
   * hold no more, and its body is read only as far as the range. The requests are bounded
   * (`MIN_ANSWER_BYTES`, `EXTRA_REQUESTS`). If the connection breaks after some bytes came, or
   * the relay then answers that it cannot serve now, it goes on from those bytes after a wait
   * (`MAX_RESUMES`). It fails if that does not help or the relay refuses, and says so if some
   * bytes came. An answer that is complete but wrong
   * ends it with the bytes before: the host finds that they are not the blob. After either the
   * host asks for it less and less often; a first answer that is wrong before its body is read
   * downloaded nothing, and only fails.
   */
  async #download(to: Target, size: number): Promise<BlobAnswer> {
    const bytes = new Uint8Array(size);
    let have = 0;
    let resumes = 0;
    let since = { bytes: 0, time: performance.now() };
    let broke = false;
    let sent: Record<string, string> = {};
    let requests = Math.ceil(size / MIN_ANSWER_BYTES) + EXTRA_REQUESTS;
    do {
      const before: BlobAnswer = { ok: true, bytes: bytes.subarray(0, have) };
      if (requests-- === 0) return broke ? { ok: false, brokenOff: true } : before;
      const last = Math.min(size, have + RANGE_BYTES) - 1;
      const ask = async (signal: AbortSignal) => {
        sent = to.headers;
        const response = await fetch(to.url, {
          headers: size === 0 ? sent : { ...sent, range: `bytes=${have}-${last}` },
          signal,
          redirect: "error",
        });
        const range = rangeOf(response, have, last, size);
        if (range?.size !== size) {
          await response.body?.cancel();
          if (response.status === 401) return "loggedOut";
          if (response.status === 429 || response.status >= 500) return "busy";
          // A 200 to a request for the rest: what answers here serves no ranges.
          if (response.status >= 400 || response.status === 200) return "failed";
          return have === 0 ? "failed" : "wrong";
        }
        const target = bytes.subarray(have, have + range.length);
        return (await readUpTo(response, target)) === range.length ? range.length : "wrong";
      };
      let got: number | "failed" | "wrong" | "busy" | "loggedOut";
      try {
        got = await this.#inTime(last + 1 - have, ask);
      } catch (error) {
        if (error instanceof BrokenOff) have += error.got;
        else if (have === 0) throw error;
        got = "busy";
      }
      if (got === "wrong") return before;
      broke = typeof got !== "number";
      if (typeof got === "number") have += got;
      if (have - since.bytes >= MIN_ANSWER_BYTES) {
        resumes = 0;
        since = { bytes: have, time: performance.now() };
      }
      if (!broke || have === size) continue;
      if (have === 0) return FAILED;
      if (got === "loggedOut") {
        const until = since.time + this.#options.transferTimeout;
        if (await this.#newLogin(to, sent, until)) continue;
        return { ok: false, brokenOff: true };
      }
      const stuck = performance.now() - since.time >= this.#options.transferTimeout;
      if (got === "failed" || resumes === MAX_RESUMES || stuck) {
        return { ok: false, brokenOff: true };
      }
      await this.#pause(2 ** resumes++);
    } while (have < size);
    return { ok: true, bytes };
  }

  /** Waits for another session token than `sent` had, until `until`; whether one came. */
  async #newLogin(to: Target, sent: Record<string, string>, until: number): Promise<boolean> {
    while (performance.now() < until) {
      if (to.headers.authorization !== sent.authorization) return true;
      await this.#pause(1);
    }
    return false;
  }

  #pause(waits: number): Promise<void> {
    const { resumeWait = 1000, signal } = this.#options;
    return pause(resumeWait * waits, signal);
  }
}

/** Waits `ms`, or fails once `signal` aborts. */
function pause(ms: number, signal: AbortSignal): Promise<void> {
  return new Promise((resolve, reject) => {
    signal.throwIfAborted();
    const stop = () => {
      clearTimeout(timer);
      reject(signal.reason);
    };
    const timer = setTimeout(() => {
      signal.removeEventListener("abort", stop);
      resolve();
    }, ms);
    // In Node, the wait does not keep the process running.
    (timer as { unref?: () => void }).unref?.();
    signal.addEventListener("abort", stop, { once: true });
  });
}

/** `DELETE`: done, or marked for later (202). */
async function remove({ url, headers }: Target, signal: AbortSignal): Promise<BlobAnswer> {
  const response = await fetch(url, { method: "DELETE", headers, signal, redirect: "error" });
  if (response.status !== 202 && response.status !== 200 && response.status !== 204) {
    return refused(response);
  }
  await response.body?.cancel();
  return response.status === 202 ? { ok: true, marked: true } : { ok: true };
}

/** `HEAD`: the bytes the relay stores of the blob, and its size. */
async function head({ url, headers }: Target, signal: AbortSignal): Promise<BlobAnswer> {
  const response = await fetch(url, { method: "HEAD", headers, signal, redirect: "error" });
  // An answer to `HEAD` has no body, so no error code.
  if (response.status === 404) return { ok: false, missing: true };
  if (response.status !== 200) return FAILED;
  const match = /^bytes (?:0-(\d+)|\*)\/(\d+)$/.exec(response.headers.get("content-range") ?? "");
  if (!match) return FAILED;
  const stored = match[1] === undefined ? 0 : Number(match[1]) + 1;
  const size = Number(match[2]);
  if (!Number.isSafeInteger(stored) || !Number.isSafeInteger(size)) return FAILED;
  return { ok: true, stored, size };
}

/** What `answer`, to a `HEAD`, says is stored of a blob of `size` bytes, if it says. */
function storedOf(answer: BlobAnswer, size: number): number | undefined {
  if (!answer.ok) return answer.missing ? 0 : undefined;
  return answer.size === size ? answer.stored : undefined;
}

function put(
  { url, headers }: Target,
  bytes: Uint8Array,
  from: number,
  size: number,
  signal: AbortSignal,
): Promise<Response> {
  const whole = from === 0 && bytes.length === size;
  const range: Record<string, string> = whole
    ? {}
    : { "content-range": `bytes ${from}-${from + bytes.length - 1}/${size}` };
  return fetch(url, {
    method: "PUT",
    headers: { ...headers, ...range },
    body: bytes as Uint8Array<ArrayBuffer>,
    signal,
    redirect: "error",
  });
}

/** Sends one part of a blob; answers how many of its bytes the relay stores after it. */
async function putPart(
  to: Target,
  { offset, size, bytes }: { offset: number; size: number; bytes: Uint8Array },
  signal: AbortSignal,
): Promise<BlobAnswer> {
  const response = await put(to, bytes, offset, size, signal);
  if (response.status !== 200 && response.status !== 202) return refused(response);
  await response.body?.cancel();
  if (response.status === 200) return { ok: true, stored: size };
  const stored = storedOf(await head(to, signal), size);
  return stored === undefined ? FAILED : { ok: true, stored };
}

/**
 * Reads one part of a blob of `size` bytes: what the relay sent of it, and the blob's size. If
 * that is another, the host only needs to know it: the body is not read. Of a part cut short,
 * what came is the answer: the host goes on from there, where after a failure it would ask for
 * the same bytes again and again.
 */
async function getPart(
  { url, headers }: Target,
  { offset, length, size }: { offset: number; length: number; size: number },
  signal: AbortSignal,
): Promise<BlobAnswer> {
  const last = offset + length - 1;
  const response = await fetch(url, {
    headers: { ...headers, range: `bytes=${offset}-${last}` },
    signal,
    redirect: "error",
  });
  if (response.status >= 400) return refused(response);
  if (response.status === 200) {
    // A blob of no bytes has no range, so it is sent whole. The host finds that its size is
    // another than the attachment's. With bytes, the relay did not answer what was asked.
    const nothing = new Uint8Array(0);
    const empty = (await readUpTo(response, nothing)) === 0;
    return empty ? { ok: true, bytes: nothing, size: 0 } : FAILED;
  }
  const range = rangeOf(response, offset, last);
  if (range?.size !== size) {
    await response.body?.cancel();
    return range ? { ok: true, bytes: new Uint8Array(0), size: range.size } : FAILED;
  }
  const bytes = new Uint8Array(range.length);
  const got = await readUpTo(response, bytes, true);
  if (!got) return FAILED;
  const part = { ok: true, bytes: bytes.subarray(0, got), size: range.size } as const;
  // The host lets other downloads go before the rest of one this slow.
  return got < range.length && signal.aborted ? { ...part, outOfTime: true } : part;
}

/** A refused request: the relay's `error` message, for the host to read. */
async function refused(response: Response): Promise<BlobAnswer> {
  const body = new Uint8Array(MAX_REFUSAL);
  const length = await readUpTo(response, body);
  return length ? { ok: false, refusal: body.slice(0, length) } : FAILED;
}

/**
 * The bytes a `GET` of bytes `from` to `last` answered with, as its `Content-Range` says: they
 * start at `from` and end at `last` at the most. `size` is the blob's. A 200 without one is the
 * whole blob, of the size the caller knows (`whole`).
 */
function rangeOf(
  response: Response,
  from: number,
  last: number,
  whole?: number,
): { length: number; size: number } | undefined {
  if (response.status === 200) {
    return from === 0 && whole !== undefined ? { length: whole, size: whole } : undefined;
  }
  if (response.status !== 206 || whole === 0) return undefined;
  const match = /^bytes (\d+)-(\d+)\/(\d+)$/.exec(response.headers.get("content-range") ?? "");
  if (!match) return undefined;
  const [start, end, size] = [Number(match[1]), Number(match[2]), Number(match[3])];
  if (start !== from || end < start || end > last || end >= size || !Number.isSafeInteger(size)) {
    return undefined;
  }
  return { length: end - start + 1, size };
}

/**
 * Reads the body of `response` into `target`, and gives how many bytes it held, or `undefined`
 * if it holds more than fit: reading stops past them. A body that breaks off is an error,
 * `BrokenOff` if bytes came, or with `keep` holds those bytes.
 */
async function readUpTo(
  response: Response,
  target: Uint8Array,
  keep = false,
): Promise<number | undefined> {
  if (!response.body) return 0;
  const reader = response.body.getReader();
  let got = 0;
  for (;;) {
    let next: ReadableStreamReadResult<Uint8Array>;
    try {
      next = await reader.read();
    } catch (error) {
      if (got === 0) throw error;
      if (keep) return got;
      throw new BrokenOff(got, error);
    }
    const { done, value } = next;
    if (done) return got;
    if (got + value.length > target.length) {
      await reader.cancel();
      return undefined;
    }
    target.set(value, got);
    got += value.length;
  }
}
