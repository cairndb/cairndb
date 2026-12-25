/**
 * The engine: the one place that owns an open database. It runs in Node in the app's own
 * process, and in the browser in the Worker of the tab that holds the database. It serves the
 * requests of one or more sessions (the tabs, by id) and routes each live update to the session
 * that subscribed.
 */

import type { EncryptionWire } from "./encryption-data.ts";
import { EngineAttachments, type WasmAttachments } from "./engine-attachments.ts";
import { type ErrorData, isErrorData } from "./errors.ts";
import type {
  EngineEvent,
  LogLevel,
  QueryOptions,
  Request,
  SyncChoice,
  SyncWire,
  VersionData,
} from "./protocol.ts";
import { type OpenSocket, SyncDriver, type WasmSync } from "./sync-driver.ts";
import type { ExportReport, ImportReport, OnExisting } from "./transfer.ts";

/** The wasm database (`crates/cairndb-wasm`, `WasmDatabase`, class `Db`). */
export interface WasmDb extends Partial<WasmAttachments> {
  migrate(schemas: string): void;
  schemaVersion(): number;
  deviceId(): string;
  setQueryOptions(requireIndex: boolean, development: boolean): void;
  write(ops: unknown, request?: string): (string | null)[];
  get(collection: string, key: string): unknown;
  find(collection: string, query: string, after?: string): unknown;
  findOne(collection: string, query: string, after?: string): unknown;
  count(collection: string, query: string): number;
  explain(collection: string, query: string, read: string): unknown;
  subscribe(collection: string, query: string, read: string): number;
  unsubscribe(subscription: number): boolean;
  takeEvents(): EngineEvent[];
  conflicts(collection: string, key: string): unknown;
  history(collection: string, key: string): unknown;
  versionVector(): [string, number][];
  entriesSince(vector: [string, number][]): Uint8Array[];
  apply(entries: Uint8Array[]): unknown;
  setTestTime(time: number): void;
  checkDerivedTables(): void;
  retryMigrations(): void;
  export(
    collections: string[] | undefined,
    conflicts: boolean,
    setAside: boolean,
    sink: (chunk: Uint8Array) => void,
  ): ExportReport;
  import(chunks: Uint8Array[], onExisting: OnExisting, maxLineBytes?: number): ImportReport;
  importBegin(onExisting: OnExisting, maxLineBytes?: number): number;
  importChunk(importNumber: number, chunk: Uint8Array): void;
  importFinish(importNumber: number): ImportReport;
  importAbort(importNumber: number): void;
  deleteDatabase(): void;
  close(): void;
  free(): void;
}

/** What opening a wasm database takes (see `WasmDatabase::open` in the wasm crate). */
export interface WasmOpenConfig {
  name: string;
  schemas: string;
  path?: string | undefined;
  recordPath?: string | undefined;
  test?: { time: number; seed: number; deviceByte: number } | undefined;
  migrations?: Record<string, MigrationFunction> | undefined;
  /** The custom merge rules, in place before the database computes anything while it opens. */
  rules?: Record<string, RuleFunction> | undefined;
  /** Gives the key of a record inserted without one, in place of a new UUIDv7. */
  keyGenerator?: ((collection: string) => string) | undefined;
  functionsBuild?: string | undefined;
  development?: boolean | undefined;
  batchWrites?: number | undefined;
  statementCache?: number | undefined;
  durability?: "full" | "normal" | undefined;
  checkpoint?: { pages?: number | undefined; sizeLimit?: number | undefined } | undefined;
  cacheSize?: number | undefined;
  pageSize?: number | undefined;
  log?: { level: LogLevel; recordData: boolean } | undefined;
  /** Told log entries and migration progress as they happen, even while opening. */
  notify?: ((event: EngineEvent) => void) | undefined;
  /** Encryption at rest, with any challenge answered; the encryption build only. */
  encryption?: EncryptionWire | undefined;
}

/**
 * A custom migration function (`spec/migrations.md` section 3.4): synchronous and deterministic.
 * It gets the step's input fields by path, `integer` and `date` values as `bigint`, and returns
 * an object of the step's outputs (a value step) or `true` or `false` (a delete step).
 */
export type MigrationFunction = (input: Record<string, unknown>) => unknown;

/** A custom merge rule: synchronous, deterministic, reading nothing but its input. */
export type RuleFunction = (input: RuleInput) => unknown;

/** What a custom merge rule receives (`spec/merge-rules.md` section 5.6). */
export interface RuleInput {
  collection: string;
  field: string;
  /** The value before the competing changes; `undefined` if absent. */
  base: unknown;
  /** The current versions, in write order, latest last. */
  versions: VersionData[];
}

/** The query options while the engine serves a request that is not a read. */
const NO_QUERY_OPTIONS: QueryOptions = { requireIndex: false, development: false };

