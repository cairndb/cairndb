/**
 * The dedicated Worker of one database in one tab.
 *
 * Only one Worker at a time can hold a database's files in OPFS, so the tabs of a site share it:
 *
 * - **One leader.** Each tab's Worker asks for the Web Lock `cairndb:<name>`. The one that holds
 *   it is the leader: it opens the database and serves every tab.
 * - **Followers forward.** The other tabs send their requests to the leader on the
 *   BroadcastChannel `cairndb:<name>`, and receive replies and live updates on it.
 * - **Hand-over.** When the leader's tab closes, the browser gives the lock to a waiting tab. It
 *   opens the database (waiting while the closed tab's file handles are released), says it leads,
 *   and the other tabs send it again what they had in flight, their schemas and their live
 *   queries.
 * - **Sync goes on as the app last chose.** The leader tells every tab what `stop`, `start` and
 *   `setAppToken` last asked for (`syncChoice`), also a tab that says hello later, so that the
 *   next leader goes on with it. The app token stays in the tabs' memory.
 * - **Leaving.** A browser may keep the locks of a Worker for seconds after its page has gone, so
 *   the page says when it goes for good (`pageGone`, `page-leaving.ts`): the Worker closes the
 *   database and lets its locks go at once. A Worker ended with no such word, as in a crash,
 *   keeps them until the browser lets them go.
 * - **Fair turns.** The leader serves the other tabs' requests one per task, so that its own
 *   tab's requests are not held back while other tabs keep it busy.
 * - **No write twice.** A forwarded write carries a request id, which the leader stores with the
 *   transaction (`crates/cairndb-wasm/src/platform.rs`). A write sent again after a hand-over is
 *   answered from that record if it was already stored.
 *
 * A database in memory is this tab's alone: no lock, no channel.
 *
 * **Names.** The database's Web Lock and channel are `cairndb:<name>`, its files are in the OPFS
 * folder `cairndb/<name>`. With another `folder`, they are `cairndb:<folder>/<name>` and
 * `<folder>/<name>`, so the databases of two folders never share a lock.
 *
 * **Sessions.** Each tab's Worker holds the Web Lock `cairndb:<name>:tab:<id>` while it lives,
 * and takes it before it says hello: the leader watches that lock to learn when the tab closes,
 * so it must be held before the leader can see the tab.
 *
 * **Deleting.** A tab deletes the database only when it leads and no other tab holds its tab
 * lock. While that is not so, it asks who has the database open (`whoIsOpen`): a tab that
 * answers makes the delete fail with `databaseLocked` at once. A tab that has just closed gives
 * no answer, and the delete waits for its locks to go, up to `wait`. Until the delete goes ahead
 * or is given up, its tab answers no hello: a tab that says hello then makes it fail with
 * `databaseLocked` too, and is answered after that. The leader deletes the files through the
 * core, then removes the database's OPFS directory. A database that is not open is deleted by a
 * Worker of its own (`kind: "delete"`), which takes the database's lock only if it is free.
 *
 * **Encryption.** With `encryption`, the Worker loads the encryption build instead of the default
 * one, and unlocks the key file before the database opens (`encryption-unlock.ts`): the ways in
 * the app's order, the challenges and the key store asked of the page, which holds the app's
 * functions (`ask`, answered with `answer`). The leader reads the key file itself. A tab that
 * does not lead asks the leader for the key file's bytes (`keyFile`) and checks its own ways
 * against them before its open succeeds, so a wrong secret fails that tab's open at once, and a
 * tab given no `encryption` for an encrypted database (or `encryption` for a plain one) fails
 * too. This keeps every tab's options consistent; it is not access control, since any code on
 * the site's origin can use the database. What unlocked the key file stays in this Worker (in
 * the wasm build's memory, as a number): if this tab takes over later, it opens with it and asks
 * nothing again.
 * The copies that turn encryption on or off and change the key run in a Worker of their own
 * (`kind: "changeFiles"`), for a database no tab has open.
 */

import { type KeyGenerator, loadFunctions, loadKeyGenerator } from "./app-functions.ts";
import { DEFAULT_LEADER_WAIT, requestTimedOut } from "./deadline.ts";
import { deviceKeyWrap } from "./device-key-wrap.ts";
import type { EncryptionData, EncryptionWire } from "./encryption-data.ts";
import { type Ask, unlockExisting, waysForNew, waysForOpen } from "./encryption-unlock.ts";
import { Engine, type MigrationFunction, type RuleFunction } from "./engine.ts";
import { type ErrorData, toErrorData } from "./errors.ts";
import { Handover } from "./handover.ts";
import type { EngineEvent, PlaceOptions, Request, SyncChoice } from "./protocol.ts";
import {
  buildFor,
  checkEncryptionBuild,
  importGlue,
  type WasmModule,
  wasmFileUrl,
} from "./wasm.ts";
import type { FromWorker, LogSettings, ToWorker, WorkerLocation } from "./worker-messages.ts";

