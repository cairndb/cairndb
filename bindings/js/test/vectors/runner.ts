/**
 * Runs the test vectors of `spec/vectors/` (described in `spec/vectors/README.md`) through the
 * JavaScript API: every read, write, sync and live query goes through `cairndb` and
 * `cairndb/testing`, as an app's would. The same code runs in Node (`test/vectors.test.ts`) and
 * in browsers (`browser-test/vectors.spec.ts`), so it imports nothing: the caller passes the API.
 *
 * - Query vectors: the setup (a dataset, or schema and steps), one read, its result; for live
 *   vectors the first result and the update after each step. Every update must differ from the
 *   one before, its changes must turn the previous result into it, and the last one delivered
 *   must equal a fresh run. Reads an index is usable for must be served by one in SQLite's plan.
 * - Merge vectors: devices write and sync; every device must show the expected state, and no
 *   record that is not listed. Two groups are reported as skipped: vectors with `text` fields
 *   wait for collaborative text (decision 24), and vectors whose schemas declare a data
 *   migration (`migrate-*`) wait for the package to bind the core's migration-function
 *   registry, which these vectors' named migrations need.
 */

/** What the runner needs from `cairndb` and `cairndb/testing`. */
export interface Api {
  // biome-ignore lint/suspicious/noExplicitAny: the database's collections are dynamic here
  createTestDatabase(options: Record<string, unknown>): Promise<any>;
  sync(...databases: object[]): Promise<unknown>;
  setTime(db: object, time: number): Promise<void>;
  checkDerivedTables(db: object): Promise<void>;
  explain(
    db: object,
    collection: string,
    query: object,
    read?: "find" | "findOne" | "count",
  ): Promise<{ needsIndex: boolean; indexUsable: boolean; plan: string[] }>;
  /** Custom rules as `createTestDatabase` takes them: functions in Node, a module URL in browsers. */
  rules: unknown;
  /** Runs after each vector, once its databases are closed: to delete their files. */
  cleanup?(): Promise<void>;
}

type Json = null | boolean | number | bigint | string | Json[] | { [key: string]: Json };

/** Parses JSON, keeping whole numbers beyond 2^53 exact as `bigint`. */
export function parseJson(text: string): Json {
  let i = 0;
  const fail = (what: string): never => {
    throw new SyntaxError(`JSON: ${what} at ${i}`);
  };
  const space = () => {
    while (i < text.length && " \t\n\r".includes(text.charAt(i))) i++;
  };
  const value = (): Json => {
    space();
    const c = text.charAt(i);
    if (c === "{") {
      i++;
      const object: { [key: string]: Json } = {};
      space();
      if (text.charAt(i) === "}") {
        i++;
        return object;
      }
      for (;;) {
        space();
        const key = string();
        space();
        if (text.charAt(i++) !== ":") fail("expected :");
        object[key] = value();
        space();
        const next = text.charAt(i++);
        if (next === "}") return object;
        if (next !== ",") fail("expected , or }");
      }
    }
    if (c === "[") {
      i++;
      const array: Json[] = [];
      space();
      if (text.charAt(i) === "]") {
        i++;
        return array;
      }
      for (;;) {
        array.push(value());
        space();
        const next = text.charAt(i++);
        if (next === "]") return array;
        if (next !== ",") fail("expected , or ]");
      }
    }
    if (c === '"') return string();
    if (text.startsWith("true", i)) {
      i += 4;
      return true;
    }
    if (text.startsWith("false", i)) {
      i += 5;
      return false;
    }
    if (text.startsWith("null", i)) {
      i += 4;
      return null;
    }
    const match = /^-?(0|[1-9][0-9]*)(\.[0-9]+)?([eE][+-]?[0-9]+)?/.exec(text.slice(i));
    if (!match) return fail("unexpected character");
    i += match[0].length;
    if (match[2] === undefined && match[3] === undefined) {
      const n = Number(match[0]);
      return Number.isSafeInteger(n) ? n : BigInt(match[0]);
    }
    return Number(match[0]);
  };
  const string = (): string => {
    if (text.charAt(i) !== '"') fail("expected a string");
    const start = i;
    i++;
    while (text.charAt(i) !== '"') {
      if (i >= text.length) fail("unterminated string");
      if (text.charAt(i) === "\\") i++;
      i++;
    }
    i++;
    return JSON.parse(text.slice(start, i)) as string;
  };
  const result = value();
  space();
  if (i !== text.length) fail("trailing text");
  return result;
}