/** How the engine opens its database. */
export interface EngineConfig extends Omit<WasmOpenConfig, "schemas" | "notify"> {
  development: boolean;
  /** Sync, with the build's `Sync` class to run it (`makeSync`). */
  sync?:
    | {
        wire: SyncWire;
        makeSync: () => WasmSync;
        openSocket?: OpenSocket | undefined;
        /** What the app chose while another tab held the database, as known when it opens. */
        choice?: () => SyncChoice | undefined;
        /** The app chose: for the next tab that holds the database. */
        chosen?: (choice: SyncChoice) => void;
      }
    | undefined;
}

/** A session's subscription, by the session's own number. */
interface Owner {
  session: string;
  subscription: number;
}

/** A request or a close made while a request runs: from a key generator or a merge rule. */
function reentered(): ErrorData {
  return {
    code: "notSupported",
    message:
      "the database was used from inside a function it runs (a key generator or a merge rule); those functions must not use the database",
  };
}

/** A staged import's number that is not one of the session's imports under way. */
function noImport(number: number): ErrorData {
  return {
    code: "invalidValue",
    message: `no import ${number} is under way: it ended, or the tab holding the database changed; import again`,
  };
}

function noSync(): ErrorData {
  return {
    code: "invalidValue",
    message:
      "this database was opened without `sync`: give `sync` from `cairndb/sync` to createDatabase",
  };
}

/** The requests after which the database may hold new own transactions for sync. */
const WRITES = new Set(["write", "import", "importFinish", "apply"]);

function noDatabase(): ErrorData {
  return {
    code: "invalidValue",
    message: "the database has no collections yet: call addCollections first",
  };
}

export class Engine {
  #db: WasmDb | undefined;
  #schemas: string | undefined;
  readonly #open: (config: WasmOpenConfig) => WasmDb;
  readonly #config: EngineConfig;
  readonly #emit: (session: string, event: EngineEvent) => void;
  readonly #deleteFiles: () => void;
  /** The core's subscription numbers, with the session and number that own each. */
  readonly #owners = new Map<number, Owner>();
  /** The staged imports under way, by the core's number, with the session that began each. */
  readonly #imports = new Map<number, string>();
  /** The attachments being prepared or read. */
  readonly #attachments = new EngineAttachments();
  /** Every session that has made a request, for events that concern them all. */
  readonly #sessions = new Set<string>();
  /** Set once the database was deleted, or deleting it failed: every later request fails. */
  #gone: ErrorData | undefined;
  /** Set while a request runs: the functions it calls (key generators, rules) may not re-enter. */
  #busy = false;
  /** The query options the database has now: those of the last read. */
  #queryOptions: QueryOptions = { requireIndex: false, development: false };
  /** Sync, once the database is open, if it was opened with `sync`. */
  #sync: SyncDriver | undefined;

  /**
   * `open` opens the wasm database; `emit` delivers an event to a session; `deleteFiles` deletes
   * the database's files without opening it, for a database deleted before it was opened.
   */
  constructor(
    open: (config: WasmOpenConfig) => WasmDb,
    config: EngineConfig,
    emit: (session: string, event: EngineEvent) => void,
    deleteFiles: () => void,
  ) {
    this.#open = open;
    this.#config = config;
    this.#emit = emit;
    this.#deleteFiles = deleteFiles;
  }

  /** Whether the database is open. */
  get isOpen(): boolean {
    return this.#db !== undefined;
  }