/** What the tabs' Workers send each other on the channel. */
type Peer =
  | { type: "hello"; from: string }
  | { type: "leader"; from: string; syncChoice: SyncChoice | undefined }
  /** The leader's app chose about sync. */
  | { type: "syncChoice"; choice: SyncChoice }
  | { type: "request"; from: string; id: string; request: Request }
  | { type: "reply"; to: string; id: string; ok: true; value: unknown }
  | { type: "reply"; to: string; id: string; ok: false; error: ErrorData }
  | { type: "event"; to: string; event: EngineEvent }
  | { type: "closed"; from: string }
  /** Asked before a delete; each tab that has the database open answers `open`. */
  | { type: "whoIsOpen"; from: string }
  | { type: "open"; to: string };

/** The parts of a dedicated Worker's global scope used here. */
interface WorkerScope {
  postMessage(message: FromWorker): void;
  onmessage: ((event: MessageEvent<ToWorker>) => void) | null;
}

const scope = globalThis as unknown as WorkerScope;
const tab = crypto.randomUUID();

/** The database file and the write-number record in the database's OPFS directory. */
const DATABASE_FILE = "/database.sqlite";
const RECORD_FILE = "/device.sqlite";
/** The OPFS folder of the databases when the app gives no `folder`. */
const DEFAULT_FOLDER = "cairndb";

/** The OPFS directory of database `name`. */
function directoryOf(place: { folder?: string | undefined }, name: string): string {
  return `${place.folder ?? DEFAULT_FOLDER}/${name}`;
}

/** The name of database `name`'s Web Lock and channel, and the start of its tabs' locks. */
function lockName(place: { folder?: string | undefined }, name: string): string {
  const folder = place.folder ?? DEFAULT_FOLDER;
  return folder === DEFAULT_FOLDER ? `cairndb:${name}` : `cairndb:${folder}/${name}`;
}

/** Installs the OPFS file system on database `name`'s directory, tried as `opfsRetry` says. */
function installOpfs(place: PlaceOptions, name: string): Promise<number> {
  const { opfsRetry } = place;
  return wasm.installOpfs(directoryOf(place, name), opfsRetry?.tries, opfsRetry?.delay);
}

let options: (ToWorker & { kind: "init" })["options"];
let wasm: WasmModule;
let rules: Record<string, RuleFunction> | undefined;
/** The app's `keyGenerator`, imported from its module. */
let keyGenerator: KeyGenerator | undefined;
let migrations: Record<string, MigrationFunction> | undefined;
let channel: BroadcastChannel | undefined;
let engine: Engine | undefined;
/** Set when this tab could not open the database as leader; every request fails with it. */
let fatal: ErrorData | undefined;
/** The tab that leads, as far as this tab knows. */
let leader: string | undefined;
/** Settles once this tab leads, or could not open the database as leader (`fatal`). */
let leadEnded: () => void = () => {};
const leadSettled = new Promise<void>((resolve) => {
  leadEnded = resolve;
});
let releaseLock: (() => void) | undefined;
/** Releases this tab's own lock, which tells the leader this tab has gone. */
let releaseTabLock: (() => void) | undefined;
let closing = false;
/** Aborted when this tab closes: a lock it still waits for would go to a Worker that is gone. */
const locksWanted = new AbortController();
/** Set while this tab waits to delete the database; aborted with the error that refuses it. */
let deleting: AbortController | undefined;

/** This tab's last `schemas` request, sent again to each new leader. */
let schemasRequest: Request | undefined;
/** This tab's live queries, started again with each new leader. */
const subscriptions = new Map<number, Request>();
/** The last result the page got of each live query, to compare after a change of leader. */
const handover = new Handover((before, after) => wasm.liveChanges(before, after));
/** What the app last chose about sync, in any tab, since a tab opened the database. */
let syncChoice: SyncChoice | undefined;
/** Requests forwarded to the leader and not answered yet, by request id. */
const inFlight = new Map<
  string,
  { request: Request; resolve: (value: unknown) => void; reject: (error: ErrorData) => void }
>();
let nextRequest = 1;
/** Sessions of other tabs the leader watches, to forget them when their tab closes. */
const watched = new Set<string>();

function post(message: FromWorker): void {
  scope.postMessage(message);
}

/** The page's answers this Worker waits for, by number. */
const answersWaited = new Map<
  number,
  { resolve: (value: Uint8Array | undefined) => void; reject: (error: ErrorData) => void }
>();
let nextQuestion = 1;

/** Asks the page, which holds the app's functions, about a way to unlock `side`. */
function askPage(side: "open" | "from" | "to"): Ask {
  return (request) => {
    // Closed while it opened: a page that is gone answers nothing.
    if (closing) return Promise.reject(fatal);
    const id = nextQuestion++;
    return new Promise((resolve, reject) => {
      answersWaited.set(id, { resolve, reject });
      post({ kind: "ask", id, side, request });
    });
  };
}

/**
 * The encryption to open with, once the key file is unlocked: by this tab's own ways, or a
 * number given by `unlockKeyFile` (kept in the wasm build).
 */
let unlocked: EncryptionWire | undefined;
/** The handle of the key that seals the sync device keys, while this tab leads. */
let syncKeyWrap: { free(): void } | undefined;

/**
 * The encryption to open or copy the database at `DATABASE_FILE` with: its key file read and
 * unlocked by `data`'s ways, or, for a database not made yet, the ways its key file is made with.
 */
async function unlockFile(
  data: EncryptionData,
  side: "open" | "from" | "to",
): Promise<EncryptionWire> {
  // biome-ignore lint/style/noNonNullAssertion: the encryption build has it
  const at = wasm.keyFileForOpen!(DATABASE_FILE);
  // The source of a change must exist: refused before the page is asked anything.
  return waysForOpen(data, at, askPage(side), wasm, side === "from");
}

