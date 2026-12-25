/**
 * The API apps use: a database, its collections, transactions, events and closing. It runs where
 * the app runs (the page's main thread, or Node) and sends each request to the engine that owns
 * the database (`engine.ts`) through a {@link Connection}. Collections, queries, records, live
 * queries, transactions, export and import, and opening each have their own module.
 */

import { Downloads } from "./attachment-read.ts";
import { Collection } from "./collection.ts";
import { MAX_DELAY } from "./deadline.ts";
import {
  CairnDBError,
  InvalidSchemaError,
  InvalidValueError,
  type ListenerErrorHandler,
  NotSupportedError,
  reportListenerError,
  toError,
  typed,
} from "./errors.ts";
import { type DatabaseInternals, internal } from "./internals.ts";
import { toJson } from "./json.ts";
import { LiveQueries } from "./live.ts";
import { type LogOptions, passLogEntry } from "./log.ts";
import type {
  AttachmentName,
  BulkItemData,
  Connection,
  EngineEvent,
  QueryOptions,
  Request,
  WriteId,
  WriteOp,
} from "./protocol.ts";
import type {
  CollectionSchema,
  CollectionsInput,
  FieldSchema,
  SchemaVersion,
  Shape,
  Shapes,
} from "./schema.ts";
import { DatabaseSync, type PairingEvent, type RecoveryEvent, type SyncStatus } from "./sync.ts";
import type { AdmissionTokenSource } from "./sync-data.ts";
import {
  runTransaction,
  type Transaction,
  type TransactionResults,
  type TransactionWrite,
  type WriteResult,
  writeResults,
} from "./transaction.ts";
import {
  type ExportOptions,
  type ExportStream,
  ExportStreams,
  type ImportInput,
  type ImportOptions,
  type ImportReport,
  importPieces,
  maxLineBytesOption,
  onExistingOption,
} from "./transfer.ts";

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
  /** `db.sync.startOver` has given `done` of `total` transactions their new ids. */
  startOverProgress: { done: number; total: number };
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
  /** Sync's status changed (`spec/sync.md` section 15). */
  syncStatus: SyncStatus;
  /** A step of a pairing (`spec/sync.md` section 9). */
  pairing: PairingEvent;
  /** A step of a recovery with the recovery words (`db.sync.recover`). */
  recovery: RecoveryEvent;
  /** Sync downloaded the content of these attachments: it is on this device now. */
  attachmentDownloaded: { attachments: AttachmentName[] };
  /**
   * The recovery words are needed again, after a restart: for a reset (`change.waitsFor` is
   * `words`), call `db.sync.sendReset`; for a recovery (`needsWords` in the status), call
   * `db.sync.recover`.
   */
  syncIdentityNeeded: Record<string, never>;
  /** The database joined by pairing but was not added in time: it no longer syncs. */
  syncJoinFailed: { error: { code: "pairingFailed"; reason: string } };
  /**
   * `db.sync.create` made the identity but sync could not start: the recovery words came back
   * all the same. Call `db.sync.start` again.
   */
  syncStartFailed: { error: { code: string; message: string } };
}

/**
 * A collection of the newest version as the next version built by `addCollections` holds it
 * (`spec/data-model.md` section 9.5): without its `migrate` list and its fields' `renamedFrom`,
 * which name only what the version before had.
 */
function carriedOver(schema: CollectionSchema): CollectionSchema {
  const { migrate: _, ...kept } = schema;
  return { ...kept, fields: withoutRenames(schema.fields) };
}

function withoutRenames(fields: CollectionSchema["fields"]): CollectionSchema["fields"] {
  const result: Record<string, FieldSchema> = {};
  for (const [name, field] of Object.entries(fields)) {
    const { renamedFrom: _, ...kept } = field;
    result[name] = (
      kept.type === "object" ? { ...kept, fields: withoutRenames(kept.fields) } : kept
    ) as FieldSchema;
  }
  return result;
}

/** The collections of a database typed by `S`, by name. */
export type Collections<S extends Record<string, Shape>> = {
  readonly [K in keyof S]: Collection<S[K]>;
};

/** Whether a collection of `schema` lets its records keep files. */
function turnsOnAttachments(schema: SchemaVersion): boolean {
  return Object.values(schema?.collections ?? {}).some((c) => Boolean(c?.attachments));
}

/** What a database object is given besides its connection. */
interface DatabaseSettings {
  log?: LogOptions | undefined;
  onListenerError?: ListenerErrorHandler | undefined;
  /** Whether the app gave `attachments`. */
  attachments?: boolean | undefined;
  /** The app's `paddingMinimum` of attachments. */
  paddingMinimum?: number | undefined;
  /** The app's `admissionToken` of sync. */
  admissionToken?: AdmissionTokenSource | undefined;
}

