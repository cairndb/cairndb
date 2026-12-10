/**
 * The API apps use: databases, collections, queries, live queries, transactions and conflicts.
 * It runs where the app runs (the page's main thread, or Node) and sends each request to the
 * engine that owns the database (`engine.ts`) through a {@link Connection}.
 */

import {
  CairnDBError,
  InvalidSchemaError,
  InvalidValueError,
  isErrorData,
  toError,
} from "./errors.ts";
import { toJson } from "./json.ts";
import type {
  BulkItemData,
  ChangeData,
  ConflictsData,
  Connection,
  Connector,
  DeletionData,
  EngineEvent,
  FieldConflictData,
  LogLevel,
  QueryOptions,
  ReadKind,
  RecordData,
  Request,
  WriteId,
  WriteOp,
} from "./protocol.ts";
import type {
  AnyShape,
  CollectionSchema,
  CollectionsInput,
  SchemaVersion,
  Shape,
  Shapes,
} from "./schema.ts";

/** @internal Access for the package's own modules. Not part of the public API. */
export const internal: unique symbol = Symbol("cairndb.internal");

/** @internal What the package's own modules reach of a database. */
export interface DatabaseInternals {
  /** Sends a request to the engine. */
  request(request: Request): Promise<unknown>;
  /** Runs writes in one transaction. */
  write(ops: WriteOp[]): Promise<WriteResult[]>;
  /** Starts a live query. */
  subscribe(
    collection: Collection<Shape>,
    read: ReadKind,
    query: string,
    next: LiveState["next"],
    error: ErrorListener | undefined,
  ): LiveQuery;
  /** Opens the database with `schemas`, or moves it to them. */
  setSchemas(schemas: readonly SchemaVersion[]): Promise<void>;
  /** The query options reads carry now. */
  queryOptions(): QueryOptions;
}

/** How a database is stored. */
export type StorageKind = "opfs" | "file" | "memory";

/** Options of {@link createDatabase}. */
export interface DatabaseOptions<C extends CollectionsInput = CollectionsInput> {
  /** The database name: 1 to 64 characters from `a-z`, `0-9`, `-` and `_`, starting with a letter. */
  name: string;
  /**
   * Where the database lives. In browsers `"opfs"` (the default) or `"memory"`; in Node
   * `"file"` (the default when `path` is given) or `"memory"`.
   */
  storage?: StorageKind;
  /** Node: the database file. */
  path?: string;
  /**
   * Node: the folder for this device's write-number record, which must not be copied or backed
   * up with the database file. Defaults to a per-user state folder.
   */
  deviceFolder?: string;
  /** Collections to add at once, as {@link Database.addCollections} adds them. */
  collections?: C;
  /**
   * The full list of schema versions, oldest first, in the form of `spec/data-model.md`. For
   * apps that change their schema over time; instead of `collections`.
   */
  schemas?: readonly SchemaVersion[];
  /**
   * Custom merge rules by name (the schema names them `custom:<name>`). In Node, an object of
   * functions or the URL of a module exporting `rules`; in browsers, the URL of such a module,
   * which the database's Worker imports. Rules are synchronous, deterministic functions. In
   * browsers every tab must give the same rules: the tab that holds the database uses its own.
   */
  rules?: Record<string, (input: never) => unknown> | URL | string;
  /**
   * Custom migration functions by name, for the `run` and `delete` steps of the schemas'
   * `migrate` lists (`spec/migrations.md` section 3.4). In Node, an object of functions or the
   * URL of a module exporting `migrations`; in browsers, the URL of such a module, which the
   * database's Worker imports. Each is synchronous and deterministic: it gets the step's input
   * fields by path, with `integer` and `date` values as `bigint` and `number` values as
   * numbers, and returns an object of the step's outputs (a value step) or `true` or `false` (a
   * delete step). Results are read the same way: an `integer` output must be a `bigint`. The
   * examples of every step run when the database opens. In browsers every tab must give the
   * same functions: the tab that holds the database uses its own.
   */
  migrations?: Record<string, (input: Record<string, unknown>) => unknown> | URL | string;
  /**
   * The app's **functions build**: change it whenever the custom migration functions or merge
   * rules change. Opening with another build tries the failed translations again
   * (`spec/migrations.md` section 4.4).
   */
  functionsBuild?: string;
  /**
   * Queries with conditions or a sort fail with `noIndex` when no index is usable. In browsers it
   * applies to this tab's reads; change it later with {@link Database.setQueryOptions}.
   */
  requireIndex?: boolean;
  /**
   * Development mode: queries with no usable index give `slowQuery` warnings, and a migration
   * function that fails while the database moves to a new schema version makes opening fail
   * with `migrationFailed` (the database stays on the version it had). Never turn it on in
   * release builds. In browsers the warnings are for this tab's reads, and the tab that holds the
   * database decides how a failing migration function is handled.
   */
  development?: boolean;
  /** A log callback (`spec/data-model.md` section 13). Without it, nothing is logged. */
  log?: LogOptions;
  /**
   * Event listeners, connected before the database opens, so that events of opening are not
   * missed: `migrationProgress` while a move translates, `migrationFailed`, `quarantine`.
   * {@link Database.on} adds more later.
   */
  on?: { [K in keyof DatabaseEvents]?: (event: DatabaseEvents[K]) => void };
}

/** One log entry. It holds no record data unless `recordData` is on. */
export interface LogEntry {
  level: LogLevel;
  /** The database's name. */
  database: string;
  /** What happened, as a fixed word to filter on, such as `opened` or `committed`. */
  event: string;
  /** What happened, for people. */
  message: string;
}

/** The log settings of a database. */
export interface LogOptions {
  /** Gets each entry, as it happens in Node and browsers alike. It must not throw. */
  callback: (entry: LogEntry) => void;
  /**
   * The most detailed level wanted: `"error"`, `"warn"`, `"info"` (the default) or `"debug"`,
   * which adds every transaction and exchange of entries. In browsers every tab should give the
   * same level: the tab that holds the database decides which entries are made.
   */
  level?: LogLevel;
  /**
   * Lets entries quote error messages, which can hold keys and values. Off by default; turn it
   * on only where logs are as private as the database.
   */
  recordData?: boolean;
}

/** The levels of log entries, most important first. */
const LOG_LEVELS: readonly LogLevel[] = ["error", "warn", "info", "debug"];

/** What one item of a bulk write gives: its key, or the error that left it out. */
export type BulkResult = { ok: true; key: string } | { ok: false; error: CairnDBError };

/** What one write of a transaction gives: an insert's or upsert's key, a bulk write's results. */
export type WriteResult = string | undefined | BulkResult[];

/** What an export or import goes through: text, bytes, or a stream of either. */
export type ImportInput =
  | string
  | Uint8Array
  | Blob
  | ReadableStream<Uint8Array | string>
  | AsyncIterable<Uint8Array | string>;