/** Settles once this tab can serve its page: it leads, or the leader let it in. */
let openedNow: () => void = () => {};
let openFailed: (error: ErrorData) => void = () => {};
const opened = new Promise<void>((resolve, reject) => {
  openedNow = resolve;
  openFailed = reject;
});
/** Whether this tab has checked its `encryption` against the leader's key file. */
let checked = false;
/** The check of this tab's `encryption` while it runs. */
let checking: Promise<void> | undefined;
/** The error with which a key file request ends when this tab takes over meanwhile. */
const TOOK_OVER = "cairndb:tookOver";

/**
 * As a tab that does not lead: asks the leader for the key file and checks this tab's own
 * `encryption` against it, before the page can use the database.
 */
async function checkWithLeader(): Promise<void> {
  let keyFile: Uint8Array | undefined;
  try {
    keyFile = ((await forward({ op: "keyFile" })) as Uint8Array | null) ?? undefined;
  } catch (error) {
    // This tab leads now, and unlocked the key file itself.
    if ((error as ErrorData)?.code === TOOK_OVER) return;
    throw error;
  }
  const data = options.encryption;
  if (!data) {
    if (keyFile !== undefined) {
      throw {
        code: "invalidValue",
        message:
          "the database is encrypted: open it with `encryption`, as the tab that holds it did",
      };
    }
  } else if (keyFile === undefined) {
    throw {
      code: "invalidValue",
      message:
        "the database is not encrypted: open it without `encryption`, or turn encryption on with `encryptDatabase` once no tab has it open",
    };
  } else {
    unlocked = { unlocked: await unlockExisting(data, keyFile, askPage("open"), wasm) };
  }
  checked = true;
  openedNow();
}

/**
 * Loads the wasm build: the encryption build if `encryption` is given (its wasm file where
 * `encryption` says), the default otherwise (its wasm file from `wasmUrl` if the app gives one).
 */
async function loadWasm(
  build: EncryptionData["build"] | undefined,
  wasmUrl: string | undefined,
): Promise<WasmModule> {
  const module = await importGlue(build?.glue);
  const file = build ? build.wasm : (wasmUrl ?? wasmFileUrl);
  const exports = await module.default({ module_or_path: file });
  if (build) checkEncryptionBuild(exports, String(file));
  return module;
}

/** The log settings of a call with no database open, its entries posted to the page. */
function logTo(log: LogSettings | undefined) {
  return log && { ...log, notify: (event: EngineEvent) => post({ kind: "event", event }) };
}

/**
 * Gives an engine event to the page: after a change of leader, as the changes from the last
 * result given (`handover.ts`). A result that cannot be compared ends its live query.
 */
function postEvent(event: EngineEvent): void {
  let given: EngineEvent | undefined;
  try {
    given = handover.filter(event);
  } catch (error) {
    if (event.type !== "live") throw error;
    subscriptions.delete(event.subscription);
    handover.stopped(event.subscription);
    given = { type: "ended", subscription: event.subscription, error: toErrorData(error) };
    // The leader stops running it too.
    const stop: Request = { op: "unsubscribe", subscription: event.subscription };
    try {
      if (engine) serve(tab, stop);
      else forward(stop).catch(() => {});
    } catch {
      // The database is closing: the query ends with it.
    }
  }
  if (given) post({ kind: "event", event: given });
}

function send(message: Peer): void {
  channel?.postMessage(message);
}

/** As leader: tells the other tabs that this one leads. */
function sayLeader(): void {
  send({ type: "leader", from: tab, syncChoice });
}

/**
 * Another tab told what the app chose about sync. It may arrive once this tab has taken over from
 * that one: the engine then follows it, unless the app chose again here.
 */
function learnSyncChoice(choice: SyncChoice | undefined): void {
  if (!choice || choice.version <= (syncChoice?.version ?? 0)) return;
  syncChoice = choice;
  engine?.adoptSyncChoice(choice);
}

/** Delivers an engine event to the session it concerns. */
function emit(session: string, event: EngineEvent): void {
  if (session === tab) postEvent(event);
  else send({ type: "event", to: session, event });
}

/** As leader: when another tab's Worker ends, forget its live queries. */
function watch(session: string): void {
  if (session === tab || watched.has(session) || !navigator.locks) return;
  watched.add(session);
  if (watched.size === 1) post({ kind: "shared", shared: true });
  navigator.locks
    .request(
      `${lockName(options, options.name)}:tab:${session}`,
      { signal: locksWanted.signal },
      () => {
        watched.delete(session);
        if (watched.size === 0) post({ kind: "shared", shared: false });
        forgetSession(session);
      },
    )
    .catch(() => {});
}

/**
 * As leader: forgets a tab that closed. Its requests still queued are dropped, and any that
 * arrive later are ignored, so that none brings back a live query of a tab that is gone. Its
 * writes are still served: an app may write as its page goes.
 */
function forgetSession(session: string): void {
  closedSessions.add(session);
  for (let i = peerRequests.length - 1; i >= 0; i--) {
    const queued = peerRequests[i];
    if (queued?.from === session && queued.request.op !== "write") peerRequests.splice(i, 1);
  }
  engine?.dropSession(session);
}