/**
 * A CairnDB database on this device.
 *
 * Get one with {@link createDatabase}. Reach a collection through {@link Database.collections}
 * (`db.collections.products`) or by name with {@link Database.collection}.
 */
export class Database<S extends Record<string, Shape> = Record<string, never>> {
  /** The database name. */
  readonly name: string;
  readonly #connection: Connection;
  #schemas: SchemaVersion[] = [];
  readonly #rules: string | undefined;
  readonly #collections = new Map<string, Collection<Shape>>();
  /** {@link Database.collections}: rebuilt whenever the collections change. */
  #collectionsByName: Collections<S> = Object.freeze(Object.create(null));
  readonly #live = new LiveQueries(
    (request) => this.#request(request),
    () => this.#queryOptions,
    () => this.#closed,
    (error) => reportListenerError(error, this.#onListenerError),
  );
  readonly #listeners = new Map<keyof DatabaseEvents, Set<(event: never) => void>>();
  readonly #exports = new ExportStreams();
  readonly #downloads = new Downloads();
  readonly #attachments: boolean;
  readonly #admissionToken: AdmissionTokenSource | undefined;
  readonly #log: LogOptions | undefined;
  readonly #onListenerError: ListenerErrorHandler | undefined;
  #queryOptions: QueryOptions;
  #closed = false;
  /**
   * Sync of this database (`spec/sync.md`): turning it on, pairing, the status. The database
   * must be opened with `sync` from `cairndb/sync`.
   */
  readonly sync: DatabaseSync = new DatabaseSync((request) => this.#request(request));
  readonly #internals: DatabaseInternals;

  /** @internal Opens a database object over `connection`. Apps use {@link createDatabase}. */
  static [internal](
    name: string,
    connection: Connection,
    rules: string | undefined,
    queryOptions: QueryOptions,
    settings: DatabaseSettings,
  ): Database {
    return new Database(name, connection, rules, queryOptions, settings);
  }

  // Private, so that the published types refuse `new Database()`: use `createDatabase`.
  private constructor(
    name: string,
    connection: Connection,
    rules: string | undefined,
    queryOptions: QueryOptions,
    settings: DatabaseSettings,
  ) {
    this.name = name;
    this.#connection = connection;
    this.#rules = rules;
    this.#queryOptions = queryOptions;
    this.#log = settings.log;
    this.#onListenerError = settings.onListenerError;
    this.#attachments = settings.attachments ?? false;
    this.#admissionToken = settings.admissionToken;
    this.#internals = {
      request: (request) => this.#request(request),
      write: (ops) => this.#write(ops),
      subscribe: (collection, read, query, next, error) =>
        this.#live.subscribe(collection, read, query, next, error),
      setSchemas: (schemas) => this.#setSchemas([...schemas]),
      queryOptions: () => this.#queryOptions,
      downloads: this.#downloads,
      paddingMinimum: settings.paddingMinimum,
    };
    connection.listen((event) => this.#onEvent(event));
  }

  /** @internal For the package's own modules. */
  get [internal](): DatabaseInternals {
    return this.#internals;
  }

  /**
   * The collections, by name: `db.collections.products`. Any name works here, even one like a
   * member of an object, such as `toString`. It holds the collections of the moment it is read:
   * after `addCollections` or `addSchemaVersion`, read it again.
   */
  get collections(): Collections<S> {
    return this.#collectionsByName;
  }

  /** The schema versions the app gave, oldest first. */
  get schemas(): readonly SchemaVersion[] {
    return this.#schemas;
  }

  /**
   * Adds collections. Each call adds one schema version holding every collection so far, built
   * by the rule of `spec/data-model.md` section 9.5: the collections of the newest version
   * without their `migrate` lists, its `conflicts` setting, and the new collections. So an app
   * must make the same calls in the same order every time it opens the database, and an app
   * that later writes its versions out writes these same ones first. To change a collection,
   * add a schema version with {@link Database.addSchemaVersion}.
   *
   * Returns this database, typed with the new collections.
   *
   * @throws {InvalidSchemaError} if a collection already exists, or a schema breaks a rule.
   */
  async addCollections<const C extends CollectionsInput>(
    collections: C,
  ): Promise<Database<S & Shapes<C>>> {
    const last = this.#schemas.at(-1);
    const merged: Record<string, CollectionSchema> = {};
    for (const [name, schema] of Object.entries(last?.collections ?? {})) {
      merged[name] = carriedOver(schema);
    }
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
    return this as unknown as Database<S & Shapes<C>>;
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
    if (!this.#attachments && schemas.some(turnsOnAttachments)) {
      // Refused here too, so that it does not hang on whether `encryption` or `sync` happens to
      // load a build that has attachments.
      throw new NotSupportedError(
        "notSupported",
        "the schema turns attachments on: give `attachments` from `cairndb/attachments` to createDatabase",
      );
    }
    await this.#request({
      op: "schemas",
      schemas: toJson(schemas, "invalidSchema"),
      rules: this.#rules,
    });
    this.#schemas = schemas;
    const names = new Set(Object.keys(schemas.at(-1)?.collections ?? {}));
    for (const name of this.#collections.keys()) {
      if (!names.has(name)) this.#collections.delete(name);
    }
    for (const name of names) {
      if (!this.#collections.has(name)) {
        this.#collections.set(name, Collection[internal](this.#internals, name));
      }
    }
    // No prototype, so that every name is a collection's, `toString` and `constructor` too.
    const byName = Object.create(null) as Record<string, Collection<Shape>>;
    for (const [name, collection] of this.#collections) byName[name] = collection;
    this.#collectionsByName = Object.freeze(byName) as unknown as Collections<S>;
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
    return runTransaction(
      this.#collections.keys(),
      body as (tx: Transaction<Record<string, Shape>>) => unknown,
      (ops) => this.#write(ops),
    );
  }