/** Options of {@link Database.export}. */
export interface ExportOptions {
  /** The collections to export; every collection when left out. */
  collections?: readonly string[];
}

/** What an import stored. */
export interface ImportReport {
  /** How many records it inserted. */
  records: number;
}

/** Options of `deleteDatabase`: the database's location, as `createDatabase` takes it. */
export interface DeleteDatabaseOptions {
  /** The database name. In browsers it names the database's storage. */
  name: string;
  /** As in `createDatabase`. */
  storage?: StorageKind;
  /** Node: the database file. */
  path?: string;
  /** Node: the folder of the write-number records, if `createDatabase` was given one. */
  deviceFolder?: string;
}

/** One field's open conflict, as a record shows it. */
export interface FieldConflict {
  /** The value before the competing changes; `undefined` if there was none. */
  base: unknown;
  /** The competing versions, in write order, latest last. */
  versions: FieldConflictData["versions"];
  /** The value the field shows meanwhile: the latest version's. */
  provisional: unknown;
}

/** A record's open delete conflict. */
export interface DeleteConflict {
  /** Every open delete, in write order. */
  deletes: DeletionData[];
}

/** What every record read from a database also offers, besides its fields. */
export interface RecordMethods {
  /** Whether the record has an open field or delete conflict. */
  readonly inConflict: boolean;
  /** The open field conflicts, by field path (empty when there are none). */
  readonly conflicts: Readonly<Record<string, FieldConflict>>;
  /** The open delete conflict, if any. */
  readonly deleteConflict: DeleteConflict | undefined;
  /** Resolves a field's conflict with `value` (one of the versions, or a new value). */
  resolve(field: string, value: unknown): Promise<void>;
  /** Resolves the record's delete conflict: keep it, or delete it. */
  resolveDelete(keep: boolean): Promise<void>;
}

/**
 * A record as reads give it: its fields as own properties, plus {@link RecordMethods} on its
 * prototype. A field named like one of those methods hides it, and the type leaves that method
 * out; use the collection's methods then (`conflicts`, `resolve`, `resolveDelete`).
 */
export type RecordOf<S extends Shape = AnyShape> = S["record"] &
  (string extends keyof S["record"] ? RecordMethods : Omit<RecordMethods, keyof S["record"]>);

/** @deprecated Renamed {@link RecordOf}. */
export type Doc<S extends Shape = AnyShape> = RecordOf<S>;

/** The records `find` gives, in order, with the cursor of the last one. */
export type Results<S extends Shape = AnyShape> = RecordOf<S>[] & {
  /** An opaque position after the last record, for `after`; `undefined` if none was returned. */
  readonly cursor: string | undefined;
};

/** One change of a live `find` or `findOne` result (`spec/query.md` section 11). */
export type LiveChange<S extends Shape = AnyShape> =
  | { type: "added"; index: number; record: RecordOf<S> }
  | { type: "removed"; index: number; key: string }
  | { type: "moved"; key: string; from: number; to: number }
  | { type: "changed"; index: number; record: RecordOf<S> };

/** @deprecated Renamed {@link LiveChange}. */
export type Change<S extends Shape = AnyShape> = LiveChange<S>;

/** A query in the form of `spec/query.md`. */
export interface QueryInput {
  where?: Record<string, unknown>;
  hasConflicts?: boolean;
  sort?: Record<string, unknown>[];
  limit?: number;
  skip?: number;
  /**
   * A cursor from {@link Results.cursor}, or a position in the query form. `undefined` (the
   * cursor of an empty page) starts from the beginning.
   */
  after?: string | { values: unknown[]; key: string } | undefined;
  select?: string[];
}

/** A running live query, as `subscribe` gives it. */
export interface LiveQuery {
  /** Stops the updates. */
  unsubscribe(): void;
}

/** @deprecated Renamed {@link LiveQuery}. */
export type Subscription = LiveQuery;

/** An error listener of a live query. It ends the subscription (`spec/query.md` section 11). */
export type ErrorListener = (error: CairnDBError) => void;

/** One entry of a record's history (`spec/data-model.md` section 8). */
export interface HistoryEntry {
  write: { device: string; number: number };
  kind: "insert" | "update" | "delete" | "resolve" | "keep";
  author: string | undefined;
  device: string;
  time: number;
  changes: Record<string, { op: "set" | "add" | "setAdd" | "setRemove"; value: unknown }>;
}

/** The events a database reports without being asked. */
export interface DatabaseEvents {
  /** A custom merge rule failed or returned a value of the wrong type; the field keeps both. */
  ruleFailure: {
    collection: string;
    key: string;
    field: string;
    rule: string;
    message: string;
  };
  /** A move to a schema version set aside transactions made under another schema. */
  quarantine: { version: number; transactions: number; own: boolean };
  /** Development mode: a query read the whole collection. */
  slowQuery: { collection: string; fields: string[]; suggestedIndex: string[]; message: string };
  /**
   * A move to a schema version with migration steps progressed: `translated` of `total` writes
   * are translated (`spec/migrations.md` section 5.2). In browsers the events arrive while the
   * database opens; in Node, where opening blocks the thread, they arrive once it has opened.
   */
  migrationProgress: { version: number; translated: number; total: number };
  /**
   * A migration step failed on a write: its outputs keep older values for that record until a
   * retry succeeds ({@link Database.retryMigrations}, or opening with another `functionsBuild`).
   * Each failure is reported once.
   */
  migrationFailed: {
    /** The schema version of the step. */
    version: number;
    collection: string;
    /** The record's key. */
    key: string;
    /** The step's place in that version's `migrate` list, from 0. */
    step: number;
    /** The write whose translation failed. */
    write: WriteId;
    message: string;
  };
}

/** Type only: what a {@link TransactionWrite} gives once its transaction commits. */
declare const writeResult: unique symbol;

/**
 * A write listed in a transaction, which gives `R` once the transaction commits. Return a list
 * of them from the transaction's body to get just their results, typed (see
 * {@link Database.transaction}).
 */
export class TransactionWrite<R = WriteResult> {
  declare readonly [writeResult]?: R;
  readonly #ops: readonly WriteOp[];
  readonly #index: number;

  /** @internal */
  constructor(ops: readonly WriteOp[], index: number) {
    this.#ops = ops;
    this.#index = index;
  }

  /** @internal The place of `write` in `ops`, or -1 if it is not a write of theirs. */
  static indexIn(write: unknown, ops: readonly WriteOp[]): number {
    return write instanceof TransactionWrite && write.#ops === ops ? write.#index : -1;
  }
}

/** The results of a list of {@link TransactionWrite}s, in the same order. */
export type TransactionResults<W extends readonly TransactionWrite<unknown>[]> = {
  -readonly [I in keyof W]: W[I] extends TransactionWrite<infer R> ? R : never;
};

/**
 * The writes of a transaction on one collection. Each is stored when the transaction commits,
 * and each returns a {@link TransactionWrite} for its result.
 */
