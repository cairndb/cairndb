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
import { type BlobAnswer, BlobClient, type BlobRequest } from "./sync-blobs.ts";

/** The wasm host (`crates/cairndb-wasm`, `WasmSync`, class `Sync`). */
export interface WasmSync {
  readonly running: boolean;
  /** Whether a step failed part way, so that the host must be made again. */
  readonly broken: boolean;
  /** Whether the key store is made, so `keyWrap` is no longer needed. */
  readonly keysReady: boolean;
  /** Seals the device keys with a key held in wasm memory, in place of `keyWrap`. */
  setKeyWrap(wrap: object): void;
  /** Opens device keys sealed with `wrap` before `keyWrap` was given, to seal them with that. */
  setFormerKeyWrap(wrap: object): void;
  create(db: unknown, config: object): string;
  forPairing(db: unknown, config: object): void;
  recover(db: unknown, config: object, words: string, wanted: string | undefined): void;
  resume(db: unknown, config: object): boolean;
  dropHost(): void;
  syncId(): string | undefined;
  fingerprint(): string | undefined;
  status(): unknown;
  sessionToken(): string | undefined;
  wakesAt(): number | undefined;
  takeUpdates(): { type: string }[];
  start(db: unknown, now: number): void;
  stop(db: unknown, now: number): void;
  connected(db: unknown, now: number): void;
  closed(db: unknown, now: number): void;
  received(db: unknown, message: Uint8Array, now: number): void;
  tick(db: unknown, now: number): void;
  localWrites(db: unknown, now: number): void;
  /** Starts the downloads that reads of attachments asked for. */
  transfer(db: unknown, now: number): void;
  flush(db: unknown, now: number): void;
  syncNow(db: unknown, now: number): void;
  clearNotices(db: unknown, now: number): void;
  blobAnswer(db: unknown, id: number, answer: BlobAnswer, now: number): void;
  startPairing(db: unknown, kind: string, now: number): unknown;
  pairWithCode(db: unknown, code: Uint8Array | string, now: number): unknown;
  confirmPairing(db: unknown, pairing: number, now: number): void;
  cancelPairing(pairing: number): string | undefined;
  removeDevices(db: unknown, fingerprints: string[], anyway: boolean, now: number): void;
  leave(db: unknown, anyway: boolean, now: number): void;
  cancelChange(db: unknown, now: number): void;
  reset(db: unknown, words: string, keep: string[], anyway: boolean, now: number): void;
  sendReset(db: unknown, words: string, now: number): void;
  previewStartOver(db: unknown, options: object): unknown;
  /** Returns `{ recoveryWords, report }`. */
  startOver(
    db: unknown,
    options: object,
    progress: (done: number, total: number) => void,
    now: number,
  ): unknown;
  free(): void;
}

/**
 * Opens a WebSocket to the relay at `url` with the app's sign-in token, one that takes no
 * message over `maxMessageBytes`.
 */
export type OpenSocket = (
  url: string,
  appToken: string | undefined,
  maxMessageBytes: number,
) => WebSocket;

/** What the engine gives the driver. */
export interface DriverHost {
  /** The wasm database, while it is open. */
  database(): unknown;
  /** Runs one step against the database, as a request does, and delivers what it caused. */
  run<T>(step: () => T): T;
  /** Sends an event to every session. */
  broadcast(event: EngineEvent): void;
  /** Node's WebSocket (`node-socket.ts`); without it, the browser's. */
  openSocket?: OpenSocket | undefined;
}

/** The longest a timer waits before the driver checks the host again. */
const MAX_TIMER = 2 ** 31 - 1;