  async #write(ops: WriteOp[]): Promise<WriteResult[]> {
    const results = (await this.#request({ op: "write", ops })) as (
      | string
      | null
      | BulkItemData[]
    )[];
    return writeResults(results);
  }

  /**
   * Writes the records of the database, or of the chosen collections, as JSON Lines
   * (`spec/data-model.md` section 12): UTF-8 text, a header line, then one line per record with
   * its current values (and, with `conflicts: true`, its open conflicts). Local-only collections
   * are included. In browsers the text comes in
   * chunks as the database writes it; in Node the export is made in full first, then read from
   * the stream, so it needs memory for the whole text.
   *
   * ```ts
   * const text = await new Response(db.export()).text();
   * ```
   *
   * What the database set aside (the `quarantine` event) is not in the export: `report` of the
   * stream says how much, and `setAside: true` writes the records with it.
   *
   * The stream fails with {@link InvalidValueError} for an unknown collection.
   */
  export(options: ExportOptions = {}): ExportStream {
    const collections = options.collections ? [...options.collections] : undefined;
    const conflicts = options.conflicts === true;
    const setAside = options.setAside === true;
    return this.#exports.start((stream) =>
      this.#request({ op: "export", collections, conflicts, setAside, stream }),
    );
  }

  /**
   * Reads an export into the database (`spec/data-model.md` section 12), all or nothing, in as
   * many transactions as its size needs: each record is inserted into the collection of the
   * same name, checked like any insert. If any line fails, nothing is stored, and the error's
   * message names the line. `onExisting` says what a record whose key the database holds gets.
   *
   * The input is read a piece of at most 1 MiB at a time. Input larger than that waits in the
   * database until its end has come, and other calls are answered meanwhile; the records show
   * only once the import ends. The last step, which stores the records, makes other calls wait
   * until it ends. For a database kept in a file, the waiting input is in the file,
   * which grows by its size (later changes reuse the space), so a file or stream is never in
   * memory whole; for a database kept in memory, it is in memory.
   *
   * ```ts
   * const report = await db.import(file.stream(), { onExisting: "skip" });
   * ```
   *
   * @throws {ExistsError} with `onExisting: "fail"` (the default), if the database holds a
   * record with a key the export has.
   * @throws {InvalidValueError} if the input is not an export of collections the schema has, a
   * line is longer than `maxLineBytes` or holds more values than it allows, or an option is out
   * of its range.
   * @throws {FormatTooNewError} if the export was written in a newer format.
   * @throws {RequiredError} if a record leaves out a required field that has no default.
   * @throws {CounterOverflowError} with `onExisting: "replace"`, if a counter's total on this
   * device would leave 64 bits.
   * @throws {StorageFullError} if the storage is full. Nothing is stored.
   */
  async import(input: ImportInput, options: ImportOptions = {}): Promise<ImportReport> {
    const onExisting = onExistingOption(options?.onExisting);
    const maxLineBytes = maxLineBytesOption(options?.maxLineBytes);
    const pieces = importPieces(input);
    let first: IteratorResult<Uint8Array>;
    let second: IteratorResult<Uint8Array>;
    try {
      first = await pieces.next();
      second = first.done ? first : await pieces.next();
    } catch (error) {
      await pieces.return(undefined).catch(() => {});
      throw error;
    }
    if (second.done) {
      // All of it in one piece: one request.
      const chunks = first.done ? [] : [first.value];
      return (await this.#request({
        op: "import",
        chunks,
        onExisting,
        maxLineBytes,
      })) as ImportReport;
    }
    let number: number;
    try {
      number = (await this.#request({ op: "importBegin", onExisting, maxLineBytes })) as number;
    } catch (error) {
      await pieces.return(undefined).catch(() => {});
      throw error;
    }
    try {
      await this.#request({ op: "importChunk", import: number, chunk: first.value as Uint8Array });
      await this.#request({ op: "importChunk", import: number, chunk: second.value });
      for await (const chunk of pieces) {
        await this.#request({ op: "importChunk", import: number, chunk });
      }
    } catch (error) {
      await pieces.return(undefined).catch(() => {});
      await this.#request({ op: "importAbort", import: number }).catch(() => {});
      throw error;
    }
    return (await this.#request({ op: "importFinish", import: number })) as ImportReport;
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
   * In browsers, another tab that has the database open refuses this at once. A tab that has just
   * closed may hold the database a moment longer, and a frozen tab does not answer: this waits up
   * to `wait` milliseconds (default 5000) for such a tab to let go.
   *
   * @throws {DatabaseLockedError} in browsers, if another tab has the database open or opens it
   * meanwhile, or a tab that does not answer still holds it after `wait`; the database stays open
   * then.
   * @throws {StorageError} if a file cannot be removed. The database is closed then; deleting
   * it by its location (the platform's `deleteDatabase`) finishes the work.
   * @throws {InvalidValueError} if `wait` is not a whole number, 0 or more; nothing is deleted.
   */
  async deleteDatabase(options: { wait?: number } = {}): Promise<void> {
    const { wait } = options ?? {};
    if (
      wait !== undefined &&
      (typeof wait !== "number" || !Number.isSafeInteger(wait) || wait < 0 || wait > MAX_DELAY)
    ) {
      throw new InvalidValueError(
        "invalidValue",
        `\`wait\` must be a whole number of milliseconds from 0 to ${MAX_DELAY}; got ${String(wait)}`,
      );
    }
    try {
      await this.#request(
        wait === undefined ? { op: "deleteDatabase" } : { op: "deleteDatabase", wait },
      );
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
   * @throws {DatabaseClosedError} if the database is closed.
   */
  async setQueryOptions(options: { requireIndex?: boolean; development?: boolean }): Promise<void> {
    if (this.#closed) throw toError({ code: "databaseClosed", message: "the database is closed" });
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
   * `DatabaseClosedError`. Later calls fail with it.
   */
  async close(): Promise<void> {
    if (this.#closed) return;
    this.#closed = true;
    const closed = toError({ code: "databaseClosed", message: "the database is closed" });
    this.#live.endAll(closed);
    this.#exports.failAll(closed);
    this.#downloads.endAll();
    await this.#connection.close();
  }

  async #request(request: Request): Promise<unknown> {
    if (this.#closed) {
      throw toError({ code: "databaseClosed", message: "the database is closed" });
    }
    try {
      return await this.#connection.request(request);
    } catch (error) {
      typed(error);
    }
  }

  /**
   * Asks the app for the relay's admission token and gives sync the answer. An error of the app's
   * function goes to `onListenerError`; sync hears that there is no token, and asks again later.
   */
  async #giveAdmission(syncId: string): Promise<void> {
    // Another tab, whose app gave the function, answers.
    if (!this.#admissionToken) return;
    let token: Uint8Array | undefined;
    try {
      const given: unknown = await this.#admissionToken(syncId);
      if (!(given instanceof Uint8Array) || given.length === 0) {
        throw new InvalidValueError(
          "invalidValue",
          "`admissionToken` must give the token's bytes, as a Uint8Array",
        );
      }
      token = given;
    } catch (error) {
      reportListenerError(error, this.#onListenerError);
    }
    // The database may have closed meanwhile.
    await this.#request({ op: "sync", call: "giveAdmission", args: [syncId, token] }).catch(
      () => {},
    );
  }

  #onEvent(event: EngineEvent): void {
    switch (event.type) {
      case "live":
        this.#live.deliver(event);
        return;
      case "ended":
        this.#live.ended(event);
        return;
      case "exportChunk":
        this.#exports.chunk(event.stream, event.chunk);
        return;
      case "log":
        passLogEntry(this.#log, event, this.#onListenerError);
        return;
      case "admissionNeeded":
        void this.#giveAdmission(event.syncId);
        return;
      case "attachmentDownloaded":
        this.#downloads.ended(event.attachments);
        break;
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
        reportListenerError(e, this.#onListenerError);
      }
    }
  }
}