export interface TransactionCollection<S extends Shape = AnyShape> {
  insert(values: S["insert"]): TransactionWrite<string>;
  upsert(record: UpsertOf<S>): TransactionWrite<string>;
  bulkInsert(records: readonly S["insert"][]): TransactionWrite<BulkResult[]>;
  bulkUpsert(records: readonly UpsertOf<S>[]): TransactionWrite<BulkResult[]>;
  bulkDelete(keys: readonly string[]): TransactionWrite<BulkResult[]>;
  update(key: string, values: S["update"]): TransactionWrite<undefined>;
  delete(key: string): TransactionWrite<undefined>;
  add(
    key: string,
    field: CounterOf<S>,
    amount: bigint | number | string,
  ): TransactionWrite<undefined>;
  setAdd<F extends SetOf<S>>(
    key: string,
    field: F,
    value: SetItemOf<S, F>,
  ): TransactionWrite<undefined>;
  setRemove<F extends SetOf<S>>(
    key: string,
    field: F,
    value: SetItemOf<S, F>,
  ): TransactionWrite<undefined>;
  resolve(key: string, field: FieldOf<S>, value: unknown): TransactionWrite<undefined>;
  resolveDelete(key: string, keep: boolean): TransactionWrite<undefined>;
  restore(key: string, field: FieldOf<S>, write: WriteId): TransactionWrite<undefined>;
}

/**
 * What an upsert takes: a record with its key. A new record needs what an insert needs; for a
 * record that exists, the fields given change and the others keep their values.
 */
export type UpsertOf<S extends Shape> = S extends { upsert: infer U }
  ? U
  : S["insert"] | S["update"];

/** The field paths of a collection, for `resolve`: any string when TypeScript has no schema. */
export type FieldOf<S extends Shape> = S extends { field: infer F } ? F : string;

/** The paths of a collection's counters, for `add`. */
export type CounterOf<S extends Shape> = S extends { counter: infer F } ? F : string;

/** The paths of a collection's sets, for `setAdd` and `setRemove`. */
export type SetOf<S extends Shape> = S extends { set: infer P }
  ? P extends [infer F, unknown]
    ? F
    : never
  : string;

/** The items of set `F` as writes take them. */
export type SetItemOf<S extends Shape, F> = S extends { set: infer P }
  ? P extends [F, infer I]
    ? I
    : never
  : unknown;

/** The collections of a transaction, by name. */
export type Transaction<Shapes extends Record<string, Shape>> = {
  readonly [K in Exclude<keyof Shapes, "collection">]: TransactionCollection<Shapes[K]>;
} & {
  /** A collection by name, for names TypeScript does not know. */
  collection(name: string): TransactionCollection;
};

/** The members every object has, which a collection cannot take as a property name. */
type ObjectMember =
  | "constructor"
  | "hasOwnProperty"
  | "isPrototypeOf"
  | "propertyIsEnumerable"
  | "toLocaleString"
  | "toString"
  | "valueOf";

/**
 * A database whose collections are typed by `Shapes`. Each collection is a property of the
 * database, except one named like a member of {@link Database} (`export`, `on`, `close` and so
 * on): reach that one with {@link Database.collection}.
 */
export type DatabaseWith<S extends Record<string, Shape>> = Database<S> & {
  readonly [K in Exclude<keyof S, keyof Database | ObjectMember>]: Collection<S[K]>;
};

/** Rethrows anything a connection rejects with as a typed error. */
function typed(error: unknown): never {
  if (error instanceof CairnDBError) throw error;
  if (isErrorData(error)) throw toError(error);
  throw error;
}

const RECORD = Symbol("cairndb.record");

interface RecordInfo {
  data: RecordData;
  collection: Collection<Shape>;
}

/** The prototype of every record: its conflicts and resolving them. */
const recordPrototype = {
  get inConflict(): boolean {
    return (this as unknown as Record<symbol, RecordInfo>)[RECORD]?.data.inConflict ?? false;
  },
  get conflicts(): Readonly<Record<string, FieldConflict>> {
    return (this as unknown as Record<symbol, RecordInfo>)[RECORD]?.data.conflicts?.fields ?? {};
  },
  get deleteConflict(): DeleteConflict | undefined {
    return (this as unknown as Record<symbol, RecordInfo>)[RECORD]?.data.conflicts?.delete;
  },
  resolve(field: string, value: unknown): Promise<void> {
    const info = (this as unknown as Record<symbol, RecordInfo>)[RECORD];
    if (!info) return Promise.reject(new InvalidValueError("invalidValue", "not a record"));
    return info.collection.resolve(info.data.key, field, value);
  },
  resolveDelete(keep: boolean): Promise<void> {
    const info = (this as unknown as Record<symbol, RecordInfo>)[RECORD];
    if (!info) return Promise.reject(new InvalidValueError("invalidValue", "not a record"));
    return info.collection.resolveDelete(info.data.key, keep);
  },
};

function makeRecord<S extends Shape>(data: RecordData, collection: Collection<S>): RecordOf<S> {
  const descriptors: PropertyDescriptorMap = {
    [RECORD]: { value: { data, collection }, enumerable: false },
  };
  for (const [name, value] of Object.entries(data.values)) {
    descriptors[name] = { value, enumerable: true, writable: true, configurable: true };
  }
  return Object.create(recordPrototype, descriptors) as RecordOf<S>;
}

/**
 * The changes that turn `before` into `after` (`spec/query.md` section 11): records gone are
 * removed, new ones added, those at another index moved, and those with other values changed.
 */
function diff(before: RecordData[], after: RecordData[]): ChangeData[] {
  const oldIndex = new Map(before.map((r, i) => [r.key, i]));
  const newKeys = new Set(after.map((r) => r.key));
  const changes: ChangeData[] = [];
  before.forEach((r, index) => {
    if (!newKeys.has(r.key)) changes.push({ type: "removed", index, key: r.key });
  });
  after.forEach((record, index) => {
    const from = oldIndex.get(record.key);
    if (from === undefined) changes.push({ type: "added", index, record });
    else if (from !== index) changes.push({ type: "moved", key: record.key, from, to: index });
  });
  after.forEach((record, index) => {
    const from = oldIndex.get(record.key);
    if (from !== undefined && !same(before[from], record)) {
      changes.push({ type: "changed", index, record });
    }
  });
  return changes;
}

/** Whether two values are equal, `bigint` and `Uint8Array` included. */
function same(a: unknown, b: unknown): boolean {
  if (a === b) return true;
  if (a instanceof Uint8Array && b instanceof Uint8Array) {
    return a.length === b.length && a.every((x, i) => x === b[i]);
  }
  if (Array.isArray(a) && Array.isArray(b)) {
    return a.length === b.length && a.every((x, i) => same(x, b[i]));
  }
  if (typeof a === "object" && typeof b === "object" && a !== null && b !== null) {
    const ka = Object.keys(a);
    const kb = Object.keys(b);
    return (
      ka.length === kb.length &&
      ka.every(
        (k) =>
          Object.hasOwn(b, k) &&
          same((a as Record<string, unknown>)[k], (b as Record<string, unknown>)[k]),
      )
    );
  }
  return false;
}

