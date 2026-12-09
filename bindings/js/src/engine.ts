/**
 * The engine: the one place that owns an open database. It runs in Node in the app's own
 * process, and in the browser in the Worker of the tab that holds the database. It serves the
 * requests of one or more sessions (the tabs, by id) and routes each live update to the session
 * that subscribed.
 */

import type { ErrorData } from "./errors.ts";
import type { EngineEvent, Request } from "./protocol.ts";

/** The wasm database (`crates/cairndb-wasm`, class `Db`). */
export interface WasmDb {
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
  registerRule(name: string, rule: (input: unknown) => unknown): void;
  versionVector(): [string, number][];
  entriesSince(vector: [string, number][]): Uint8Array[];
  apply(entries: Uint8Array[]): unknown;
  setTestTime(time: number): void;
  checkDerivedTables(): void;
  close(): void;
  free(): void;
}

/** What opening a wasm database takes (see `Db::open` in the wasm crate). */
export interface WasmOpenConfig {
  name: string;
  schemas: string;
  path?: string | undefined;
  recordPath?: string | undefined;
  test?: { time: number; seed: number; deviceByte: number } | undefined;
}

/** A custom merge rule: synchronous, deterministic, reading nothing but its input. */
export type RuleFunction = (input: RuleInput) => unknown;

/** What a custom merge rule receives (`spec/merge-rules.md` section 5.6). */
export interface RuleInput {
  collection: string;
  field: string;
  /** The value before the competing changes; `undefined` if absent. */
  base: unknown;
  /** The current versions, in write order, latest last. */
  versions: { value: unknown; device: string; time: number }[];
}

/** How the engine opens its database. */
export interface EngineConfig extends Omit<WasmOpenConfig, "schemas"> {
  requireIndex: boolean;
  development: boolean;
  rules?: Record<string, RuleFunction> | undefined;
}

/** A session's subscription, by the session's own number. */
interface Owner {
  session: string;
  subscription: number;
}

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
  /** The core's subscription numbers, with the session and number that own each. */
  readonly #owners = new Map<number, Owner>();
  /** Every session that has made a request, for events that concern them all. */
  readonly #sessions = new Set<string>();

  constructor(
    open: (config: WasmOpenConfig) => WasmDb,
    config: EngineConfig,
    emit: (session: string, event: EngineEvent) => void,
  ) {
    this.#open = open;
    this.#config = config;
    this.#emit = emit;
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
    this.#sessions.add(session);
    try {
      return this.#run(session, request);
    } finally {
      this.#deliver();
    }
  }

  /** Forgets a session that closed: ends its live queries. */
  dropSession(session: string): void {
    this.#sessions.delete(session);
    for (const [number, owner] of this.#owners) {
      if (owner.session === session) {
        this.#owners.delete(number);
        this.#db?.unsubscribe(number);
      }
    }
  }

  /** Closes the database. */
  close(): void {
    const db = this.#db;
    this.#db = undefined;
    this.#owners.clear();
    if (db) {
      try {
        db.close();
      } finally {
        db.free();
      }
    }
  }

  #database(): WasmDb {
    if (!this.#db) throw noDatabase();
    return this.#db;
  }

  #run(session: string, request: Request): unknown {
    if (request.op === "schemas") return this.#schemasRequest(request.schemas);
    if (request.op === "close") {
      this.dropSession(session);
      return undefined;
    }
    const db = this.#database();
    switch (request.op) {
      case "write":
        return db.write(request.ops, request.request);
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
      case "setQueryOptions":
        db.setQueryOptions(request.requireIndex, request.development);
        return undefined;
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
    }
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
      const { requireIndex, development, rules, ...open } = this.#config;
      const db = this.#open({ ...open, schemas });
      try {
        db.setQueryOptions(requireIndex, development);
        for (const [name, rule] of Object.entries(rules ?? {})) {
          db.registerRule(name, rule as (input: unknown) => unknown);
        }
      } catch (error) {
        db.close();
        db.free();
        throw error;
      }
      this.#db = db;
      this.#schemas = schemas;
    } else if (schemas !== this.#schemas) {
      this.#db.migrate(schemas);
      this.#schemas = schemas;
    }
    return this.#db.schemaVersion();
  }

  /** Sends the events waiting in the core to the sessions they concern. */
  #deliver(): void {
    const db = this.#db;
    if (!db) return;
    for (const event of db.takeEvents()) {
      if (event.type === "live" || event.type === "ended") {
        const owner = this.#owners.get(event.subscription);
        if (!owner) continue;
        if (event.type === "ended") this.#owners.delete(event.subscription);
        this.#emit(owner.session, { ...event, subscription: owner.subscription });
      } else {
        for (const session of this.#sessions) this.#emit(session, event);
      }
    }
  }
}