/** Runs a request as leader. */
function serve(session: string, request: Request): unknown {
  if (!engine) throw fatal ?? { code: "databaseClosed", message: "the database is closed" };
  if (request.op === "keyFile") {
    // Answered from this tab's own options: a key file beside a database this tab opened
    // without encryption is not its (a creation that did not finish, section 5.7).
    if (options.storage === "memory" || !options.encryption) return null;
    return wasm.readKeyFile(DATABASE_FILE) ?? null;
  }
  return engine.handle(session, request);
}

/**
 * Sends a request to the leader; resolves with its reply. With `timeout`, a request with no reply
 * in time fails and is forgotten, so that it is not sent again to a later leader; the page's
 * call has failed with the same time limit already. The key file asked while opening is not
 * timed here: the page's time limit for opening ends this Worker.
 */
function forward(request: Request): Promise<unknown> {
  const id = `${tab}:${nextRequest++}`;
  // A write carries its request id, so that it is stored once even if it is sent twice.
  const sent: Request = request.op === "write" ? { ...request, request: id } : request;
  return new Promise((resolve, reject) => {
    let timer: ReturnType<typeof setTimeout> | undefined;
    const settled =
      <T>(settle: (value: T) => void) =>
      (value: T) => {
        clearTimeout(timer);
        settle(value);
      };
    inFlight.set(id, { request: sent, resolve: settled(resolve), reject: settled(reject) });
    const { timeout } = options;
    if (timeout !== undefined && request.op !== "keyFile") {
      timer = setTimeout(() => {
        if (!inFlight.delete(id)) return;
        reject(requestTimedOut(timeout));
      }, timeout);
    }
    if (leader !== undefined) send({ type: "request", from: tab, id, request: sent });
  });
}

/** Keeps what a new leader must be told again: schemas and live queries. */
function remember(request: Request): void {
  if (request.op === "schemas") schemasRequest = request;
  else if (request.op === "subscribe") {
    subscriptions.set(request.subscription, request);
    handover.started(request.subscription);
  } else if (request.op === "unsubscribe") {
    subscriptions.delete(request.subscription);
    handover.stopped(request.subscription);
  }
}

function databaseLocked(): ErrorData {
  return { code: "databaseLocked", message: "the database is open in another tab" };
}

/** Whether the OPFS directory of database `name` exists; it is not made if not. */
async function directoryExists(
  place: { folder?: string | undefined },
  name: string,
): Promise<boolean> {
  try {
    let parent = await navigator.storage.getDirectory();
    for (const folder of [...(place.folder ?? DEFAULT_FOLDER).split("/"), name]) {
      parent = await parent.getDirectoryHandle(folder);
    }
    return true;
  } catch {
    return false;
  }
}

/** What the OPFS pool keeps in a database's folder. */
const POOL_ENTRIES = [".opaque", ".lock"];

/** Removes the OPFS directory of database `name`, with the pool's files. */
async function removeDirectory(
  place: { folder?: string | undefined },
  name: string,
): Promise<void> {
  try {
    let parent = await navigator.storage.getDirectory();
    for (const folder of (place.folder ?? DEFAULT_FOLDER).split("/")) {
      parent = await parent.getDirectoryHandle(folder);
    }
    // Only what the pool made (its `.opaque` folder of files and its `.lock` file), then the
    // database's folder if that is empty now. Anything else in it (another folder's databases,
    // the app's files) is kept.
    const own = await parent.getDirectoryHandle(name);
    for (const entry of POOL_ENTRIES) {
      await own.removeEntry(entry, { recursive: true }).catch(() => {});
    }
    await parent.removeEntry(name);
  } catch {
    // The core has removed the database's files already; an empty pool or folder left behind
    // holds no data, and opening the name again reuses it.
  }
}

/**
 * Waits until this tab leads and no other tab holds its tab lock; calls `ask` each time there is
 * another tab to wait for. Rejects when `stop` aborts, or if this tab cannot open the database as
 * leader.
 */
async function aloneWithDatabase(ask: () => void, stop: AbortSignal): Promise<void> {
  if (!engine) {
    // Another tab leads, or the one that led has closed and this tab is about to take over.
    ask();
    await new Promise<void>((resolve, reject) => {
      stop.addEventListener("abort", () => reject(stop.reason), { once: true });
      leadSettled.then(resolve);
    });
    if (fatal) throw fatal;
  }
  const prefix = `${lockName(options, options.name)}:tab:`;
  const own = `${prefix}${tab}`;
  for (;;) {
    const { held } = await navigator.locks.query();
    stop.throwIfAborted();
    const others = (held ?? []).flatMap(({ name }) =>
      name?.startsWith(prefix) && name !== own ? [name] : [],
    );
    if (others.length === 0) return;
    ask();
    // Each is granted once its tab is gone.
    for (const name of others) await navigator.locks.request(name, { signal: stop }, () => {});
  }
}

/**
 * Deletes the database this tab holds, if no other tab has it open. A tab that has just closed
 * may still hold its locks for a moment, so locks alone do not refuse the delete: the other tabs
 * are asked. One that has the database open answers, which refuses at once; one that has closed
 * does not, and its locks go. Only a tab that does neither, such as a frozen one, takes `wait`.
 */