/** The state of one live query on the API's side. */
interface LiveState {
  read: ReadKind;
  collection: Collection<Shape>;
  next: (event: Extract<EngineEvent, { type: "live" }>) => void;
  error: ErrorListener | undefined;
  /** The last result delivered. */
  last: RecordData[] | number | undefined;
  /** Started again after the tab holding the database changed: compare the next result. */
  restarting: boolean;
}

/** Reports an error thrown by an app's listener without breaking the database. */
function reportListenerError(error: unknown): void {
  const report = (globalThis as { reportError?: (e: unknown) => void }).reportError;
  if (report) report(error);
  else console.error(error);
}

/**
 * A CairnDB database on this device.
 *
 * Get one with {@link createDatabase}. Each collection is a property of the database
 * (`db.products`), unless its name is taken by a member; {@link Database.collection} reaches
 * every collection by name.
 */
export class Database<S extends Record<string, Shape> = Record<string, never>> {
  /** The database name. */
  readonly name: string;
  readonly #connection: Connection;
  #schemas: SchemaVersion[] = [];
  readonly #rules: string | undefined;
  readonly #collections = new Map<string, Collection<Shape>>();
  readonly #live = new Map<number, LiveState>();
  #nextSubscription = 1;
  readonly #listeners = new Map<keyof DatabaseEvents, Set<(event: never) => void>>();
  /** Exports under way, by stream number. */
  readonly #exports = new Map<number, ReadableStreamDefaultController<Uint8Array>>();
  #nextStream = 1;
  readonly #log: LogOptions | undefined;
  #queryOptions: QueryOptions;
  #closed = false;
  readonly #internals: DatabaseInternals = {
    request: (request) => this.#request(request),
    write: (ops) => this.#write(ops),
    subscribe: (collection, read, query, next, error) =>
      this.#subscribe(collection, read, query, next, error),
    setSchemas: (schemas) => this.#setSchemas([...schemas]),
    queryOptions: () => this.#queryOptions,
  };

  /** @internal Use {@link createDatabase}. */
  constructor(
    name: string,
    connection: Connection,
    rules: string | undefined,
    queryOptions: QueryOptions,
    log?: LogOptions,
  ) {
    this.name = name;
    this.#connection = connection;
    this.#rules = rules;
    this.#queryOptions = queryOptions;
    this.#log = log;
    connection.listen((event) => this.#onEvent(event));
    connection.onRestart((subscription) => {
      const state = this.#live.get(subscription);
      if (state) state.restarting = true;
    });
  }

  /** @internal For the package's own modules. */
  get [internal](): DatabaseInternals {
    return this.#internals;
  }

  /** The schema versions the app gave, oldest first. */
  get schemas(): readonly SchemaVersion[] {
    return this.#schemas;
  }

  /**
   * Adds collections. Each call adds one schema version holding every collection so far, so an
   * app must make the same calls in the same order every time it opens the database. To change
   * a collection, add a schema version with {@link Database.addSchemaVersion}.
   *
   * Experimental: the schema versions this builds are not specified yet, so another language's
   * binding may build different ones for the same calls. Apps that share a database between
   * languages give `schemas` instead.
   *
   * Returns this database, typed with the new collections.
   *
   * @throws {InvalidSchemaError} if a collection already exists, or a schema breaks a rule.
   */
  async addCollections<const C extends CollectionsInput>(
    collections: C,
  ): Promise<DatabaseWith<S & Shapes<C>>> {
    const last = this.#schemas.at(-1);
    const merged: Record<string, CollectionSchema> = { ...last?.collections };
    for (const [name, { schema }] of Object.entries(collections)) {
      if (Object.hasOwn(merged, name)) {
        throw new InvalidSchemaError(
          "invalidSchema",
          `the collection \`${name}\` already exists: add a schema version to change it`,
        );
      }
      merged[name] = schema;
    }
    const version: SchemaVersion = {
      ...(last?.conflicts ? { conflicts: last.conflicts } : {}),
      version: (last?.version ?? 0) + 1,
      collections: merged,
    };
    await this.#setSchemas([...this.#schemas, version]);
    return this as unknown as DatabaseWith<S & Shapes<C>>;
  }

  /**
   * Moves the database to a new schema version (`spec/data-model.md` section 9), the next after
   * the newest it has.
   *
   * @throws {InvalidSchemaError} or {@link SchemaChangeNotAllowedError} if the change is not
   * allowed.
   */
  async addSchemaVersion(schema: SchemaVersion): Promise<this> {
    await this.#setSchemas([...this.#schemas, schema]);
    return this;
  }

  async #setSchemas(schemas: SchemaVersion[]): Promise<void> {
    await this.#request({
      op: "schemas",
      schemas: toJson(schemas, "invalidSchema"),
      rules: this.#rules,
    });
    this.#schemas = schemas;
    const names = new Set(Object.keys(schemas.at(-1)?.collections ?? {}));
    for (const name of this.#collections.keys()) {
      if (!names.has(name)) {
        this.#collections.delete(name);
        delete (this as Record<string, unknown>)[name];
      }
    }
    for (const name of names) {
      if (this.#collections.has(name)) continue;
      this.#collections.set(name, new Collection(this.#internals, name));
      // A name of a member of the database (its fields, its methods, and those every object
      // has, such as toString) stays the member's, as DatabaseWith says.
      if (!(name in this)) {
        Object.defineProperty(this, name, {
          get: () => this.#collections.get(name),
          enumerable: true,
          configurable: true,
        });
      }
    }
  }

  /** The collection `name`. */
  collection<N extends keyof S & string>(name: N): Collection<S[N]>;
  collection(name: string): Collection;
  collection(name: string): unknown {
    const found = this.#collections.get(name);
    if (!found) {
      throw new InvalidValueError("invalidValue", `there is no collection \`${name}\``);
    }
    return found;
  }

  /** The schema version the database runs. */
  async schemaVersion(): Promise<number> {
    return (await this.#request({ op: "schemaVersion" })) as number;
  }

  /**
   * Runs writes as one transaction: all are stored, or none. `body` lists the writes; it must
   * be synchronous, and it cannot read. An item a bulk write leaves out does not stop the
   * transaction (`spec/data-model.md` section 11).
   *
   * A write's result is the key of an insert or upsert, a bulk write's results, else
   * `undefined`. If `body` returns a list of its writes, the transaction resolves with their
   * results in that order, typed:
   *
   * ```ts
   * const [orderKey] = await db.transaction((tx) => {
   *   tx.products.add("tea", "stock", -2);
   *   return [tx.orders.insert({ product: "tea", amount: 2 })];
   * });
   * // orderKey: string
   * ```
   *
   * Otherwise (nothing returned, or a list with no write in it) it resolves with every write's
   * result, in the order they were listed.
   *
   * @throws the first failing write's error, naming its place in the list.
   * @throws {InvalidValueError} if `body` is not synchronous, or returns a list of writes that
   * also holds something else or another transaction's write; nothing is written then.
   */
  transaction<const W extends readonly TransactionWrite<unknown>[]>(
    body: (tx: Transaction<S>) => W,
  ): Promise<TransactionResults<W>>;
  transaction(body: (tx: Transaction<S>) => void): Promise<WriteResult[]>;
  async transaction(body: (tx: Transaction<S>) => unknown): Promise<unknown> {
    const ops: WriteOp[] = [];
    const tx = { collection: (name: string) => transactionCollection(name, ops) };
    for (const name of this.#collections.keys()) {
      if (name !== "collection") {
        Object.defineProperty(tx, name, {
          value: transactionCollection(name, ops),
          enumerable: true,
        });
      }
    }
    const returned: unknown = body(tx as unknown as Transaction<S>);
    if (returned instanceof Promise) {
      throw new InvalidValueError(
        "invalidValue",
        "a transaction's body must be synchronous: list the writes, then await the transaction",
      );
    }
    // A list that holds no write (`items.map(...)` with a block body) is ignored, as before.
    if (!Array.isArray(returned) || !returned.some((w) => w instanceof TransactionWrite)) {
      return this.#write(ops);
    }
    const chosen = returned.map((write: unknown) => TransactionWrite.indexIn(write, ops));
    if (chosen.includes(-1)) {
      throw new InvalidValueError(
        "invalidValue",
        "a transaction's body returns a list of writes it listed, and nothing else in that list",
      );
    }
    const results = await this.#write(ops);
    return chosen.map((index) => results[index]);
  }

  async #write(ops: WriteOp[]): Promise<WriteResult[]> {
    const results = (await this.#request({ op: "write", ops })) as (
      | string
      | null
      | BulkItemData[]
    )[];
    return results.map((r) => (Array.isArray(r) ? r.map(bulkResult) : (r ?? undefined)));
  }

  /**
   * Writes the records of the database, or of the chosen collections, as JSON Lines
   * (`spec/data-model.md` section 12): UTF-8 text, a header line, then one line per record with
   * its current values. Local-only collections are included. In browsers the text comes in
   * chunks as the database writes it; in Node the export is made in full first, then read from
   * the stream, so it needs memory for the whole text.
   *
   * ```ts
   * const text = await new Response(db.export()).text();
   * ```
   *
   * The stream fails with {@link InvalidValueError} for an unknown collection.
   */
  export(options: ExportOptions = {}): ReadableStream<Uint8Array> {
    const stream = this.#nextStream++;
    let controller: ReadableStreamDefaultController<Uint8Array> | undefined;
    const readable = new ReadableStream<Uint8Array>({
      start: (c) => {
        controller = c;
      },
    });
    const c = controller as ReadableStreamDefaultController<Uint8Array>;
    this.#exports.set(stream, c);
    const collections = options.collections ? [...options.collections] : undefined;
    this.#request({ op: "export", collections, stream }).then(
      () => {
        this.#exports.delete(stream);
        c.close();
      },
      (error: unknown) => {
        this.#exports.delete(stream);
        c.error(error);
      },
    );
    return readable;
  }

  /**
   * Reads an export into the database (`spec/data-model.md` section 12), as one transaction:
   * each record is inserted into the collection of the same name, checked like any insert. If
   * any line fails, nothing is stored, and the error's message names the line.
   *
   * @throws {ExistsError} if the database holds a record with a key the export has.
   * @throws {InvalidValueError} if the input is not an export of collections the schema has.
   * @throws {FormatTooNewError} if the export was written in a newer format.
   */
  async import(input: ImportInput): Promise<ImportReport> {
    const chunks = await readChunks(input);
    const records = (await this.#request({ op: "import", chunks })) as number;
    return { records };
  }

  /**
   * Translates again every record whose migration step failed (`spec/migrations.md` section
   * 4.4), for example once the app has fixed a function. A result replaces a failure; a step
   * that still fails is not reported again.
   */
  async retryMigrations(): Promise<void> {
    await this.#request({ op: "retryMigrations" });
  }

  /**
   * Closes the database and deletes this device's copy: its storage and its write-number record
   * (`spec/data-model.md` section 2). Other devices keep their copies. Opening it again creates
   * a new, empty database.
   *
   * @throws {DatabaseLockedError} in browsers, if another tab has the database open; the
   * database stays open then.
   * @throws {StorageError} if a file cannot be removed. The database is closed then; deleting
   * it by its location (the platform's `deleteDatabase`) finishes the work.
   */
  async deleteDatabase(): Promise<void> {
    try {
      await this.#request({ op: "deleteDatabase" });
    } catch (error) {
      // Refused before anything was deleted: the database is still open and usable.
      if (error instanceof CairnDBError && error.code === "databaseLocked") throw error;
      await this.close();
      throw error;
    }
    await this.close();
  }

  /**
   * Turns on or off `requireIndex` and development mode (`spec/query.md` section 10.3) for the
   * reads this database makes from now on. An option left out keeps its value. A live query is
   * checked when it starts; once running, it never fails with `noIndex` and gives no
   * `slowQuery` warning. In browsers each tab's database has its own options, whichever tab
   * holds the database.
   *
   * @throws {StorageError} if the database is closed.
   */
  async setQueryOptions(options: { requireIndex?: boolean; development?: boolean }): Promise<void> {
    if (this.#closed) throw toError({ code: "storage", message: "the database is closed" });
    this.#queryOptions = {
      requireIndex: options.requireIndex ?? this.#queryOptions.requireIndex,
      development: options.development ?? this.#queryOptions.development,
    };
  }

  /** Listens to one kind of event. Returns a function that stops listening. */
  on<K extends keyof DatabaseEvents>(
    type: K,
    listener: (event: DatabaseEvents[K]) => void,
  ): () => void {
    let set = this.#listeners.get(type);
    if (!set) {
      set = new Set();
      this.#listeners.set(type, set);
    }
    set.add(listener as (event: never) => void);
    return () => set.delete(listener as (event: never) => void);
  }

  /**
   * Closes the database. Live queries end: each one's error listener, if it has one, gets a
   * `StorageError` saying the database is closed. Later calls fail.
   */
  async close(): Promise<void> {
    if (this.#closed) return;
    this.#closed = true;
    const closed = toError({ code: "storage", message: "the database is closed" });
    const live = [...this.#live.values()];
    this.#live.clear();
    for (const state of live) {
      // Ended by the app itself: nothing to report without a listener.
      if (state.error) this.#fail(state, closed);
    }
    for (const controller of this.#exports.values()) controller.error(closed);
    this.#exports.clear();
    await this.#connection.close();
  }

  async #request(request: Request): Promise<unknown> {
    if (this.#closed) {
      throw toError({ code: "storage", message: "the database is closed" });
    }
    try {
      return await this.#connection.request(request);
    } catch (error) {
      typed(error);
    }
  }

  #subscribe(
    collection: Collection<Shape>,
    read: ReadKind,
    query: string,
    next: LiveState["next"],
    error: ErrorListener | undefined,
  ): LiveQuery {
    const subscription = this.#nextSubscription++;
    this.#live.set(subscription, {
      read,
      collection,
      next,
      error,
      last: undefined,
      restarting: false,
    });
    this.#request({
      op: "subscribe",
      subscription,
      collection: collection.name,
      query,
      read,
      options: this.#queryOptions,
    }).catch((e: unknown) => {
      const state = this.#live.get(subscription);
      this.#live.delete(subscription);
      if (state) this.#fail(state, e);
    });
    return {
      unsubscribe: () => {
        if (!this.#live.delete(subscription) || this.#closed) return;
        this.#request({ op: "unsubscribe", subscription }).catch(() => {});
      },
    };
  }

  #fail(state: LiveState, error: unknown): void {
    const typedError =
      error instanceof CairnDBError
        ? error
        : isErrorData(error)
          ? toError(error)
          : toError({ code: "storage", message: String(error) });
    if (state.error) {
      try {
        state.error(typedError);
      } catch (e) {
        reportListenerError(e);
      }
    } else {
      reportListenerError(typedError);
    }
  }

  #onEvent(event: EngineEvent): void {
    if (event.type === "live") {
      const state = this.#live.get(event.subscription);
      if (!state) return;
      const result = event.records ?? event.count;
      if (state.restarting) {
        state.restarting = false;
        if (state.last !== undefined && same(state.last, result)) return;
        if (event.records && Array.isArray(state.last)) {
          // A new result after a change of tab: its changes are from the last one delivered.
          event = { ...event, changes: diff(state.last as RecordData[], event.records) };
        }
      }
      state.last = result;
      try {
        state.next(event);
      } catch (e) {
        reportListenerError(e);
      }
      return;
    }
    if (event.type === "ended") {
      const state = this.#live.get(event.subscription);
      this.#live.delete(event.subscription);
      if (state) this.#fail(state, event.error);
      return;
    }
    if (event.type === "exportChunk") {
      this.#exports.get(event.stream)?.enqueue(event.chunk);
      return;
    }
    if (event.type === "log") {
      const log = this.#log;
      if (!log || LOG_LEVELS.indexOf(event.level) > LOG_LEVELS.indexOf(log.level ?? "info")) {
        return;
      }
      try {
        log.callback({
          level: event.level,
          database: event.database,
          event: event.event,
          message: event.message,
        });
      } catch (e) {
        reportListenerError(e);
      }
      return;
    }
    const { type, ...data } = event;
    const listeners = this.#listeners.get(type);
    if (type === "slowQuery" && !listeners?.size && this.#queryOptions.development) {
      console.warn(event.message);
    }
    for (const listener of listeners ?? []) {
      try {
        (listener as (e: unknown) => void)(data);
      } catch (e) {
        reportListenerError(e);
      }
    }
  }
}