  /**
   * Runs one request of `session` and returns its result. Events the request caused are
   * emitted before it returns. Throws an {@link ErrorData} on failure.
   */
  handle(session: string, request: Request): unknown {
    if (this.#busy) throw reentered();
    this.#busy = true;
    this.#sessions.add(session);
    try {
      return this.#run(session, request);
    } finally {
      this.#busy = false;
      this.#deliver(session);
    }
  }

  /** Forgets a session that closed: ends its live queries and drops its imports under way. */
  dropSession(session: string): void {
    this.#sessions.delete(session);
    for (const [number, owner] of this.#imports) {
      if (owner !== session) continue;
      this.#imports.delete(number);
      try {
        this.#db?.importAbort(number);
      } catch {
        // Its text goes when the next import begins.
      }
    }
    this.#attachments.dropSession(this.#db, session);
    for (const [number, owner] of this.#owners) {
      if (owner.session === session) {
        this.#owners.delete(number);
        this.#db?.unsubscribe(number);
      }
    }
  }

  /**
   * Closes the database. Refused, changing nothing, while a request runs: the wasm database it
   * would free is in use.
   */
  close(): void {
    if (this.#busy) throw reentered();
    this.#stopSync();
    const db = this.#db;
    this.#db = undefined;
    this.#owners.clear();
    this.#imports.clear();
    this.#attachments.clear();
    if (db) {
      try {
        db.close();
      } finally {
        db.free();
      }
    }
  }

  #database(): WasmDb {
    if (!this.#db) throw this.#gone ?? noDatabase();
    return this.#db;
  }

  #stopSync(): void {
    const sync = this.#sync;
    this.#sync = undefined;
    sync?.close();
  }

  /** What the app chose in the tab that held the database before, if it arrives late. */
  adoptSyncChoice(choice: SyncChoice): void {
    this.#sync?.adopt(choice);
  }

  /** Starts sync once the database opened, resuming a database that synced before. */
  #startSync(db: WasmDb): void {
    const config = this.#config.sync;
    if (!config) return;
    const sync = new SyncDriver(config.makeSync(), config.wire, {
      database: () => {
        if (this.#db !== db) throw this.#gone ?? noDatabase();
        return db;
      },
      run: (step) => this.#runStep(step),
      broadcast: (event) => this.#broadcast(event),
      openSocket: config.openSocket,
      choice: config.choice?.(),
      chosen: (choice) => config.chosen?.(choice),
    });
    this.#sync = sync;
    sync.open();
  }

  /**
   * Runs a sync step: at once inside a request, which delivers its events; on its own (a
   * message, a timer) as a request does, then delivers.
   */
  #runStep<T>(step: () => T): T {
    if (this.#busy) return step();
    this.#busy = true;
    try {
      return step();
    } finally {
      this.#busy = false;
      this.#deliver(undefined);
    }
  }

  #syncRequest(call: Extract<Request, { op: "sync" }>): unknown {
    if (!this.#sync) throw noSync();
    return this.#sync.handle(call.call, call.args);
  }

  /** Sends an event to every session. */
  #broadcast(event: EngineEvent): void {
    for (const session of this.#sessions) this.#emit(session, event);
  }

  #run(session: string, request: Request): unknown {
    if (this.#gone && request.op !== "close") throw this.#gone;
    // Requests other than reads (writes and schema moves, above all) re-run live queries: with
    // both options off, a live query is checked only when it starts, under the options of the
    // tab that started it.
    if (this.#db) {
      this.#useQueryOptions(this.#db, "options" in request ? request.options : NO_QUERY_OPTIONS);
    }
    if (request.op === "schemas") return this.#schemasRequest(request.schemas);
    if (request.op === "sync") return this.#syncRequest(request);
    if (WRITES.has(request.op)) {
      const result = this.#runRequest(session, request);
      try {
        this.#sync?.localWrites();
      } catch {
        // The write is stored; sync shows its error in its status, and sends it later.
      }
      return result;
    }
    return this.#runRequest(session, request);
  }

  /**
   * Opens an attachment's content. Content not on the device is asked for from sync, which
   * starts on it at once. While sync still connects, the read is told `downloading` in place of
   * `offline`: the relay may be reached in a moment, and the read looks again.
   */
  #openAttachment(
    db: WasmDb,
    session: string,
    request: Extract<Request, { op: "attachmentOpen" }>,
  ): unknown {
    try {
      return this.#attachments.run(db, session, request);
    } catch (error) {
      if (!isErrorData(error) || error.code !== "attachmentUnavailable") throw error;
      try {
        this.#sync?.transfer();
      } catch {
        // Sync shows its error in its status; the read looks again.
      }
      if (error.message.startsWith("offline:") && this.#sync?.connecting) {
        throw {
          code: error.code,
          message: "downloading: sync is connecting to the relay",
        } satisfies ErrorData;
      }
      throw error;
    }
  }