/** The default of `transferTimeout`, as the host has it: 5 minutes. */
const DEFAULT_TRANSFER_TIMEOUT = 300_000;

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
  readonly #blobs: BlobClient;

  constructor(sync: WasmSync, wire: SyncWire, host: DriverHost) {
    this.#sync = sync;
    // A copy of the wrapping key, which is zeroed once used; the app's own stays as it gave it.
    this.#wire = { ...wire, keyWrap: wire.keyWrap && new Uint8Array(wire.keyWrap) };
    this.#host = host;
    this.#appToken = wire.appToken;
    const transferTimeout = wire.options?.transferTimeout;
    this.#blobs = new BlobClient({
      relay: wire.relay,
      appToken: () => this.#appToken,
      sessionToken: () => (this.#stopped ? undefined : this.#sync.sessionToken()),
      signal: this.#aborts.signal,
      transferTimeout:
        typeof transferTimeout === "number" ? transferTimeout : DEFAULT_TRANSFER_TIMEOUT,
    });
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

  /**
   * Stops everything: the database is closing. The writes still gathered go first, if they can
   * be sent now; the socket sends what it was given before it closes. Others wait in the
   * database for the next open.
   */
  close(): void {
    if (this.#sync.running) {
      try {
        this.#host.run(() => this.#sync.flush(this.#host.database(), Date.now()));
      } catch {
        // They stay in the database, and closing goes on.
      }
    }
    this.#stopped = true;
    this.#aborts.abort();
    this.#clearTimer();
    this.#dropSocket();
    this.#sync.free();
  }

  /** The app wrote to the database: its new transactions go to sync. */
  localWrites(): void {
    if (!this.#sync.running) return;
    this.#call((db, now) => this.#sync.localWrites(db, now));
  }

  /** A read of an attachment asked for its content: its download starts now. */
  transfer(): void {
    if (!this.#sync.running) return;
    this.#call((db, now) => this.#sync.transfer(db, now));
  }

  /** Whether sync is on its way to the relay: it runs, and has not failed to reach it. */
  get connecting(): boolean {
    const status = this.#sync.running
      ? (this.#sync.status() as { state?: string } | undefined)
      : undefined;
    return status?.state === "connecting" || status?.state === "joining";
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
        this.#startNew();
        return { recoveryWords: words };
      }
      case "startOver": {
        const options = { ...(args[0] as object), origin: this.#wire.relay };
        const made = this.#step(() =>
          this.#sync.startOver(
            db(),
            options,
            (done, total) => this.#host.broadcast({ type: "startOverProgress", done, total }),
            now,
          ),
        );
        // The new database is made, but its host failed on the way: it is made again.
        if (this.#sync.broken) this.#remake();
        this.#startNew();
        return made;
      }
      case "forPairing":
        this.#step(() => this.#sync.forPairing(db(), this.#config()));
        this.#after();
        return undefined;
      case "recover": {
        const words = args[0] as string;
        // A recovery that a restart cut off goes on with the words.
        if (this.#needsWords()) return this.#call((d) => this.#sync.sendReset(d, words, now));
        this.#step(() =>
          this.#sync.recover(db(), this.#config(), words, args[1] as string | undefined),
        );
        // The host of a pairing or a recovery that led to nothing is gone, with its socket.
        this.#dropSocket();
        this.#generation++;
        return this.#call((d) => this.#sync.start(d, now));
      }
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
              return this.#sync.removeDevices(
                database,
                args[0] as string[],
                args[1] as boolean,
                now,
              );
            case "leave":
              return this.#sync.leave(database, args[0] as boolean, now);
            case "cancelChange":
              return this.#sync.cancelChange(database, now);
            case "reset":
              return this.#sync.reset(
                database,
                args[0] as string,
                args[1] as string[],
                args[2] as boolean,
                now,
              );
            case "sendReset":
              return this.#sync.sendReset(database, args[0] as string, now);
            case "previewStartOver":
              return this.#sync.previewStartOver(database, args[0] as object);
          }
          throw syncError("invalidValue", `no sync call ${String(call)}`);
        });
    }
  }

  /**
   * Starts the sync of a database just made, at once: an app that turns sync on wants it running.
   * The identity is stored, so the words go back to the app whatever happens: a start that fails
   * is a `syncStartFailed` event, and the app can call `start` again.
   */
  #startNew(): void {
    try {
      this.#step(() => this.#sync.start(this.#host.database(), Date.now()));
    } catch (error) {
      const { code, message } = error as { code?: unknown; message?: unknown };
      this.#host.broadcast({
        type: "syncStartFailed",
        error: { code: String(code ?? "storage"), message: String(message ?? error) },
      });
    } finally {
      this.#after();
    }
  }

  /** Whether a recovery waits for the recovery words. */
  #needsWords(): boolean {
    if (!this.#sync.running) return false;
    return (this.#sync.status() as { needsWords?: boolean } | undefined)?.needsWords === true;
  }

  /** What `create`, `forPairing`, `recover` and `resume` take, the transport's functions included. */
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

  /** Drops the host, its socket, and the answers still to come for it. */
  #dropHost(): void {
    this.#dropSocket();
    this.#sync.dropHost();
    this.#generation++;
  }

  /** Drops a broken host and resumes it from the database file. */
  #remake(): void {
    this.#dropHost();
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
    let over = false;
    for (const update of this.#sync.takeUpdates()) {
      const { type, ...data } = update as { type: string; kind?: string };
      const event =
        type === "pairing" || type === "recovery"
          ? { type, ...data }
          : type === "identityNeeded"
            ? { type: "syncIdentityNeeded" }
            : type === "joinFailed"
              ? { type: "syncJoinFailed", ...data }
              : type === "attachmentDownloaded"
                ? { type, ...data }
                : undefined;
      if (event) this.#host.broadcast(event as EngineEvent);
      over ||= type === "recovery" && data.kind !== "joining";
    }
    // A recovery that found no database leaves nothing: the host goes too, or it would connect
    // again for nothing.
    if (over) {
      this.#dropHost();
      this.#clearTimer();
      return;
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

  #clearTimer(): void {
    if (this.#timer !== undefined) clearTimeout(this.#timer);
    this.#timer = undefined;
  }

  #schedule(): void {
    this.#clearTimer();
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
      // message is copied into the engine, and sync connects again later. In Node the socket
      // itself ended it before; a browser has the message in memory by now, and cannot be told
      // a limit.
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
    const open = this.#host.openSocket;
    return open ? open(url, this.#appToken, MAX_MESSAGE_BYTES) : new WebSocket(url);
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
    const answer = await this.#blobs.run(request);
    // A host made since does not know this request: its ids start again.
    if (generation !== this.#generation) return;
    this.#safely((db, now) => this.#sync.blobAnswer(db, request.id, answer, now));
  }
}