/** A bulk item's result as the API gives it. */
function bulkResult(item: BulkItemData): BulkResult {
  return "key" in item ? { ok: true, key: item.key } : { ok: false, error: toError(item.error) };
}

/** A view that covers only part of its buffer, copied, so that sending it copies no more. */
function own(chunk: Uint8Array): Uint8Array {
  return chunk.byteOffset === 0 && chunk.byteLength === chunk.buffer.byteLength
    ? chunk
    : chunk.slice();
}

/** An import's input as a list of UTF-8 chunks, in order. */
async function readChunks(input: ImportInput): Promise<Uint8Array[]> {
  const encoder = new TextEncoder();
  const chunks: Uint8Array[] = [];
  const take = (chunk: unknown) => {
    if (typeof chunk === "string") chunks.push(encoder.encode(chunk));
    else if (chunk instanceof Uint8Array) chunks.push(own(chunk));
    else {
      throw new InvalidValueError(
        "invalidValue",
        "an import reads text: strings or Uint8Array chunks",
      );
    }
  };
  if (typeof input === "string" || input instanceof Uint8Array) {
    take(input);
  } else if (typeof Blob !== "undefined" && input instanceof Blob) {
    take(new Uint8Array(await input.arrayBuffer()));
  } else if (typeof ReadableStream !== "undefined" && input instanceof ReadableStream) {
    const reader = (input as ReadableStream<Uint8Array | string>).getReader();
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      take(value);
    }
  } else if (typeof input === "object" && input !== null && Symbol.asyncIterator in input) {
    for await (const chunk of input as AsyncIterable<Uint8Array | string>) take(chunk);
  } else {
    throw new InvalidValueError(
      "invalidValue",
      "an import reads a string, a Uint8Array, a Blob, a ReadableStream or an async iterable",
    );
  }
  return chunks;
}