async function deleteHeld(request: Request & { op: "deleteDatabase" }): Promise<void> {
  if (options.storage === "memory") {
    serve(tab, request);
    return;
  }
  // A second delete while one waits is refused.
  if (deleting) throw databaseLocked();
  const stop = new AbortController();
  // No tab may join meanwhile: a hello now refuses the delete (`onPeer`).
  deleting = stop;
  let timer: ReturnType<typeof setTimeout> | undefined;
  // The time runs from the first question, so a tab that is alone deletes with any `wait`.
  const ask = () => {
    send({ type: "whoIsOpen", from: tab });
    timer ??= setTimeout(
      () =>
        stop.abort({
          code: "databaseLocked",
          message:
            "another tab may have the database open: it did not answer in time (`wait`); try again, or close the site's other tabs",
        }),
      request.wait ?? DEFAULT_LEADER_WAIT,
    );
  };
  try {
    await aloneWithDatabase(ask, stop.signal);
  } catch (error) {
    // A tab that said hello meanwhile learns who leads now.
    if (engine) sayLeader();
    throw stop.signal.aborted ? stop.signal.reason : error;
  } finally {
    clearTimeout(timer);
    deleting = undefined;
  }
  let failure: unknown;
  try {
    serve(tab, request);
  } catch (error) {
    failure = error;
  }
  // Deleted or not, the engine has closed the database: this tab gives it up.
  engine = undefined;
  fatal = failure
    ? {
        code: "storage",
        message: `the database is closed; deleting it failed (${toErrorData(failure).message}): finish with the deleteDatabase function of \`cairndb\`, given the options it was opened with`,
      }
    : { code: "databaseClosed", message: "the database was deleted" };
  releaseFiles();
  if (!failure) await removeDirectory(options, options.name);
  releaseLock?.();
  channel?.close();
  channel = undefined;
  if (failure) throw failure;
}

/** Releases the OPFS files. A failure leaves nothing to undo: the database is closed already. */
function releaseFiles(): void {
  try {
    wasm.releaseOpfs();
  } catch {
    // Nothing more to release.
  }
}

/**
 * The error for a request that must not go to a new leader: an export would repeat chunks the
 * stream holds already, an import may have been stored by the old leader, and a staged import's
 * pieces wait in the old leader's engine, which no longer serves it.
 */
function notRepeated(request: Request): ErrorData | undefined {
  if (request.op === "export") {
    return {
      code: "storage",
      message: "the tab holding the database closed during the export; export again",
    };
  }
  if (request.op === "import" || request.op === "importFinish") {
    return {
      code: "storage",
      message:
        "the tab holding the database closed during the import; it may have been stored, so check before importing again",
    };
  }
  if (
    request.op === "importBegin" ||
    request.op === "importChunk" ||
    request.op === "importAbort"
  ) {
    return {
      code: "storage",
      message:
        "the tab holding the database closed during the import; nothing was stored, import again",
    };
  }
  return undefined;
}

async function handleLocal(id: number, request: Request): Promise<void> {
  remember(request);
  try {
    if (fatal) throw fatal;
    if (request.op === "deleteDatabase") {
      await deleteHeld(request);
      post({ kind: "response", id, ok: true, value: undefined });
      return;
    }
    const value = engine ? serve(tab, request) : await forward(request);
    post({ kind: "response", id, ok: true, value });
  } catch (error) {
    if (request.op === "subscribe") {
      subscriptions.delete(request.subscription);
      handover.stopped(request.subscription);
    }
    post({ kind: "response", id, ok: false, error: toErrorData(error) });
  }
}

/** A new leader took over: send it again what it must know. */
function followNewLeader(from: string): void {
  // A late message from the tab that held the database before this one took it over.
  if (from === leader || leading) return;
  const first = leader === undefined;
  leader = from;
  // Taken before the schemas and live queries are forwarded below: `forward` sends them at once
  // and adds them to `inFlight`, and sending them a second time would repeat their results.
  const resend = [...inFlight];
  // The schemas and live queries, unless a request in flight carries them already.
  const carried = new Set<Request>(resend.map(([, entry]) => entry.request));
  if (schemasRequest && !carried.has(schemasRequest)) forward(schemasRequest).catch(() => {});
  for (const [subscription, request] of subscriptions) {
    // Still in flight: its first answer is yet to come, so nothing restarts.
    if (carried.has(request)) continue;
    handover.restarted(subscription);
    forward(request).catch((error: unknown) => {
      // The new leader refused the live query: end it, as a failed subscribe would.
      subscriptions.delete(subscription);
      postEvent({ type: "ended", subscription, error: toErrorData(error) });
    });
  }
  // Requests in flight go again, and settle with the new leader's answer.
  for (const [id, entry] of resend) {
    const error = notRepeated(entry.request);
    if (error) {
      inFlight.delete(id);
      entry.reject(error);
    } else {
      send({ type: "request", from: tab, id, request: entry.request });
    }
  }
  if (first && !checked && !engine) {
    checking = checkWithLeader().catch((error: unknown) => {
      fatal = toErrorData(error);
      openFailed(fatal);
    });
  }
}

/**
 * Other tabs' requests not served yet, oldest first. They are served one per task, not as their
 * messages arrive: a browser may run the channel's messages before this tab's own page's, so
 * other tabs that keep the leader busy would hold this tab's own requests back without end.
 */
const peerRequests: (Peer & { type: "request" })[] = [];

