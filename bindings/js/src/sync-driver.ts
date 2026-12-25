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
import type { EngineEvent, SyncCall, SyncChoice, SyncWire } from "./protocol.ts";
import type { SyncStatus } from "./sync.ts";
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
  /** Answers an `admissionNeeded` update: the token, or `undefined` when the app has none. */
  giveAdmission(db: unknown, syncId: string, token: Uint8Array | undefined, now: number): void;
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
  /** What the app chose while another tab held the database. */
  choice?: SyncChoice | undefined;
  /** The app chose: `choice` is what the next tab that holds the database goes on with. */
  chosen?(choice: SyncChoice): void;
}

/** The longest a timer waits before the driver checks the host again. */
const MAX_TIMER = 2 ** 31 - 1;

/** The default of `transferTimeout`, as the host has it: 5 minutes. */
const DEFAULT_TRANSFER_TIMEOUT = 300_000;

/** The largest message the relay sends (`spec/sync.md` section 14): 6 MiB. */
const MAX_MESSAGE_BYTES = 6 * 1024 * 1024;

/** The waits before a host that could not be made again is tried again: `reconnect`'s defaults. */
const REMAKE_WAIT = { first: 1_000, max: 60_000 };

/** The status of a host that never gave one. */
const NO_STATUS: SyncStatus = {
  state: "off",
  pendingUp: 0,
  pendingDown: 0,
  pendingEntries: 0,
  pendingAttachments: { streams: 0, bytes: 0 },
  change: null,
  needsWords: false,
  snapshot: null,
  waitingFor: { transactions: 0, deviceIds: [] },
  lastExchange: null,
  error: null,
  notices: [],
  devices: [],
};

/** The error of a sync call that the driver cannot make. */
function syncError(code: string, message: string): ErrorData {
  return { code, message };
}

/** What a sync step threw, as an error the app gets. */
function errorData(error: unknown): ErrorData {
  const { code, message } = error as { code?: unknown; message?: unknown };
  return { code: String(code ?? "storage"), message: String(message ?? error) };
}

/** Whether `error` may pass, such as a full disk: wrong options or a missing key do not. */
function mayPass(error: unknown): boolean {
  const code = (error as { code?: unknown } | undefined)?.code;
  return code === "storage" || code === "storageFull";
}

/** The calls that need no host while a broken one cannot be made again. */
const NEED_NO_HOST: ReadonlySet<SyncCall> = new Set([
  "status",
  "stop",
  "setAppToken",
  "giveAdmission",
]);

