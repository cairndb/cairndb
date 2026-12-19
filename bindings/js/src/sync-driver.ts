/**
 * The sync driver: runs one database's sync where the engine runs (Node, or the Worker of the
 * browser tab that holds the database). It gives the wasm host (`crates/cairndb-wasm`, class
 * `Sync`) its transport: a WebSocket to the relay for messages and `fetch` for blobs, and a
 * timer for the time the host asks to wake at (`spec/sync.md` section 4).
 *
 * Every call into the host goes through the engine's `run`, so that a request and a sync step
 * never interleave, and the events a step causes (live queries, status) are delivered after
 * it. The transport's functions run inside the host's calls, so each only starts its work and
 * calls the host back later, never before it returns.
 */

import type { ErrorData } from "./errors.ts";
import type { EngineEvent, SyncCall, SyncWire } from "./protocol.ts";

/** The wasm host (`crates/cairndb-wasm`, `WasmSync`, class `Sync`). */
export interface WasmSync {
  readonly running: boolean;
  /** Whether a step failed part way, so that the host must be made again. */
  readonly broken: boolean;
  /** Whether the key store is made, so `keyWrap` is no longer needed. */
  readonly keysReady: boolean;
  /** Seals the device keys with a key held in wasm memory, in place of `keyWrap`. */
  setKeyWrap(wrap: object): void;
  create(db: unknown, config: object): string;
  forPairing(db: unknown, config: object): void;
  resume(db: unknown, config: object): boolean;
  dropHost(): void;
  syncId(): string | undefined;
  fingerprint(): string | undefined;
  status(): unknown;
  wakesAt(): number | undefined;
  takeUpdates(): { type: string }[];
  start(db: unknown, now: number): void;
  stop(db: unknown, now: number): void;
  connected(db: unknown, now: number): void;
  closed(db: unknown, now: number): void;
  received(db: unknown, message: Uint8Array, now: number): void;
  tick(db: unknown, now: number): void;
  localWrites(db: unknown, now: number): void;
  flush(db: unknown, now: number): void;
  syncNow(db: unknown, now: number): void;
  clearNotices(db: unknown, now: number): void;
  blobAnswer(db: unknown, id: number, answer: BlobAnswer, now: number): void;
  startPairing(db: unknown, kind: string, now: number): unknown;
  pairWithCode(db: unknown, code: Uint8Array | string, now: number): unknown;
  confirmPairing(db: unknown, pairing: number, now: number): void;
  cancelPairing(pairing: number): string | undefined;
  removeDevices(db: unknown, fingerprints: string[], now: number): void;
  leave(db: unknown, now: number): void;
  reset(db: unknown, words: string, keep: string[], now: number): void;
  sendReset(db: unknown, words: string, now: number): void;
  free(): void;
}

/** A blob request from the host (`JsTransport::blob` in the wasm crate). */
interface BlobRequest {
  id: number;
  /** The session token, in unpadded base64url. */
  token: string;
  syncId: string;
  address: string;
  method: "PUT" | "GET" | "DELETE";
  bytes?: Uint8Array;
  snapshot?: boolean;
  size?: number;
}

/** A blob request's outcome, for the host. */
type BlobAnswer = { ok: true; bytes?: Uint8Array } | { ok: false };

/** What the engine gives the driver. */
export interface DriverHost {
  /** The wasm database, while it is open. */
  database(): unknown;
  /** Runs one step against the database, as a request does, and delivers what it caused. */
  run<T>(step: () => T): T;
  /** Sends an event to every session. */
  broadcast(event: EngineEvent): void;
}

/** The longest a timer waits before the driver checks the host again. */
const MAX_TIMER = 2 ** 31 - 1;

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

/** The largest message the relay sends (`spec/sync.md` section 14): 6 MiB. */
const MAX_MESSAGE_BYTES = 6 * 1024 * 1024;

/** The error of a sync call that the driver cannot make. */
function syncError(code: string, message: string): ErrorData {
  return { code, message };
}