/** Tabs that closed: each tab's id is new, so one that closed never comes back. */
const closedSessions = new Set<string>();

/**
 * Sets the next peer request going in a task of its own, queued as the page's messages are;
 * a timer would wait at least 4 ms each time once several follow each other.
 */
const nextPeerRequest = new MessageChannel();
nextPeerRequest.port1.onmessage = () => {
  peerRequestSet = false;
  servePeerRequest();
};
/** Whether a task to serve the next peer request is set going: at most one at a time. */
let peerRequestSet = false;

function setPeerRequestGoing(): void {
  if (peerRequestSet || peerRequests.length === 0) return;
  peerRequestSet = true;
  nextPeerRequest.port2.postMessage(undefined);
}

/** As leader: serves the oldest request of another tab, and sets the next one going. */
function servePeerRequest(): void {
  const message = peerRequests.shift();
  setPeerRequestGoing();
  // No longer leading: the tab sends it again to the new leader.
  if (!message || !engine) return;
  try {
    const value = serve(message.from, message.request);
    send({ type: "reply", to: message.from, id: message.id, ok: true, value });
  } catch (error) {
    send({
      type: "reply",
      to: message.from,
      id: message.id,
      ok: false,
      error: toErrorData(error),
    });
  }
  // The write of a tab that closed made the engine know the tab again.
  if (closedSessions.has(message.from)) engine?.dropSession(message.from);
}

function onPeer(message: Peer): void {
  switch (message.type) {
    case "hello":
      if (deleting) deleting.abort(databaseLocked());
      else if (engine) sayLeader();
      return;
    case "leader":
      learnSyncChoice(message.syncChoice);
      if (message.from !== tab) followNewLeader(message.from);
      return;
    case "syncChoice":
      learnSyncChoice(message.choice);
      return;
    case "request":
      if (!engine) return;
      if (!closedSessions.has(message.from)) watch(message.from);
      else if (message.request.op !== "write") return;
      peerRequests.push(message);
      setPeerRequestGoing();
      return;
    case "reply": {
      if (message.to !== tab) return;
      const entry = inFlight.get(message.id);
      if (!entry) return;
      inFlight.delete(message.id);
      if (message.ok) entry.resolve(message.value);
      else entry.reject(message.error);
      return;
    }
    case "event":
      if (message.to === tab) postEvent(message.event);
      return;
    case "closed":
      forgetSession(message.from);
      return;
    case "whoIsOpen":
      if (!closing) send({ type: "open", to: message.from });
      return;
    case "open":
      if (message.to === tab) deleting?.abort(databaseLocked());
      return;
  }
}

/** Opens the database as leader and serves what this tab had in flight. */
/** Whether this tab holds the database's lock, and leads or is about to. */
let leading = false;

async function lead(): Promise<void> {
  leading = true;
  const memory = options.storage === "memory";
  if (!memory) {
    await installOpfs(options, options.name);
    if (closing) throw fatal;
    wasm.removeTemporaryFiles(DATABASE_FILE);
  }
  // A key file request sent while this tab followed ends: this tab unlocks the key file itself,
  // unless it did already.
  for (const [id, entry] of inFlight) {
    if (entry.request.op !== "keyFile") continue;
    inFlight.delete(id);
    entry.reject({ code: TOOK_OVER, message: "this tab leads now" });
  }
  // A check that already has the key file finishes first, so the page is not asked twice.
  await checking;
  if (fatal) throw fatal;
  if (options.encryption && !unlocked) {
    unlocked = await unlockFile(options.encryption, "open");
    if (unlocked.unlocked === undefined) {
      // A database not made yet: its key file is made now, so that the other tabs can check
      // their `encryption` against it from the start.
      // biome-ignore lint/style/noNonNullAssertion: the encryption build has it
      const made = wasm.createKeyFile!(
        DATABASE_FILE,
        options.name,
        unlocked,
        options.pageSize ?? 4096,
        logTo(options.log),
      );
      unlocked = { unlocked: made };
    }
  }
  const encryption = options.encryption ? unlocked : undefined;
  const Sync = wasm.Sync;
  if (options.sync && !Sync) throw { code: "invalidValue", message: "this wasm build has no sync" };
  // The browser's key for the device keys lives in wasm memory: JS keeps only a handle. With a
  // key of the app's, it only opens what it sealed before the app gave one: none is made then,
  // and a browser that cannot give it is as one that has none.
  const appSeals = options.sync?.keyWrap !== undefined;
  let wrap: object | undefined;
  if (options.sync && !memory && wasm.SyncKeyWrap) {
    const directory = directoryOf(options, options.name);
    const bytes = appSeals
      ? await deviceKeyWrap(directory, false).catch(() => undefined)
      : await deviceKeyWrap(directory, true);
    if (bytes) {
      try {
        syncKeyWrap?.free();
        syncKeyWrap = new wasm.SyncKeyWrap(bytes);
        wrap = syncKeyWrap;
      } finally {
        bytes.fill(0);
      }
    }
  }
  // Nothing below waits: once open, the database is closed by `shutDown`.
  if (closing) throw fatal;
  const sync =
    options.sync && Sync
      ? {
          wire: options.sync,
          makeSync: () => {
            const made = new Sync();
            if (wrap && appSeals) made.setFormerKeyWrap(wrap);
            else if (wrap) made.setKeyWrap(wrap);
            return made;
          },
          choice: () => syncChoice,
          chosen: (choice: SyncChoice) => {
            syncChoice = choice;
            send({ type: "syncChoice", choice });
          },
        }
      : undefined;
  engine = new Engine(
    (config) => new wasm.Db(config),
    {
      name: options.name,
      path: memory ? undefined : DATABASE_FILE,
      recordPath: memory ? undefined : RECORD_FILE,
      test: options.test,
      development: options.development,
      rules,
      migrations,
      keyGenerator,
      functionsBuild: options.functionsBuild,
      batchWrites: options.batchWrites,
      statementCache: options.statementCache,
      durability: options.durability,
      checkpoint: options.checkpoint,
      cacheSize: options.cacheSize,
      pageSize: options.pageSize,
      log: options.log,
      encryption,
      sync,
    },
    emit,
    () => {
      if (!memory) wasm.deleteDatabaseFile(DATABASE_FILE, RECORD_FILE);
    },
  );
  leader = tab;
  leadEnded();
  // This tab's requests that waited for a leader run here now, and settle with their own
  // answer; a write already stored by the previous leader is recognised by its request id.
  const carried = new Set<Request>([...inFlight.values()].map((entry) => entry.request));
  if (schemasRequest && !carried.has(schemasRequest)) {
    try {
      serve(tab, schemasRequest);
    } catch {
      // The request that sent it reported its error when it was first served.
    }
  }
  for (const [subscription, request] of subscriptions) {
    // Still in flight: its first answer is yet to come, so nothing restarts.
    if (carried.has(request)) continue;
    handover.restarted(subscription);
    try {
      serve(tab, request);
    } catch (error) {
      subscriptions.delete(subscription);
      postEvent({ type: "ended", subscription, error: toErrorData(error) });
    }
  }
  for (const [id, entry] of inFlight) {
    inFlight.delete(id);
    const error = notRepeated(entry.request);
    if (error) {
      entry.reject(error);
      continue;
    }
    try {
      entry.resolve(serve(tab, entry.request));
    } catch (error) {
      entry.reject(toErrorData(error));
    }
  }
  sayLeader();
  openedNow();
}