  #runRequest(session: string, request: Request): unknown {
    if (request.op === "close") {
      this.dropSession(session);
      return undefined;
    }
    if (request.op === "deleteDatabase" && !this.#db) {
      // Not opened yet (no collections): delete it by its location.
      this.#runDelete(() => this.#deleteFiles());
      return undefined;
    }
    const db = this.#database();
    switch (request.op) {
      case "write": {
        const results = db.write(request.ops, request.request);
        this.#attachments.written(request.ops);
        return results;
      }
      case "get":
        return db.get(request.collection, request.key);
      case "find":
        return db.find(request.collection, request.query, request.after);
      case "findOne":
        return db.findOne(request.collection, request.query, request.after);
      case "count":
        return db.count(request.collection, request.query);
      case "subscribe": {
        // A tab that subscribes again after the tab holding the database changed replaces its
        // earlier subscription of the same number.
        this.#unsubscribe(db, session, request.subscription);
        const number = db.subscribe(request.collection, request.query, request.read);
        this.#owners.set(number, { session, subscription: request.subscription });
        return undefined;
      }
      case "unsubscribe":
        this.#unsubscribe(db, session, request.subscription);
        return undefined;
      case "conflicts":
        return db.conflicts(request.collection, request.key);
      case "history":
        return db.history(request.collection, request.key);
      case "schemaVersion":
        return db.schemaVersion();
      case "deviceId":
        return db.deviceId();
      case "versionVector":
        return db.versionVector();
      case "entriesSince":
        return db.entriesSince(request.vector);
      case "apply":
        return db.apply(request.entries);
      case "setTestTime":
        db.setTestTime(request.time);
        return undefined;
      case "checkDerivedTables":
        db.checkDerivedTables();
        return undefined;
      case "explain":
        return db.explain(request.collection, request.query, request.read);
      case "retryMigrations":
        db.retryMigrations();
        return undefined;
      case "export":
        return db.export(
          request.collections,
          request.conflicts ?? false,
          request.setAside ?? false,
          (chunk) => this.#emit(session, { type: "exportChunk", stream: request.stream, chunk }),
        );
      case "import":
        return db.import(request.chunks, request.onExisting, request.maxLineBytes);
      case "importBegin": {
        const number = db.importBegin(request.onExisting, request.maxLineBytes);
        this.#imports.set(number, session);
        return number;
      }
      case "importChunk":
        this.#ownImport(session, request.import);
        db.importChunk(request.import, request.chunk);
        return undefined;
      case "importFinish":
        this.#ownImport(session, request.import);
        this.#imports.delete(request.import);
        return db.importFinish(request.import);
      case "importAbort":
        this.#ownImport(session, request.import);
        this.#imports.delete(request.import);
        db.importAbort(request.import);
        return undefined;
      case "attachmentOpen":
        return this.#openAttachment(db, session, request);
      case "attachmentBegin":
      case "attachmentChunk":
      case "attachmentFinish":
      case "attachmentDiscard":
      case "attachments":
      case "attachmentConflicts":
      case "attachmentNext":
      case "attachmentEnd":
      case "attachmentRelease":
        return this.#attachments.run(db, session, request);
      case "deleteDatabase":
        this.#stopSync();
        this.#db = undefined;
        this.#owners.clear();
        this.#imports.clear();
        this.#attachments.clear();
        try {
          this.#runDelete(() => db.deleteDatabase());
        } finally {
          db.free();
        }
        return undefined;
    }
  }

  /** Throws unless `session` began the staged import `number`, still under way. */
  #ownImport(session: string, number: number): void {
    if (this.#imports.get(number) !== session) throw noImport(number);
  }

  /** Runs `remove`, which deletes the database; every later request fails either way. */
  #runDelete(remove: () => void): void {
    try {
      remove();
      this.#gone = { code: "databaseClosed", message: "the database was deleted" };
    } catch (error) {
      const message = (error as { message?: string }).message ?? String(error);
      this.#gone = {
        code: "storage",
        message: `the database is closed; deleting it failed (${message}): finish with the deleteDatabase function of \`cairndb\`, given the options it was opened with`,
      };
      throw error;
    }
  }

  /** Gives the database the query options of the session whose read runs next. */
  #useQueryOptions(db: WasmDb, options: QueryOptions): void {
    const current = this.#queryOptions;
    if (
      options.requireIndex === current.requireIndex &&
      options.development === current.development
    ) {
      return;
    }
    db.setQueryOptions(options.requireIndex, options.development);
    this.#queryOptions = { requireIndex: options.requireIndex, development: options.development };
  }

  #unsubscribe(db: WasmDb, session: string, subscription: number): void {
    for (const [number, owner] of this.#owners) {
      if (owner.session === session && owner.subscription === subscription) {
        this.#owners.delete(number);
        db.unsubscribe(number);
      }
    }
  }

  /** Opens the database with `schemas`, or moves it to them if they differ. */
  #schemasRequest(schemas: string): number {
    if (!this.#db) {
      this.#db = this.#open({
        ...this.#config,
        schemas,
        notify: (event) => this.#broadcast(event),
      });
      this.#schemas = schemas;
      this.#queryOptions = { requireIndex: false, development: false };
      this.#startSync(this.#db);
    } else if (schemas !== this.#schemas) {
      this.#db.migrate(schemas);
      this.#schemas = schemas;
    }
    return this.#db.schemaVersion();
  }

  /**
   * Sends the events waiting in the core to the sessions they concern. A `slowQuery` warning
   * goes to `session`, whose read caused it (to every session after a sync step).
   */
  #deliver(session: string | undefined): void {
    const db = this.#db;
    if (!db) return;
    for (const event of db.takeEvents()) {
      if (event.type === "live" || event.type === "ended") {
        const owner = this.#owners.get(event.subscription);
        if (!owner) continue;
        if (event.type === "ended") this.#owners.delete(event.subscription);
        this.#emit(owner.session, { ...event, subscription: owner.subscription });
      } else if (event.type === "slowQuery" && session !== undefined) {
        this.#emit(session, event);
      } else {
        this.#broadcast(event);
      }
    }
  }
}