export class SyncDriver {
  readonly #sync: WasmSync;
  readonly #wire: SyncWire;
  readonly #host: DriverHost;
  /** The app's own sign-in token, sent with the WebSocket upgrade and each blob request. */
  #appToken: string | undefined;
  #socket: WebSocket | undefined;
  #timer: ReturnType<typeof setTimeout> | undefined;
  /** The status last sent, as JSON, to send only changes. */
  #lastStatus = "";
  /** Set once the database closes: nothing more is started. */
  #stopped = false;
  /** Counts the `connect` calls; a pending one runs only while no later call or drop came. */
  #connectTicket = 0;
  /** Counts the hosts made; a blob answer goes only to the host that asked. */
  #generation = 0;
  /** Stops the blob requests in flight when the database closes. */
  readonly #aborts = new AbortController();

  constructor(sync: WasmSync, wire: SyncWire, host: DriverHost) {
    this.#sync = sync;
    // A copy of the wrapping key, which is zeroed once used; the app's own stays as it gave it.
    this.#wire = { ...wire, keyWrap: wire.keyWrap && new Uint8Array(wire.keyWrap) };
    this.#host = host;
    this.#appToken = wire.appToken;
  }

  /**
   * Resumes the sync of a database that synced before, and starts it unless the app asked
   * for it off (`start: false`). Called once the database opens.
   */
  open(): void {
    let synced: boolean;
    try {
      synced = this.#step(() => this.#sync.resume(this.#host.database(), this.#config()));
    } finally {
      this.#dropKeyWrap();
    }
    if (synced && this.#wire.start !== false) {
      this.#step(() => this.#sync.start(this.#host.database(), Date.now()));
    }
    this.#after();
  }

  /** Once the wasm side keeps the key store, the wrapping key is not kept here too. */
  #dropKeyWrap(): void {
    if (!this.#sync.keysReady) return;
    this.#wire.keyWrap?.fill(0);
    this.#wire.keyWrap = undefined;
  }