async function init(message: ToWorker & { kind: "init" }): Promise<void> {
  options = message.options;
  wasm = await loadWasm(buildFor(options), options.wasmUrl);
  // Before anything is named after it: the database's OPFS directory, its locks and channel.
  wasm.checkDatabaseName(options.name);
  rules = await loadFunctions<RuleFunction>(options.rules, "rules");
  migrations = await loadFunctions<MigrationFunction>(options.migrations, "migrations");
  keyGenerator = await loadKeyGenerator(options.keyGenerator);
  if (closing) throw fatal;
  if (options.storage === "memory") {
    await lead();
    return;
  }
  // Held off until the page can use the database: as leader, once it is unlocked; otherwise
  // once this tab's `encryption` matches the leader's key file.
  opened.catch(() => {});
  if (!navigator.locks || typeof BroadcastChannel === "undefined") {
    throw { code: "storage", message: "this browser lacks Web Locks or BroadcastChannel" };
  }
  const key = lockName(options, options.name);
  channel = new BroadcastChannel(key);
  channel.onmessage = (event: MessageEvent<Peer>) => onPeer(event.data);
  // Held while this Worker lives, so the leader learns when this tab closes. It is held before
  // the hello: a leader that watched it earlier would take it at once, and drop this tab.
  await new Promise<void>((held, failed) => {
    navigator.locks
      .request(`${key}:tab:${tab}`, () => {
        held();
        return new Promise<void>((resolve) => {
          releaseTabLock = resolve;
        });
      })
      .catch(failed);
  });
  if (closing) {
    releaseTabLock?.();
    throw fatal;
  }
  send({ type: "hello", from: tab });
  navigator.locks
    .request(key, { signal: locksWanted.signal }, async () => {
      if (closing) return;
      try {
        await lead();
      } catch (error) {
        fatal = toErrorData(error);
        leadEnded();
        openFailed(fatal);
        for (const entry of inFlight.values()) entry.reject(fatal);
        inFlight.clear();
        if (closing) {
          // Closed while it opened: what it had taken goes before the lock does.
          releaseFiles();
          forgetKeys();
        }
        return;
      }
      await new Promise<void>((resolve) => {
        releaseLock = resolve;
      });
    })
    .catch(() => {});
  await opened;
}

/** Deletes a database no tab has open: with its lock, if the lock is free. */
async function deleteClosed(target: WorkerLocation): Promise<void> {
  wasm = await loadWasm(undefined, target.wasmUrl);
  wasm.checkDatabaseName(target.name);
  if (target.storage === "memory") return;
  await navigator.locks.request(
    lockName(target, target.name),
    { ifAvailable: true },
    async (lock: Lock | null) => {
      if (!lock) throw { code: "databaseLocked", message: "the database is open in a tab" };
      // Nothing there: nothing to delete, and no folder is made for it.
      if (!(await directoryExists(target, target.name))) return;
      await installOpfs(target, target.name);
      try {
        wasm.deleteDatabaseFile(DATABASE_FILE, RECORD_FILE, logTo(target.log));
      } finally {
        releaseFiles();
      }
      await removeDirectory(target, target.name);
    },
  );
}