type Obj = { [key: string]: Json };

function isObj(value: unknown): value is Obj {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** A value read from a database, in the vector form: `undefined` becomes `null`. */
function vectorForm(value: unknown): unknown {
  if (value === undefined || value === null) return null;
  if (value instanceof Uint8Array) return [...value];
  if (Array.isArray(value)) return value.map(vectorForm);
  if (typeof value === "object") {
    const out: Record<string, unknown> = {};
    for (const [k, v] of Object.entries(value)) out[k] = vectorForm(v);
    return out;
  }
  return value;
}

/** Equality as the vectors mean it: numbers by value, whatever their JavaScript type. */
export function same(a: unknown, b: unknown): boolean {
  if (
    (typeof a === "number" || typeof a === "bigint") &&
    (typeof b === "number" || typeof b === "bigint")
  ) {
    if (typeof a === "bigint" && typeof b === "bigint") return a === b;
    if (typeof a === "number" && typeof b === "number") return a === b;
    const n = (typeof a === "number" ? a : b) as number;
    const big = (typeof a === "bigint" ? a : b) as bigint;
    return Number.isInteger(n) && BigInt(n) === big;
  }
  if (Array.isArray(a) && Array.isArray(b)) {
    return a.length === b.length && a.every((x, i) => same(x, b[i]));
  }
  if (isObj(a) && isObj(b)) {
    const ka = Object.keys(a);
    return (
      ka.length === Object.keys(b).length &&
      ka.every((k) => Object.hasOwn(b, k) && same(a[k], b[k]))
    );
  }
  return a === b;
}

function show(value: unknown): string {
  return JSON.stringify(value, (_k, v: unknown) => (typeof v === "bigint" ? `${v}n` : v));
}

function check(ok: boolean, message: () => string): void {
  if (!ok) throw new Error(message());
}

/** The letter of a device id: its first byte. */
function letter(device: string): string {
  return String.fromCharCode(Number.parseInt(device.slice(0, 2), 16));
}

/** Declares `text` fields as `string`; returns whether there was one. */
function textAsString(json: Json): boolean {
  if (Array.isArray(json)) return json.map(textAsString).includes(true);
  if (!isObj(json)) return false;
  let found = false;
  if (json.type === "text") {
    json.type = "string";
    found = true;
  }
  for (const value of Object.values(json)) found = textAsString(value) || found;
  return found;
}

function hasText(json: Json): boolean {
  if (Array.isArray(json)) return json.some(hasText);
  if (!isObj(json)) return false;
  return json.type === "text" || Object.values(json).some(hasText);
}

// biome-ignore lint/suspicious/noExplicitAny: test databases with dynamic collections
type Db = any;

/** The highest test seed; each device gets the next. */
async function openDevices(api: Api, schemas: Json[], names: string[]): Promise<Map<string, Db>> {
  const devices = new Map<string, Db>();
  for (const name of names) {
    devices.set(name, await api.createTestDatabase({ device: name, schemas, rules: api.rules }));
  }
  return devices;
}

async function closeAll(devices: Map<string, Db>): Promise<void> {
  for (const db of devices.values()) await db.close();
}

/** Runs one write step on its device. */
async function runWrite(api: Api, db: Db, step: Obj): Promise<void> {
  await api.setTime(db, Number(step.time ?? 0));
  const collection = db.collection(step.collection as string);
  const key = step.key as string;
  const field = step.field as string;
  switch (step.op) {
    case "insert":
      await collection.insert(step.values);
      return;
    case "update":
      await collection.update(key, step.values);
      return;
    case "delete":
      await collection.delete(key);
      return;
    case "add":
      await collection.add(key, field, step.amount);
      return;
    case "setAdd":
      await collection.setAdd(key, field, step.value);
      return;
    case "setRemove":
      await collection.setRemove(key, field, step.value);
      return;
    case "resolve":
      await collection.resolve(key, field, step.value);
      return;
    case "resolveDelete":
      await collection.resolveDelete(key, step.keep);
      return;
    default:
      throw new Error(`the step ${show(step.op)} is not a write`);
  }
}

/** Runs one step: a sync, a check, a schema move or a write. */
async function runStep(
  api: Api,
  id: string,
  devices: Map<string, Db>,
  step: Obj,
  index: number,
  checkTables: boolean,
): Promise<void> {
  if (Array.isArray(step.sync)) {
    const dbs = (step.sync as string[]).map((n) => devices.get(n));
    await api.sync(...dbs);
    if (checkTables) for (const db of dbs) await api.checkDerivedTables(db);
    return;
  }
  if (Array.isArray(step.check)) {
    for (const name of step.check as string[]) {
      await checkState(id, name, devices.get(name), step.expect as Obj);
    }
    return;
  }
  const name = (step.device as string | undefined) ?? "A";
  const db = devices.get(name);
  let error: unknown;
  try {
    if (step.op === "migrate") await db.addSchemaVersion(step.schema);
    else await runWrite(api, db, step);
  } catch (e) {
    error = e;
  }
  const expected = step.expectError as string | undefined;
  const code = (error as { code?: string } | undefined)?.code;
  if (expected !== undefined) {
    check(
      code === expected,
      () => `${id}: step ${index} should fail with ${expected}, got ${show(code ?? error)}`,
    );
  } else if (error !== undefined) {
    throw new Error(`${id}: step ${index} failed: ${(error as Error).message ?? show(error)}`);
  }
  if (checkTables) await api.checkDerivedTables(db);
}

/** A record's conflicts in the vector form. */
async function conflictsForm(db: Db, collection: string, key: string): Promise<[Obj, unknown]> {
  const conflicts = await db.collection(collection).conflicts(key);
  const fields: Obj = {};
  for (const [path, c] of Object.entries(
    conflicts.fields as Record<
      string,
      { base: unknown; versions: { value: unknown; device: string; time: number }[] }
    >,
  )) {
    fields[path] = {
      base: vectorForm(c.base),
      versions: c.versions.map((v) => ({
        value: vectorForm(v.value),
        device: letter(v.device),
        time: v.time,
      })),
    } as Json;
  }
  const deletes = (conflicts.delete?.deletes ?? []) as { device: string; time: number }[];
  const last = deletes.at(-1);
  return [fields, last ? { device: letter(last.device), time: last.time } : null];
}

/** Checks the state a device shows against a vector's `expect`. */
async function checkState(id: string, device: string, db: Db, expect: Obj): Promise<void> {
  for (const [collection, records] of Object.entries(expect)) {
    const listed = new Set<string>();
    for (const [key, record] of Object.entries(records as Obj)) {
      const expected = record as Obj;
      const exists = expected.exists !== false;
      const actual = await db.collection(collection).get(key);
      const where = `${id}: device ${device}: \`${key}\``;
      if (!exists) {
        check(
          actual === undefined,
          () => `${where} should not exist, holds ${show(vectorForm({ ...actual }))}`,
        );
        continue;
      }
      listed.add(key);
      check(actual !== undefined, () => `${where} should exist`);
      const values = vectorForm({ ...actual });
      check(
        same(values, expected.values),
        () => `${where} holds ${show(values)}, expected ${show(expected.values)}`,
      );
      const [fields, deleteConflict] = await conflictsForm(db, collection, key);
      const expectedFields = (expected.conflicts ?? {}) as Json;
      check(
        same(fields, expectedFields),
        () => `${where} has conflicts ${show(fields)}, expected ${show(expectedFields)}`,
      );
      const expectedDelete = expected.deleteConflict ?? null;
      check(
        same(deleteConflict, expectedDelete),
        () =>
          `${where} has delete conflict ${show(deleteConflict)}, expected ${show(expectedDelete)}`,
      );
      const inConflict = expected.conflicts !== undefined || expected.deleteConflict !== undefined;
      check(actual.inConflict === inConflict, () => `${where} inConflict is ${actual.inConflict}`);
    }
    // A record the device holds that is not listed must not exist.
    const all = await db.collection(collection).find().exec();
    for (const record of all) {
      const key = String(keyOf(db, collection, record));
      check(listed.has(key), () => `${id}: device ${device}: \`${key}\` exists but is not listed`);
    }
  }
}

/** A record's primary key, by the newest schema. */
function keyOf(db: Db, collection: string, record: Record<string, unknown>): unknown {
  const schemas = db.schemas as { collections: Record<string, { primaryKey: string }> }[];
  const primaryKey = schemas.at(-1)?.collections[collection]?.primaryKey ?? "id";
  return record[primaryKey];
}

function usesMigrations(vector: Obj): boolean {
  const declares = (schema: Json | undefined) =>
    isObj(schema) &&
    isObj(schema.collections) &&
    Object.values(schema.collections).some((c) => isObj(c) && c.migrate !== undefined);
  return declares(vector.schema) || ((vector.steps ?? []) as Obj[]).some((s) => declares(s.schema));
}

/** The outcome of one vector. */
export type Outcome = "passed" | "live" | "text" | "migrations";

/** Runs one merge vector. */
export async function runMergeVector(api: Api, vector: Obj): Promise<Outcome> {
  const id = vector.id as string;
  if (
    hasText(vector.schema ?? null) ||
    ((vector.steps ?? []) as Obj[]).some((s) => hasText(s.schema ?? null))
  ) {
    return "text";
  }
  if (usesMigrations(vector)) return "migrations";
  const devices = await openDevices(api, [vector.schema as Json], vector.devices as string[]);
  try {
    for (const [index, step] of (vector.steps as Obj[]).entries()) {
      await runStep(api, id, devices, step, index, true);
    }
    for (const [name, db] of devices) await checkState(id, name, db, vector.expect as Obj);
  } finally {
    await closeAll(devices);
  }
  return "passed";
}

/** A read's result in the vector form. */
async function readResult(db: Db, read: string, collection: string, query: Json): Promise<Obj> {
  try {
    const c = db.collection(collection);
    if (read === "count") return { count: await c.count(query).exec() };
    const records =
      read === "find"
        ? [...(await c.find(query).exec())]
        : [await c.findOne(query).exec()].filter((r) => r !== undefined);
    for (const record of records) {
      check(
        record.inConflict ===
          (Object.keys(record.conflicts).length > 0 || record.deleteConflict !== undefined),
        () => "a record in conflict must carry its conflicts",
      );
    }
    return resultForm(db, collection, records);
  } catch (error) {
    const code = (error as { code?: string }).code;
    if (code === undefined) throw error;
    return { error: code };
  }
}

function resultForm(db: Db, collection: string, records: Record<string, unknown>[]): Obj {
  return {
    keys: records.map((r) => keyOf(db, collection, r)) as Json,
    records: records.map((r) => vectorForm({ ...r })) as Json,
  };
}

function matches(actual: Obj, expect: Obj): boolean {
  return Object.entries(expect).every(([k, v]) => actual[k] !== undefined && same(actual[k], v));
}

/** Whether SQLite's plan reads the record table through an index (as the Rust runner checks). */
function planUsesIndex(plan: string[], sorted: boolean): boolean {
  const searches = plan.some((line) => line.startsWith("SEARCH ") || line === "MULTI-INDEX OR");
  const scansInOrder =
    sorted &&
    plan.some((line) => line.startsWith("SCAN r USING ") || line === "SCAN r") &&
    !plan.includes("USE TEMP B-TREE FOR ORDER BY");
  return searches || scansInOrder;
}

interface LiveEvent {
  records: Record<string, unknown>[] | undefined;
  count: number | undefined;
  changes: {
    type: string;
    index?: number;
    key?: string;
    from?: number;
    to?: number;
    record?: Record<string, unknown>;
  }[];
}

/** Applies a live update's changes to the previous records (`spec/query.md` section 11). */
function applyChanges(
  db: Db,
  collection: string,
  old: Record<string, unknown>[],
  changes: LiveEvent["changes"],
): Record<string, unknown>[] {
  const out = new Set<unknown>();
  const inserts: [number, Record<string, unknown>][] = [];
  for (const change of changes) {
    if (change.type === "removed") out.add(change.key);
    else if (change.type === "moved") {
      out.add(change.key);
      inserts.push([change.to as number, old[change.from as number] as Record<string, unknown>]);
    } else if (change.type === "added")
      inserts.push([change.index as number, change.record as Record<string, unknown>]);
  }
  const list = old.filter((r) => !out.has(keyOf(db, collection, r)));
  inserts.sort((a, b) => a[0] - b[0]);
  for (const [index, record] of inserts) list.splice(index, 0, record);
  for (const change of changes) {
    if (change.type === "changed")
      list[change.index as number] = change.record as Record<string, unknown>;
  }
  return list;
}

/** Runs one query vector. */
export async function runQueryVector(
  api: Api,
  vector: Obj,
  datasets: Map<string, Obj>,
): Promise<Outcome> {
  const id = vector.id as string;
  const names = (vector.devices as string[] | undefined) ?? ["A"];
  const dataset =
    typeof vector.dataset === "string" ? (datasets.get(vector.dataset) as Obj) : undefined;
  let schema = vector.schema as Json;
  if (dataset) {
    schema = structuredClone(dataset.schema) as Json;
    textAsString(schema);
  }
  const devices = await openDevices(api, [schema], names);
  try {
    if (dataset) {
      const a = devices.get("A");
      for (const [collection, records] of Object.entries(dataset.records as Obj)) {
        for (const [i, record] of (records as Json[]).entries()) {
          await api.setTime(a, 1000 * (i + 1));
          await a.collection(collection).insert(record);
        }
      }
      await api.sync(...devices.values());
    }
    const first = devices.get(names[0] as string);
    const options = vector.options as Obj | undefined;
    if (options) await first.setQueryOptions({ requireIndex: options.requireIndex === true });
    for (const [index, step] of ((vector.steps ?? []) as Obj[]).entries()) {
      await runStep(api, id, devices, step, index, false);
    }
    const read = vector.read as string;
    const collection = vector.collection as string;
    const query = vector.query as Json;
    const actual = await readResult(first, read, collection, query);
    check(
      matches(actual, vector.expect as Obj),
      () => `${id}: got ${show(actual)}, expected ${show(vector.expect)}`,
    );
    if (actual.error === undefined) {
      const explained = await api.explain(first, collection, query as object, read as "find");
      if (explained.needsIndex && explained.indexUsable) {
        check(
          planUsesIndex(explained.plan, isObj(query) && query.sort !== undefined),
          () => `${id}: an index is usable, but SQLite's plan reads none: ${show(explained.plan)}`,
        );
      }
    }
    const live = vector.live as Obj[] | undefined;
    if (!live) return "passed";
    const events: LiveEvent[] = [];
    let failure: unknown;
    const c = first.collection(collection);
    const push = (
      records: Record<string, unknown>[] | undefined,
      count: number | undefined,
      changes: LiveEvent["changes"],
    ) => events.push({ records, count, changes });
    const onError = (e: unknown) => {
      failure = e;
    };
    if (read === "find")
      c.find(query).subscribe(
        (r: Record<string, unknown>[], ch: LiveEvent["changes"]) => push(r, undefined, ch),
        onError,
      );
    else if (read === "findOne")
      c.findOne(query).subscribe(
        (r: Record<string, unknown> | undefined, ch: LiveEvent["changes"]) =>
          push(r ? [r] : [], undefined, ch),
        onError,
      );
    else c.count(query).subscribe((n: number) => push(undefined, n, []), onError);
    // A round trip after subscribing: the first result arrives before its reply.
    await first.schemaVersion();
    let previous: LiveEvent | undefined;
    const take = (): LiveEvent[] => {
      check(
        failure === undefined,
        () => `${id}: the live query ended: ${show((failure as Error)?.message ?? failure)}`,
      );
      const taken = events.splice(0);
      for (const event of taken) {
        if (previous) {
          check(
            !same(liveForm(first, collection, event), liveForm(first, collection, previous)),
            () => `${id}: an update equal to the one before`,
          );
        }
        if (event.records) {
          const replayed = applyChanges(first, collection, previous?.records ?? [], event.changes);
          check(
            same(
              resultForm(first, collection, replayed),
              resultForm(first, collection, event.records),
            ),
            () => `${id}: the changes do not give the new result`,
          );
        }
        previous = event;
      }
      return taken;
    };
    const firsts = take();
    check(firsts.length === 1, () => `${id}: ${firsts.length} first results`);
    check(
      matches(liveForm(first, collection, previous as LiveEvent), vector.expect as Obj),
      () => `${id}: first result ${show(liveForm(first, collection, previous as LiveEvent))}`,
    );
    for (const [i, entry] of live.entries()) {
      await runStep(api, id, devices, entry.step as Obj, i, false);
      await first.schemaVersion();
      const updates = take();
      if (entry.expect === null) {
        check(
          updates.length === 0,
          () => `${id}: after live step ${i}: got ${updates.length} updates`,
        );
      } else {
        check(updates.length === 1, () => `${id}: after live step ${i}: ${updates.length} updates`);
        const got = liveForm(first, collection, previous as LiveEvent);
        check(
          matches(got, entry.expect as Obj),
          () => `${id}: after live step ${i}: got ${show(got)}, expected ${show(entry.expect)}`,
        );
      }
      const fresh = await readResult(first, read, collection, query);
      check(
        matches(liveForm(first, collection, previous as LiveEvent), fresh),
        () =>
          `${id}: after live step ${i}: the last update differs from a fresh run ${show(fresh)}`,
      );
    }
    return "live";
  } finally {
    await closeAll(devices);
  }
}

function liveForm(db: Db, collection: string, event: LiveEvent): Obj {
  if (event.count !== undefined) return { count: event.count };
  return resultForm(db, collection, event.records ?? []);
}

/** `test.max`, the custom rule the merge vectors use: the greatest of the versions' values. */
export function testMax(input: { versions: { value: unknown }[] }): unknown {
  let best: number | bigint | undefined;
  for (const { value } of input.versions) {
    if (typeof value !== "number" && typeof value !== "bigint") continue;
    if (best === undefined || value > best) best = value;
  }
  if (best === undefined) throw new Error("test.max needs numbers");
  return typeof best === "bigint" ? Number(best) : best;
}

/** The summary of a whole run. */
export interface Summary {
  files: number;
  passed: string[];
  live: string[];
  text: string[];
  migrations: string[];
  failed: { id: string; message: string }[];
}

/** Runs every vector of a kind, collecting failures instead of stopping at the first. */
export async function runAll(
  api: Api,
  kind: "query" | "merge",
  vectors: Obj[],
  datasets: Map<string, Obj> = new Map(),
): Promise<Summary> {
  const summary: Summary = {
    files: vectors.length,
    passed: [],
    live: [],
    text: [],
    migrations: [],
    failed: [],
  };
  for (const vector of vectors) {
    const id = vector.id as string;
    try {
      const outcome =
        kind === "query"
          ? await runQueryVector(api, vector, datasets)
          : await runMergeVector(api, vector);
      summary[outcome].push(id);
    } catch (error) {
      summary.failed.push({ id, message: error instanceof Error ? error.message : show(error) });
    }
    await api.cleanup?.();
  }
  return summary;
}