export class SyncDriver {
  readonly #sync: WasmSync;
  readonly #wire: SyncWire;
  readonly #host: DriverHost;
  /** What the app chose by its calls, here or in the tab that held the database before. */
  #choice: SyncChoice;
  #socket: WebSocket | undefined;
  #timer: ReturnType<typeof setTimeout> | undefined;
  /** The status last sent, as JSON, to send only changes. */
  #lastStatus = "";
  /** The broken host could not be made again: why, how often, and when it is tried again. */
  #failed: { error: ErrorData; times: number; retryAt: number } | undefined;
  /** Why sync cannot run while the database is open, whatever is tried: each call gives it. */
  #unusable: { error: unknown } | undefined;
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
    this.#choice = host.choice ?? { version: 0 };
    const transferTimeout = wire.options?.transferTimeout;
    this.#blobs = new BlobClient({
      relay: wire.relay,
      appToken: () => this.#appToken(),
      sessionToken: () => (this.#stopped ? undefined : this.#sync.sessionToken()),
      signal: this.#aborts.signal,
      transferTimeout:
        typeof transferTimeout === "number" ? transferTimeout : DEFAULT_TRANSFER_TIMEOUT,
    });
  }

  /** Whether the app wants sync on: as it last chose, else as the option `start` says. */
  #isWanted(): boolean {
    return this.#choice.start ?? this.#wire.start !== false;
  }

  /** The app's own sign-in token, sent with the WebSocket upgrade and each blob request. */
  #appToken(): string | undefined {
    return this.#choice.appToken ? this.#choice.appToken.token : this.#wire.appToken;
  }

  /** The app chose: it holds for this driver's next host, and for the next tab's driver. */
  #choose(choice: Partial<SyncChoice>): void {
    this.#choice = { ...this.#choice, ...choice, version: this.#choice.version + 1 };
    this.#host.chosen?.(this.#choice);
  }

  /**
   * What the app chose in the tab that held the database before. It may arrive once this one has
   * started: a later choice made here counts more.
   */
  adopt(choice: SyncChoice): void {
    if (this.#stopped || choice.version <= this.#choice.version) return;
    const wasWanted = this.#isWanted();
    this.#choice = choice;
    const isWanted = this.#isWanted();
    if (!this.#sync.running || isWanted === wasWanted) return;
    this.#safely((db, now) => (isWanted ? this.#sync.start(db, now) : this.#sync.stop(db, now)));
  }

  /**
   * Resumes the sync of a database that synced before, and starts it unless the app turned it
   * off (`stop`, or `start: false`). Called once the database opens, which it does whatever
   * happens here: an error that may pass is tried again, and another one is given to each call.
   */
  open(): void {
    try {
      this.#resume();
    } catch (error) {
      this.#dropHost();
      if (mayPass(error)) this.#remakeLater(error);
      else this.#unusable = { error };
    }
    this.#after();
  }

  /** Makes the host from the database file, on or off as the app last chose. */
  #resume(): void {
    let synced: boolean;
    try {
      synced = this.#host.run(() => this.#sync.resume(this.#host.database(), this.#config()));
    } finally {
      this.#dropKeyWrap();
    }
    if (synced && this.#isWanted()) {
      this.#host.run(() => this.#sync.start(this.#host.database(), Date.now()));
    }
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
    if (call === "start" || call === "stop") {
      // Kept even if the call fails: a host made again does what the app asked for last.
      if (this.#sync.running || this.#failed || this.#unusable) {
        this.#choose({ start: call === "start" });
      }
    }
    if (this.#unusable) {
      // Sync is off as it is.
      if (call === "stop") return undefined;
      throw this.#unusable.error;
    }
    if (this.#failed && !NEED_NO_HOST.has(call)) this.#remakeNow();
    switch (call) {
      case "create": {
        this.#refuseTwoAdmissions(args[0]);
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
        this.#refuseTwoAdmissions((args[0] as { admission?: unknown }).admission);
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
        if (this.#sync.broken) {
          // The last status was the old database's.
          this.#lastStatus = "";
          this.#remake();
        }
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
        this.#choose({ start: true });
        return this.#call((d) => this.#sync.start(d, now));
      }
      case "stop":
        if (this.#failed) {
          this.#sendStatus(this.#failedStatus(this.#failed));
          return undefined;
        }
        return this.#call((d) => this.#sync.stop(d, now));
      case "status":
        if (this.#failed) return this.#failedStatus(this.#failed);
        return this.#sync.running ? this.#sync.status() : undefined;
      case "fingerprint":
        return this.#sync.running ? this.#sync.fingerprint() : undefined;
      case "syncId":
        return this.#sync.running ? this.#sync.syncId() : undefined;
      case "setAppToken":
        this.#choose({ appToken: { token: args[0] as string | undefined } });
        return undefined;
      case "giveAdmission":
        // A host that is gone asks again once it is made again.
        if (!this.#sync.running) return undefined;
        return this.#call((d) =>
          this.#sync.giveAdmission(d, args[0] as string, args[1] as Uint8Array | undefined, now),
        );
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
          this.#choose({ start: true });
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
    this.#choose({ start: true });
    try {
      if (this.#failed) throw this.#failed.error;
      this.#step(() => this.#sync.start(this.#host.database(), Date.now()));
    } catch (error) {
      this.#host.broadcast({ type: "syncStartFailed", error: errorData(error) });
    } finally {
      this.#after();
    }
  }

  /** The option `admissionToken` and a fixed `admission` exclude each other. */
  #refuseTwoAdmissions(admission: unknown): void {
    if (admission !== undefined && this.#wire.options?.askAdmission) {
      throw syncError(
        "invalidValue",
        "give `admission` or the option `admissionToken` of `sync`, not both",
      );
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

  /**
   * Drops a broken host and resumes it from the database file, on or off as the app last chose.
   * When that fails, sync waits: the status says so, with the error and when it is tried again.
   */
  #remake(): void {
    this.#dropHost();
    this.#clearTimer();
    try {
      this.#resume();
      // A database that turns out never to have synced has no status to follow the error.
      if (this.#failed && !this.#sync.running) this.#sendStatus(NO_STATUS);
      this.#failed = undefined;
    } catch (error) {
      this.#dropHost();
      this.#remakeLater(error);
    }
  }

  /** The host could not be made again: it is tried again after a wait, longer each time. */
  #remakeLater(error: unknown): void {
    const times = (this.#failed?.times ?? 0) + 1;
    const { first, max } = {
      ...REMAKE_WAIT,
      ...(this.#wire.options?.reconnect as Partial<typeof REMAKE_WAIT> | undefined),
    };
    const wait = Math.min(first * 2 ** (times - 1), max, MAX_TIMER);
    this.#failed = { error: errorData(error), times, retryAt: Date.now() + wait };
    this.#sendStatus(this.#failedStatus(this.#failed));
    this.#wakeIn(wait, () => {
      this.#remake();
      this.#after();
    });
  }

  /** A call of the app needs the host that could not be made again: it is tried again now. */
  #remakeNow(): void {
    this.#remake();
    this.#after();
    if (this.#failed) throw this.#failed.error;
  }

  /** The status while there is no host: the last one it gave, with why it is gone. */
  #failedStatus({ error, retryAt }: { error: ErrorData; retryAt: number }): SyncStatus {
    const last = this.#lastStatus ? (JSON.parse(this.#lastStatus) as SyncStatus) : NO_STATUS;
    return {
      ...last,
      state: this.#isWanted() ? "waiting" : "off",
      error: { name: error.code, relayCode: null, retryAt },
    };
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
            : type === "admissionNeeded"
              ? { type, ...data }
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
    if (status !== undefined) this.#sendStatus(status as object);
    this.#schedule();
  }

  /** Sends `status` to the sessions, if it changed. */
  #sendStatus(status: object): void {
    const json = JSON.stringify(status);
    if (json === this.#lastStatus) return;
    this.#lastStatus = json;
    this.#host.broadcast({ type: "syncStatus", ...status } as EngineEvent);
  }

  #clearTimer(): void {
    if (this.#timer !== undefined) clearTimeout(this.#timer);
    this.#timer = undefined;
  }

  #schedule(): void {
    this.#clearTimer();
    const at = this.#sync.wakesAt();
    if (at === undefined || this.#stopped) return;
    this.#wakeIn(Math.min(Math.max(0, at - Date.now()), MAX_TIMER), () => {
      this.#safely((db, now) => {
        // A timer set to the longest wait only checks the host again.
        if (now >= at) this.#sync.tick(db, now);
      });
    });
  }

  /** Sets the one timer: `wake` runs after `wait` milliseconds. */
  #wakeIn(wait: number, wake: () => void): void {
    this.#clearTimer();
    this.#timer = setTimeout(() => {
      this.#timer = undefined;
      wake();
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
    return open ? open(url, this.#appToken(), MAX_MESSAGE_BYTES) : new WebSocket(url);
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