/** Turns encryption on or off, or changes the key, of a database no tab has open. */
async function changeClosed(
  target: (ToWorker & { kind: "changeFiles" })["options"],
): Promise<void> {
  const { location, change, from, to } = target;
  wasm = await loadWasm((from ?? to)?.build, location.wasmUrl);
  wasm.checkDatabaseName(location.name);
  if (location.storage === "memory") {
    throw { code: "invalidValue", message: "a database in memory has no files to change" };
  }
  const log = logTo(location.log);
  await navigator.locks.request(
    lockName(location, location.name),
    { ifAvailable: true },
    async (lock: Lock | null) => {
      if (!lock) throw { code: "databaseLocked", message: "the database is open in a tab" };
      await installOpfs(location, location.name);
      try {
        // biome-ignore-start lint/style/noNonNullAssertion: the encryption build has these
        const current = from ? await unlockFile(from, "from") : undefined;
        try {
          const next = to ? await waysForNew(to, askPage("to"), wasm) : undefined;
          if (change === "encrypt" && next) {
            wasm.encryptDatabaseFile!(DATABASE_FILE, location.name, next, log);
          } else if (change === "decrypt" && current) {
            wasm.decryptDatabaseFile!(DATABASE_FILE, current, log);
          } else if (change === "changeKey" && current && next) {
            wasm.changeFileKey!(DATABASE_FILE, current, next, log);
          } else {
            throw { code: "invalidValue", message: `${change} needs other encryption options` };
          }
        } finally {
          if (current?.unlocked !== undefined) wasm.forgetUnlocked!(current.unlocked);
        }
        // biome-ignore-end lint/style/noNonNullAssertion: the encryption build has these
      } finally {
        releaseFiles();
      }
    },
  );
}

/** Closes the database and lets its files and locks go; every later request fails with `error`. */
function shutDown(error: ErrorData): void {
  closing = true;
  fatal = error;
  for (const entry of inFlight.values()) entry.reject(error);
  inFlight.clear();
  deleting?.abort(error);
  // Opening still: it stops at its next step.
  for (const { reject } of answersWaited.values()) reject(error);
  answersWaited.clear();
  openFailed(error);
  try {
    if (engine) {
      try {
        engine.close();
      } catch (error) {
        releaseFiles();
        throw error;
      }
      // Release the files before the lock, so the next tab opens them without waiting.
      if (options.storage !== "memory") wasm.releaseOpfs();
    } else {
      send({ type: "closed", from: tab });
    }
  } finally {
    engine = undefined;
    // It may hold the app's token.
    syncChoice = undefined;
    forgetKeys();
    releaseLock?.();
    releaseTabLock?.();
    locksWanted.abort();
    channel?.close();
    channel = undefined;
  }
}

/** Wipes the keys this Worker holds now, not when it ends. */
function forgetKeys(): void {
  if (unlocked?.unlocked !== undefined) wasm.forgetUnlocked?.(unlocked.unlocked);
  unlocked = undefined;
  // The sync device keys' wrapping key and the app's `deviceKeysKey` copy.
  syncKeyWrap?.free();
  syncKeyWrap = undefined;
  options?.sync?.keyWrap?.fill(0);
}

function close(id: number): void {
  try {
    if (!closing) shutDown({ code: "databaseClosed", message: "the database is closed" });
  } catch (error) {
    post({ kind: "response", id, ok: false, error: toErrorData(error) });
    return;
  }
  post({ kind: "response", id, ok: true, value: undefined });
}

/**
 * The page is going away. A browser may keep the locks of a Worker whose page is gone for
 * seconds, and the other tabs would wait for them. Should the page live on all the same, its
 * requests and live queries fail: none waits for an answer that never comes.
 */
function pageGone(): void {
  if (closing) return;
  const error = {
    code: "databaseClosed",
    message: "the page was left, which closed its database: open it again",
  };
  try {
    shutDown(error);
  } catch {
    // The locks are free; the next tab recovers the files, as after a crash.
  }
  for (const subscription of subscriptions.keys()) {
    post({ kind: "event", event: { type: "ended", subscription, error } });
  }
  subscriptions.clear();
}

scope.onmessage = (event: MessageEvent<ToWorker>) => {
  const message = event.data;
  switch (message.kind) {
    case "init":
      init(message).then(
        () => post({ kind: "ready" }),
        (error: unknown) => post({ kind: "failed", error: toErrorData(error) }),
      );
      return;
    case "request":
      void handleLocal(message.id, message.request);
      return;
    case "close":
      close(message.id);
      return;
    case "pageGone":
      pageGone();
      return;
    case "giveUp":
      // Node's worker thread only: a browser's Worker is ended instead.
      return;
    case "delete":
      deleteClosed(message.options).then(
        () => post({ kind: "deleted" }),
        (error: unknown) => post({ kind: "failed", error: toErrorData(error) }),
      );
      return;
    case "changeFiles":
      changeClosed(message.options).then(
        () => post({ kind: "changed" }),
        (error: unknown) => post({ kind: "failed", error: toErrorData(error) }),
      );
      return;
    case "answer": {
      const waiting = answersWaited.get(message.id);
      answersWaited.delete(message.id);
      if ("error" in message) waiting?.reject(message.error);
      else waiting?.resolve(message.value);
      return;
    }
  }
};