function transactionCollection(name: string, ops: WriteOp[]): TransactionCollection {
  /** Lists `op` and returns its {@link TransactionWrite}. */
  // biome-ignore lint/suspicious/noExplicitAny: each method gives its own result type.
  const list = (op: WriteOp): TransactionWrite<any> => new TransactionWrite(ops, ops.push(op) - 1);
  return {
    insert: (values) => list({ op: "insert", collection: name, values }),
    upsert: (values) => list({ op: "upsert", collection: name, values }),
    bulkInsert: (records) => list({ op: "bulkInsert", collection: name, records: [...records] }),
    bulkUpsert: (records) => list({ op: "bulkUpsert", collection: name, records: [...records] }),
    bulkDelete: (keys) => list({ op: "bulkDelete", collection: name, keys: [...keys] }),
    update: (key, values) => list({ op: "update", collection: name, key, values }),
    delete: (key) => list({ op: "delete", collection: name, key }),
    add: (key, field, amount) => list({ op: "add", collection: name, key, field, amount }),
    setAdd: (key, field, value) => list({ op: "setAdd", collection: name, key, field, value }),
    setRemove: (key, field, value) =>
      list({ op: "setRemove", collection: name, key, field, value }),
    resolve: (key, field, value) => list({ op: "resolve", collection: name, key, field, value }),
    resolveDelete: (key, keep) => list({ op: "resolveDelete", collection: name, key, keep }),
    restore: (key, field, write) => list({ op: "restore", collection: name, key, field, write }),
  };
}

/** A query's JSON text, and its cursor apart when it is one this package gave. */
function queryParts(
  query: QueryInput | undefined,
  forCount: boolean,
): [string, string | undefined] {
  const { after, ...rest } = query ?? {};
  if (typeof after === "string") {
    if (forCount) {
      // The cursor is JSON text whose numbers may not fit a JavaScript number: splice it in.
      const body = toJson(rest);
      return [`{"after":${after}${body === "{}" ? "}" : `,${body.slice(1)}`}`, undefined];
    }
    return [toJson(rest), after];
  }
  return [toJson(after === undefined ? rest : { ...rest, after }), undefined];
}