  /** Stops everything: the database is closing. */
  close(): void {
    this.#stopped = true;
    this.#aborts.abort();
    if (this.#timer !== undefined) clearTimeout(this.#timer);
    this.#timer = undefined;
    this.#dropSocket();
    this.#sync.free();
  }

  /** The app wrote to the database: its new transactions go to sync. */
  localWrites(): void {
    if (!this.#sync.running) return;
    this.#call((db, now) => this.#sync.localWrites(db, now));
  }

  /** One call the app made through `db.sync`. */
  handle(call: SyncCall, args: unknown[]): unknown {
    const now = Date.now();
    const db = () => this.#host.database();
    switch (call) {
      case "create": {
        const words = this.#step(() =>
          this.#sync.create(db(), {
            ...this.#config(),
            admission: args[0],
            words: args[1],
          }),
        );
        // Started at once: an app that turns sync on wants it running. The identity is
        // stored, so the words go back to the app whatever happens: a start that fails is
        // a `syncStartFailed` event, and the app can call `start` again.
        try {
          this.#step(() => this.#sync.start(db(), Date.now()));
        } catch (error) {
          const { code, message } = error as { code?: unknown; message?: unknown };
          this.#host.broadcast({
            type: "syncStartFailed",
            error: { code: String(code ?? "storage"), message: String(message ?? error) },
          });
        } finally {
          this.#after();
        }
        return { recoveryWords: words };
      }
      case "forPairing":
        this.#step(() => this.#sync.forPairing(db(), this.#config()));
        this.#after();
        return undefined;
      case "status":
        return this.#sync.running ? this.#sync.status() : undefined;
      case "fingerprint":
        return this.#sync.running ? this.#sync.fingerprint() : undefined;
      case "syncId":
        return this.#sync.running ? this.#sync.syncId() : undefined;
      case "setAppToken":
        this.#appToken = args[0] as string | undefined;
        return undefined;
      case "cancelPairing":
        try {
          return this.#step(() => this.#sync.cancelPairing(args[0] as number));
        } finally {
          this.#after();
        }
      case "pairWithCode":
        // The new device's host is made at its first code; later codes use the same one.
        // It connects at once, to reach the relay's mailbox.
        if (!this.#sync.running) {
          this.#step(() => this.#sync.forPairing(db(), this.#config()));
          this.#step(() => this.#sync.start(db(), now));
        }
        return this.#call((database) =>
          this.#sync.pairWithCode(database, args[0] as Uint8Array | string, now),
        );
      default:
        return this.#call((database) => {
          switch (call) {
            case "start":
              return this.#sync.start(database, now);
            case "stop":
              return this.#sync.stop(database, now);
            case "syncNow":
              return this.#sync.syncNow(database, now);
            case "flush":
              return this.#sync.flush(database, now);
            case "clearNotices":
              return this.#sync.clearNotices(database, now);
            case "startPairing":
              return this.#sync.startPairing(database, args[0] as string, now);
            case "confirmPairing":
              return this.#sync.confirmPairing(database, args[0] as number, now);
            case "removeDevices":
              return this.#sync.removeDevices(database, args[0] as string[], now);
            case "leave":
              return this.#sync.leave(database, now);
            case "reset":
              return this.#sync.reset(database, args[0] as string, args[1] as string[], now);
            case "sendReset":
              return this.#sync.sendReset(database, args[0] as string, now);
          }
          throw syncError("invalidValue", `no sync call ${String(call)}`);
        });
    }
  }

  /** What `create`, `forPairing` and `resume` take, the transport's functions included. */
  #config(): object {
    return {
      origin: this.#wire.relay,
      options: this.#wire.options,
      keyWrap: this.#wire.keyWrap,
      plainOnDisk: this.#wire.plainOnDisk === true,
      transport: {
        connect: () => {
          const ticket = ++this.#connectTicket;
          queueMicrotask(() => {
            if (ticket === this.#connectTicket) this.#connect();
          });
        },
        close: () => this.#dropSocket(),
        send: (message: Uint8Array) => this.#send(message),
        blob: (request: BlobRequest) => {
          this.#blob(request, this.#generation).catch(() => {});
        },
      },
    };
  }

  /** Runs `step` through the engine, then sends updates and sets the timer. */
  #call<T>(step: (db: unknown, now: number) => T): T {
    try {
      return this.#step(() => step(this.#host.database(), Date.now()));
    } finally {
      this.#after();
    }
  }

  /**
   * Runs `step` through the engine. A step that broke the host (a failure part way) makes it
   * again from the database file, as the host asks.
   */
  #step<T>(step: () => T): T {
    try {
      return this.#host.run(step);
    } catch (error) {
      if (this.#sync.broken) this.#remake();
      throw error;
    }
  }

  /** Drops a broken host and resumes it from the database file. */
  #remake(): void {
    this.#dropSocket();
    this.#sync.dropHost();
    this.#generation++;
    try {
      const synced = this.#host.run(() => this.#sync.resume(this.#host.database(), this.#config()));
      if (synced && this.#wire.start !== false) {
        this.#host.run(() => this.#sync.start(this.#host.database(), Date.now()));
      }
    } catch {
      // The status stays as it was; the app's next call reports the error.
    }
  }

  /** After each step: the host's updates and status to the sessions, and the next timer. */
  #after(): void {
    if (this.#stopped || !this.#sync.running) return;
    for (const update of this.#sync.takeUpdates()) {
      const { type, ...data } = update;
      const event =
        type === "pairing"
          ? { type: "pairing", ...data }
          : type === "identityNeeded"
            ? { type: "syncIdentityNeeded" }
            : type === "joinFailed"
              ? { type: "syncJoinFailed", ...data }
              : undefined;
      if (event) this.#host.broadcast(event as EngineEvent);
    }
    const status = this.#sync.status();
    if (status !== undefined) {
      const json = JSON.stringify(status);
      if (json !== this.#lastStatus) {
        this.#lastStatus = json;
        this.#host.broadcast({ type: "syncStatus", ...(status as object) } as EngineEvent);
      }
    }
    this.#schedule();
  }

  #schedule(): void {
    if (this.#timer !== undefined) clearTimeout(this.#timer);
    this.#timer = undefined;
    const at = this.#sync.wakesAt();
    if (at === undefined || this.#stopped) return;
    const wait = Math.min(Math.max(0, at - Date.now()), MAX_TIMER);
    this.#timer = setTimeout(() => {
      this.#timer = undefined;
      this.#safely((db, now) => {
        // A timer set to the longest wait only checks the host again.
        if (now >= at) this.#sync.tick(db, now);
      });
    }, wait);
    // In Node, sync's timer does not keep the process running.
    (this.#timer as { unref?: () => void }).unref?.();
  }

  /** A step started by the transport or a timer: its error shows in the status. */
  #safely(step: (db: unknown, now: number) => void): void {
    if (this.#stopped || !this.#sync.running) return;
    try {
      this.#call(step);
    } catch {
      // The host keeps the error in its status, sent above; a broken host was made again.
    }
  }

  /** The relay's WebSocket address, from its origin. */
  #socketUrl(): string {
    const url = new URL("/v1/sync", this.#wire.relay);
    url.protocol = url.protocol === "http:" ? "ws:" : "wss:";
    return url.href;
  }

  #connect(): void {
    if (this.#stopped) return;
    this.#dropSocket();
    let socket: WebSocket;
    try {
      socket = this.#openSocket();
    } catch {
      this.#safely((db, now) => this.#sync.closed(db, now));
      return;
    }
    socket.binaryType = "arraybuffer";
    this.#socket = socket;
    const current = () => this.#socket === socket;
    socket.onopen = () => {
      if (current()) this.#safely((db, now) => this.#sync.connected(db, now));
    };
    const closed = () => {
      if (!current()) return;
      this.#socket = undefined;
      this.#safely((db, now) => this.#sync.closed(db, now));
    };
    socket.onmessage = (event: MessageEvent) => {
      if (!current() || !(event.data instanceof ArrayBuffer)) return;
      // A message over the limit is the relay's fault: the connection is dropped before the
      // message is copied into the engine, and sync connects again later.
      if (event.data.byteLength > MAX_MESSAGE_BYTES) {
        this.#dropSocket();
        this.#safely((db, now) => this.#sync.closed(db, now));
        return;
      }
      const message = new Uint8Array(event.data);
      this.#safely((db, now) => this.#sync.received(db, message, now));
    };
    socket.onclose = closed;
    socket.onerror = closed;
  }

  /**
   * A WebSocket to the relay. In Node it carries the app token as a header; a browser cannot
   * set one, so there the relay reads the app's cookie `cairndb-app-token` instead.
   */
  #openSocket(): WebSocket {
    const url = this.#socketUrl();
    const node = (globalThis as { process?: { versions?: { node?: string } } }).process?.versions
      ?.node;
    if (node !== undefined && this.#appToken !== undefined) {
      const NodeSocket = WebSocket as unknown as new (
        url: string,
        init: { headers: Record<string, string> },
      ) => WebSocket;
      return new NodeSocket(url, { headers: { "cairndb-app-token": this.#appToken } });
    }
    return new WebSocket(url);
  }

  #dropSocket(): void {
    this.#connectTicket++;
    const socket = this.#socket;
    this.#socket = undefined;
    if (!socket) return;
    socket.onopen = socket.onmessage = socket.onclose = socket.onerror = null;
    try {
      socket.close();
    } catch {
      // Already closed.
    }
  }

  #send(message: Uint8Array): void {
    const socket = this.#socket;
    if (socket?.readyState === 1) socket.send(message as Uint8Array<ArrayBuffer>);
  }

  /** Carries out a blob request (`spec/sync.md` section 4.1) and gives the host its outcome. */
  async #blob(request: BlobRequest, generation: number): Promise<void> {
    let answer: BlobAnswer;
    try {
      answer = await this.#fetchBlob(request);
    } catch {
      answer = { ok: false };
    }
    // A host made since does not know this request: its ids start again.
    if (generation !== this.#generation) return;
    this.#safely((db, now) => this.#sync.blobAnswer(db, request.id, answer, now));
  }

  async #fetchBlob(request: BlobRequest): Promise<BlobAnswer> {
    const url = new URL(`/v1/blobs/${request.syncId}/${request.address}`, this.#wire.relay);
    const headers: Record<string, string> = { authorization: `Bearer ${request.token}` };
    if (this.#appToken !== undefined) headers["cairndb-app-token"] = this.#appToken;
    const signal = this.#aborts.signal;
    switch (request.method) {
      case "PUT":
        if (request.snapshot) url.searchParams.set("snapshot", "1");
        return this.#upload(url, headers, request.bytes ?? new Uint8Array(0));
      case "DELETE": {
        const response = await fetch(url, { method: "DELETE", headers, signal, redirect: "error" });
        await response.body?.cancel();
        return { ok: [200, 202, 204, 404].includes(response.status) };
      }
      case "GET":
        return this.#download(url, headers, request.size ?? 0);
    }
  }

  /**
   * Uploads a blob. A relay that answers 202, or a broken connection, leaves bytes missing:
   * the driver asks `HEAD` how many are stored and sends the rest, while each try stores more,
   * at most `MAX_UPLOAD_TRIES` times.
   */
  async #upload(url: URL, headers: Record<string, string>, bytes: Uint8Array): Promise<BlobAnswer> {
    const signal = this.#aborts.signal;
    let from = 0;
    for (let tries = 0; tries < MAX_UPLOAD_TRIES; tries++) {
      const range: Record<string, string> =
        from === 0 ? {} : { "content-range": `bytes ${from}-${bytes.length - 1}/${bytes.length}` };
      try {
        const response = await fetch(url, {
          method: "PUT",
          headers: { ...headers, ...range },
          body: bytes.subarray(from) as Uint8Array<ArrayBuffer>,
          signal,
          redirect: "error",
        });
        await response.body?.cancel();
        if (response.status === 200) return { ok: true };
        if (response.status !== 202) return { ok: false };
      } catch (error) {
        if (signal.aborted) throw error;
      }
      const stored = await this.#stored(url, headers, bytes.length);
      // All stored: the relay checked the bytes against the address with the last part.
      if (stored === bytes.length) return { ok: true };
      if (stored === undefined || stored <= from || stored > bytes.length) return { ok: false };
      from = stored;
    }
    return { ok: false };
  }

  /** The bytes of a blob the relay holds, from `HEAD`; `undefined` if it cannot say. */
  async #stored(
    url: URL,
    headers: Record<string, string>,
    size: number,
  ): Promise<number | undefined> {
    const response = await fetch(url, {
      method: "HEAD",
      headers,
      signal: this.#aborts.signal,
      redirect: "error",
    });
    if (response.status === 404) return 0;
    if (response.status !== 200) return undefined;
    const range = response.headers.get("content-range") ?? "";
    if (range === `bytes */${size}`) return 0;
    const match = /^bytes 0-(\d+)\/(\d+)$/.exec(range);
    if (!match || Number(match[2]) !== size) return undefined;
    return Number(match[1]) + 1;
  }

  /**
   * Downloads a blob of `size` bytes in ranges, into one array of `size` bytes, so the driver
   * does not hold its parts and the whole at once. Each answer must say which bytes it holds and
   * hold no more: a relay that sends more, or other bytes, fails it, and its body is read only
   * as far as the range. The requests are bounded (`MIN_ANSWER_BYTES`, `EXTRA_REQUESTS`).
   */
  async #download(url: URL, headers: Record<string, string>, size: number): Promise<BlobAnswer> {
    const bytes = new Uint8Array(size);
    let have = 0;
    let requests = Math.ceil(size / MIN_ANSWER_BYTES) + EXTRA_REQUESTS;
    do {
      if (requests-- === 0) return { ok: false };
      const last = Math.min(size, have + RANGE_BYTES) - 1;
      const response = await fetch(url, {
        headers: size === 0 ? headers : { ...headers, range: `bytes=${have}-${last}` },
        signal: this.#aborts.signal,
        redirect: "error",
      });
      const length = rangeLength(response, have, last, size);
      if (length === undefined) {
        await response.body?.cancel();
        return { ok: false };
      }
      if (!(await readInto(response, bytes.subarray(have, have + length)))) return { ok: false };
      have += length;
    } while (have < size);
    return { ok: true, bytes };
  }
}