/** A `find` query: run it once with `exec`, or keep it up to date with `subscribe`. */
export class FindQuery<S extends Shape = AnyShape> {
  readonly #collection: Collection<S>;
  readonly #query: QueryInput | undefined;

  /** @internal */
  constructor(collection: Collection<S>, query: QueryInput | undefined) {
    this.#collection = collection;
    this.#query = query;
  }

  /** Runs the query once. */
  async exec(): Promise<Results<S>> {
    const [query, after] = queryParts(this.#query, false);
    const found = (await this.#collection[internal].request({
      op: "find",
      collection: this.#collection.name,
      query,
      after,
      options: this.#collection[internal].queryOptions(),
    })) as { records: RecordData[]; cursor: string | undefined };
    const records = found.records.map((r) => makeRecord(r, this.#collection)) as Results<S>;
    Object.defineProperty(records, "cursor", { value: found.cursor, enumerable: false });
    return records;
  }

  /**
   * Keeps the result up to date: `next` gets the whole result first, then again after each
   * committed transaction that changes it, with the changes since the previous result.
   */
  subscribe(
    next: (records: RecordOf<S>[], changes: LiveChange<S>[]) => void,
    error?: ErrorListener,
  ): LiveQuery {
    const [query] = queryParts(this.#query, true);
    const collection = this.#collection;
    return collection[internal].subscribe(
      collection as unknown as Collection<Shape>,
      "find",
      query,
      (event) => {
        next(
          (event.records ?? []).map((r) => makeRecord(r, collection)),
          event.changes.map((c) => toChange(c, collection)),
        );
      },
      error,
    );
  }
}

/** A `findOne` query. */
export class FindOneQuery<S extends Shape = AnyShape> {
  readonly #collection: Collection<S>;
  readonly #query: QueryInput | undefined;

  /** @internal */
  constructor(collection: Collection<S>, query: QueryInput | undefined) {
    this.#collection = collection;
    this.#query = query;
  }

  /** Runs the query once: the first record `find` would give, or `undefined`. */
  async exec(): Promise<RecordOf<S> | undefined> {
    const [query, after] = queryParts(this.#query, false);
    const found = (await this.#collection[internal].request({
      op: "findOne",
      collection: this.#collection.name,
      query,
      after,
      options: this.#collection[internal].queryOptions(),
    })) as RecordData | undefined;
    return found ? makeRecord(found, this.#collection) : undefined;
  }

  /** Keeps the result up to date, as {@link FindQuery.subscribe}. */
  subscribe(
    next: (record: RecordOf<S> | undefined, changes: LiveChange<S>[]) => void,
    error?: ErrorListener,
  ): LiveQuery {
    const [query] = queryParts(this.#query, true);
    const collection = this.#collection;
    return collection[internal].subscribe(
      collection as unknown as Collection<Shape>,
      "findOne",
      query,
      (event) => {
        const first = event.records?.[0];
        next(
          first ? makeRecord(first, collection) : undefined,
          event.changes.map((c) => toChange(c, collection)),
        );
      },
      error,
    );
  }
}

/** A `count` query. */
export class CountQuery {
  readonly #collection: Collection<Shape>;
  readonly #query: QueryInput | undefined;

  /** @internal */
  constructor(collection: Collection<Shape>, query: QueryInput | undefined) {
    this.#collection = collection;
    this.#query = query;
  }

  /** Runs the query once. */
  async exec(): Promise<number> {
    const [query] = queryParts(this.#query, true);
    return (await this.#collection[internal].request({
      op: "count",
      collection: this.#collection.name,
      query,
      options: this.#collection[internal].queryOptions(),
    })) as number;
  }

  /** Keeps the count up to date. */
  subscribe(next: (count: number) => void, error?: ErrorListener): LiveQuery {
    const [query] = queryParts(this.#query, true);
    return this.#collection[internal].subscribe(
      this.#collection,
      "count",
      query,
      (event) => next(event.count ?? 0),
      error,
    );
  }
}

function toChange<S extends Shape>(change: ChangeData, collection: Collection<S>): LiveChange<S> {
  switch (change.type) {
    case "added":
    case "changed":
      return { ...change, record: makeRecord(change.record, collection) };
    default:
      return change;
  }
}

/** One collection of a database: its writes and reads. */
export class Collection<S extends Shape = AnyShape> {
  /** The collection's name. */
  readonly name: string;
  readonly #database: DatabaseInternals;

  /** @internal */
  constructor(database: DatabaseInternals, name: string) {
    this.#database = database;
    this.name = name;
  }

  /** @internal The database's internals, for the queries of this collection. */
  get [internal](): DatabaseInternals {
    return this.#database;
  }

  async #one(op: WriteOp): Promise<WriteResult> {
    const [result] = await this.#database.write([op]);
    return result;
  }

  /** Inserts a record and returns its key. A key left out is generated (a UUIDv7). */
  async insert(values: S["insert"]): Promise<string> {
    return (await this.#one({ op: "insert", collection: this.name, values })) as string;
  }

  /**
   * Inserts a record, or, if a record with its key exists, changes the fields it gives; the
   * fields it leaves out keep their values (`spec/data-model.md` section 11). Returns the key.
   *
   * @throws {InvalidValueError} if the record has no key, or gives a counter or a set for a
   * record that exists (they change only by additions).
   */
  async upsert(record: UpsertOf<S>): Promise<string> {
    return (await this.#one({ op: "upsert", collection: this.name, values: record })) as string;
  }

  /**
   * Inserts each record, in order, in one transaction. Each gets its own result: its key, or
   * the error that left it out (`exists`, `invalidValue`, `required`, …); the others are stored
   * together. Only a failure of the storage itself fails the whole call.
   */
  async bulkInsert(records: readonly S["insert"][]): Promise<BulkResult[]> {
    const op: WriteOp = { op: "bulkInsert", collection: this.name, records: [...records] };
    return (await this.#one(op)) as BulkResult[];
  }

  /** Upserts each record, as {@link Collection.bulkInsert} inserts them. */
  async bulkUpsert(records: readonly UpsertOf<S>[]): Promise<BulkResult[]> {
    const op: WriteOp = { op: "bulkUpsert", collection: this.name, records: [...records] };
    return (await this.#one(op)) as BulkResult[];
  }

  /** Deletes the record of each key, as {@link Collection.bulkInsert} inserts records. */
  async bulkDelete(keys: readonly string[]): Promise<BulkResult[]> {
    const op: WriteOp = { op: "bulkDelete", collection: this.name, keys: [...keys] };
    return (await this.#one(op)) as BulkResult[];
  }

  /**
   * Changes fields of a record: fields by name, nested objects as objects, or field paths such
   * as `"address.city"`. `null` unsets a field; a property set to `undefined` is left out.
   */
  async update(key: string, values: S["update"]): Promise<void> {
    await this.#one({ op: "update", collection: this.name, key, values });
  }

  /** Deletes a record. */
  async delete(key: string): Promise<void> {
    await this.#one({ op: "delete", collection: this.name, key });
  }

  /**
   * Adds to a counter: a whole number, or for a scaled counter a decimal string such as
   * `"-2.50"`. A negative amount subtracts.
   */
  async add(key: string, field: CounterOf<S>, amount: bigint | number | string): Promise<void> {
    await this.#one({ op: "add", collection: this.name, key, field, amount });
  }

  /** Adds a value to a set. */
  async setAdd<F extends SetOf<S>>(key: string, field: F, value: SetItemOf<S, F>): Promise<void> {
    await this.#one({ op: "setAdd", collection: this.name, key, field, value });
  }

  /** Removes a value from a set. */
  async setRemove<F extends SetOf<S>>(
    key: string,
    field: F,
    value: SetItemOf<S, F>,
  ): Promise<void> {
    await this.#one({ op: "setRemove", collection: this.name, key, field, value });
  }

  /** The record `key`, or `undefined`. */
  async get(key: string): Promise<RecordOf<S> | undefined> {
    const found = (await this.#database.request({ op: "get", collection: this.name, key })) as
      | RecordData
      | undefined;
    return found ? makeRecord(found, this) : undefined;
  }

  /** The records that match `query`, in order. */
  find(query?: QueryInput): FindQuery<S> {
    return new FindQuery(this, query);
  }

  /** The first record `find` would give. */
  findOne(query?: QueryInput): FindOneQuery<S> {
    return new FindOneQuery(this, query);
  }

  /** How many records match `query`. */
  count(query?: QueryInput): CountQuery {
    return new CountQuery(this as unknown as Collection<Shape>, query);
  }

  /** The open conflicts of record `key`; `undefined` if there is no such record. */
  async conflicts(
    key: string,
  ): Promise<{ fields: Record<string, FieldConflict>; delete?: DeleteConflict } | undefined> {
    return (await this.#database.request({ op: "conflicts", collection: this.name, key })) as
      | ConflictsData
      | undefined;
  }

  /** Resolves a field's conflict with `value`: one of the versions, or a new value. */
  async resolve(key: string, field: FieldOf<S>, value: unknown): Promise<void> {
    await this.#one({ op: "resolve", collection: this.name, key, field, value });
  }

  /** Resolves a record's delete conflict: keep the record, or delete it. */
  async resolveDelete(key: string, keep: boolean): Promise<void> {
    await this.#one({ op: "resolveDelete", collection: this.name, key, keep });
  }

  /**
   * Sets `field` of record `key` back to the value the write `write` gave it, taken from a
   * {@link HistoryEntry} (`spec/data-model.md` section 8.3). It is a new, ordinary update: it
   * does not undo later writes, and it can conflict with a concurrent one.
   *
   * @throws {NotFoundError} if record `key` does not exist, or `write` did not set `field` of
   * it. A write the history setting no longer shows can still be restored.
   * @throws {InvalidValueError} if `field` is a counter or a set, or `write` is not a write id.
   * @throws {RequiredError} if the old value leaves a required field empty.
   */
  async restore(key: string, field: FieldOf<S>, write: WriteId): Promise<void> {
    await this.#one({ op: "restore", collection: this.name, key, field, write });
  }

  /** The record's history, oldest first, as far as the collection's history setting keeps it. */
  async history(key: string): Promise<HistoryEntry[]> {
    return (await this.#database.request({
      op: "history",
      collection: this.name,
      key,
    })) as HistoryEntry[];
  }
}

/** Opens a database through `connector`. Used by each platform's `createDatabase`. */
export async function openDatabase<const C extends CollectionsInput>(
  options: DatabaseOptions<C>,
  connector: Connector,
  defaultStorage: StorageKind,
  test?: { time: number; seed: number; deviceByte: number },
): Promise<DatabaseWith<Shapes<C>>> {
  if (options.collections && options.schemas) {
    throw new InvalidValueError("invalidValue", "give `collections` or `schemas`, not both");
  }
  // Checked before anything is stored: browsers name the database's storage after it.
  checkDatabaseName(options.name);
  const storage = options.storage ?? (options.path !== undefined ? "file" : defaultStorage);
  const rules =
    options.rules instanceof URL
      ? options.rules.href
      : typeof options.rules === "string"
        ? options.rules
        : undefined;
  const log = options.log;
  if (log !== undefined && typeof log.callback !== "function") {
    throw new InvalidValueError("invalidValue", "`log.callback` must be a function");
  }
  if (log?.level !== undefined && !LOG_LEVELS.includes(log.level)) {
    throw new InvalidValueError(
      "invalidValue",
      `\`${log.level}\` is not a log level: error, warn, info or debug`,
    );
  }
  const connection = await connector.connect({
    name: options.name,
    storage,
    path: options.path,
    deviceFolder: options.deviceFolder,
    rules: options.rules,
    migrations: options.migrations,
    functionsBuild: options.functionsBuild,
    log: log ? { level: log.level ?? "info", recordData: log.recordData ?? false } : undefined,
    development: options.development ?? false,
    test,
  });
  const db = new Database(
    options.name,
    connection,
    rules,
    { requireIndex: options.requireIndex ?? false, development: options.development ?? false },
    log,
  );
  for (const [type, listener] of Object.entries(options.on ?? {})) {
    if (listener) db.on(type as "quarantine", listener as (event: unknown) => void);
  }
  try {
    if (options.schemas) await db[internal].setSchemas(options.schemas);
    else if (options.collections) await db.addCollections(options.collections);
  } catch (error) {
    await db.close().catch(() => {});
    throw error;
  }
  return db as unknown as DatabaseWith<Shapes<C>>;
}

/**
 * Database names (`spec/data-model.md` section 2). The core checks names too, when it opens a
 * database; this copy checks them first, before a platform makes storage named after one.
 */
const DATABASE_NAME = /^[a-z][a-z0-9_-]{0,63}$/;

/** @throws {InvalidValueError} if `name` is not a database name. */
function checkDatabaseName(name: unknown): void {
  if (typeof name !== "string" || !DATABASE_NAME.test(name)) {
    throw new InvalidValueError(
      "invalidValue",
      `\`${String(name)}\` is not a database name: 1 to 64 of a-z, 0-9, - and _, starting with a letter`,
    );
  }
}

/** Deletes a database that is not open through `connector`. Used by each platform. */
export async function removeDatabase(
  options: DeleteDatabaseOptions,
  connector: Connector,
  defaultStorage: StorageKind,
): Promise<void> {
  checkDatabaseName(options.name);
  const storage = options.storage ?? (options.path !== undefined ? "file" : defaultStorage);
  try {
    await connector.deleteDatabase({
      name: options.name,
      storage,
      path: options.path,
      deviceFolder: options.deviceFolder,
    });
  } catch (error) {
    typed(error);
  }
}