/**
 * How many bytes `response` must hold for a `GET` of bytes `from` to `last` of a blob of
 * `size`: all of it on a 200 for the first range, or what its `Content-Range` says on a 206,
 * which starts at `from`, ends at `last` at the most and gives `size`; `undefined` otherwise.
 */
function rangeLength(
  response: Response,
  from: number,
  last: number,
  size: number,
): number | undefined {
  if (response.status === 200) return from === 0 ? size : undefined;
  if (response.status !== 206 || size === 0) return undefined;
  const match = /^bytes (\d+)-(\d+)\/(\d+)$/.exec(response.headers.get("content-range") ?? "");
  if (!match) return undefined;
  const [start, end, total] = [Number(match[1]), Number(match[2]), Number(match[3])];
  if (start !== from || end < start || end > last || total !== size) return undefined;
  return end - start + 1;
}

/**
 * Reads the body of `response` into `target`: whether it held exactly `target.length` bytes.
 * Reading stops past them.
 */
async function readInto(response: Response, target: Uint8Array): Promise<boolean> {
  if (!response.body) return target.length === 0;
  const reader = response.body.getReader();
  let got = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    if (got + value.length > target.length) {
      await reader.cancel();
      return false;
    }
    target.set(value, got);
    got += value.length;
  }
  return got === target.length;
}
