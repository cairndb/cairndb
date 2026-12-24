/**
 * Runs the storage vectors of `spec/vectors/storage/` (described in `spec/vectors/README.md`)
 * through the JavaScript API: local transactions whose log entries must be the vector's bytes,
 * received entries taken in or refused as the vector says, and exports that must be the vector's
 * lines. The checks that read the database file itself (`forms`, `ids` and `column` steps), and
 * the steps of sync (`snapshot`, `load`, `take` and `restart`), which the JavaScript API does not offer,
 * are counted as skipped: the Rust core's runner makes them. The same code runs in Node
 * (`test/storage-vectors.test.ts`) and in browsers (`browser-test/storage-vectors.spec.ts`), so
 * it imports nothing: the caller passes the API.
 */

/** What the runner needs from `cairndb` and `cairndb/testing`. */
export interface StorageApi {
  // biome-ignore lint/suspicious/noExplicitAny: the database's collections are dynamic here
  createTestDatabase(options: Record<string, unknown>): Promise<any>;
  setTime(db: object, time: number): Promise<void>;
  checkDerivedTables(db: object): Promise<void>;
  deviceId(db: object): Promise<string>;
  entries(db: object): Promise<Uint8Array[]>;
  applyEntries(
    db: object,
    list: Uint8Array[],
  ): Promise<{
    applied: number;
    alreadyHeld: number;
    heldBack: number;
    refused: { index: number; error: { code: string; message: string } }[];
  }>;
  /** Runs after each vector, once its database is closed: to delete its files. */
  cleanup?(): Promise<void>;
}

/** What {@link runStorage} found. */
export interface StorageSummary {
  files: number;
  passed: string[];
  /** Checks of the database file left to the Rust runner, over all vectors. */
  fileChecks: number;
  failed: { id: string; error: string }[];
}

type Json = null | boolean | number | bigint | string | Json[] | { [key: string]: Json };
type Obj = { [key: string]: Json };

function hex(bytes: Uint8Array): string {
  return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
}

function unhex(text: string): Uint8Array {
  const out = new Uint8Array(text.length / 2);
  for (let i = 0; i < out.length; i++) out[i] = Number.parseInt(text.slice(2 * i, 2 * i + 2), 16);
  return out;
}

/** Bytes as the vectors write them: hexadecimal, or parts with runs of one byte. */
function bytes(json: Json): Uint8Array {
  if (typeof json === "string") return unhex(json);
  const parts = ((json as Obj).parts as Json[]).map((part) =>
    typeof part === "string"
      ? unhex(part)
      : new Uint8Array(Number((part as Obj).times)).fill(
          Number.parseInt((part as Obj).byte as string, 16),
        ),
  );
  const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
  let at = 0;
  for (const p of parts) {
    out.set(p, at);
    at += p.length;
  }
  return out;
}

/** A value as the vectors write it: `{"$bytes": hex}` for bytes, `{"$repeat", "times"}` for a long string. */
function value(json: Json | undefined): unknown {
  if (Array.isArray(json)) return json.map(value);
  if (json === undefined || json === null || typeof json !== "object") return json;
  if ("$bytes" in json) return unhex(json.$bytes as string);
  if ("$repeat" in json) return (json.$repeat as string).repeat(Number(json.times));
  return Object.fromEntries(Object.entries(json).map(([k, v]) => [k, value(v)]));
}

async function sha256(data: Uint8Array): Promise<string> {
  return hex(new Uint8Array(await crypto.subtle.digest("SHA-256", data as BufferSource)));
}

function fail(message: string): never {
  throw new Error(message);
}

// biome-ignore lint/suspicious/noExplicitAny: the transaction's collections are dynamic here
function write(tx: any, w: Obj): void {
  const c = tx.collection(w.collection as string);
  const key = w.key as string;
  const field = w.field as string;
  switch (w.op) {
    case "insert":
      c.insert(value(w.values));
      return;
    case "update":
      c.update(key, value(w.values));
      return;
    case "delete":
      c.delete(key);
      return;
    case "add":
      c.add(key, field, value(w.amount));
      return;
    case "setAdd":
      c.setAdd(key, field, value(w.value));
      return;
    case "setRemove":
      c.setRemove(key, field, value(w.value));
      return;
    case "resolve":
      c.resolve(key, field, value(w.value));
      return;
    case "resolveDelete":
      c.resolveDelete(key, w.keep as boolean);
      return;
    default:
      fail(`unknown write ${String(w.op)}`);
  }
}

function code(error: unknown): string {
  return String((error as { code?: unknown }).code ?? error);
}

async function localStep(api: StorageApi, db: object, own: Uint8Array, step: Obj, at: string) {
  await api.setTime(db, Number(step.time));
  const before = await api.entries(db);
  const writes = step.transaction as Obj[];
  let error: unknown;
  try {
    // biome-ignore lint/suspicious/noExplicitAny: the database's collections are dynamic here
    await (db as any).transaction((tx: unknown) => {
      for (const w of writes) write(tx, w);
    });
  } catch (e) {
    error = e;
  }
  const after = await api.entries(db);
  const expect = step.expect as Obj;
  if (typeof expect.error === "string") {
    if (error === undefined) fail(`${at}: the transaction must fail with ${expect.error}`);
    if (code(error) !== expect.error) fail(`${at}: failed with ${code(error)}: ${error}`);
    if (after.length !== before.length) fail(`${at}: a refused transaction wrote an entry`);
    return;
  }
  if (error !== undefined) fail(`${at}: ${error}`);
  if (after.length !== before.length + 1)
    fail(`${at}: ${after.length - before.length} new entries`);
  const entry = new Uint8Array(after[after.length - 1] as Uint8Array);
  const id = await api.deviceId(db);
  if (entry[0] !== 0x86 || entry[1] !== 0x50 || hex(entry.subarray(2, 18)) !== id) {
    fail(`${at}: the entry does not start with the device's id`);
  }
  // The device's own id stands in the vector as `device`.
  entry.set(own, 2);
  const want = bytes(expect.entry as Json);
  if (hex(entry) !== hex(want)) {
    let i = 0;
    while (i < entry.length && entry[i] === want[i]) i++;
    fail(
      `${at}: the entry differs at byte ${i} (lengths ${entry.length} and ${want.length})\n got: ${hex(entry.subarray(0, 4096))}\nwant: ${hex(want.subarray(0, 4096))}`,
    );
  }
  if ((await sha256(want)) !== expect.digest) fail(`${at}: the vector's digest`);
}

async function receiveStep(api: StorageApi, db: object, step: Obj, at: string) {
  const sent = (step.receive as Json[]).map(bytes);
  const before = new Set((await api.entries(db)).map(hex));
  const report = await api.applyEntries(db, sent);
  const held = (await api.entries(db)).map(hex).filter((e) => !before.has(e));
  const expect = step.expect as Obj;
  const got = JSON.stringify({
    applied: report.applied,
    alreadyHeld: report.alreadyHeld,
    heldBack: report.heldBack,
    refused: report.refused.map((r) => ({ index: r.index, error: r.error.code })),
  });
  const want = JSON.stringify({
    applied: Number(expect.applied),
    alreadyHeld: Number(expect.alreadyHeld),
    heldBack: Number(expect.heldBack),
    refused: (expect.refused as Obj[]).map((r) => ({ index: Number(r.index), error: r.error })),
  });
  if (got !== want) {
    const why = report.refused.map((r) => r.error.message).join("; ");
    fail(`${at}: got ${got}, want ${want} (${why})`);
  }
  // What was taken in is held byte for byte as it arrived, and nothing else was stored.
  const sentHex = new Set(sent.map(hex));
  if (held.length !== report.applied || !held.every((e) => sentHex.has(e))) {
    fail(
      `${at}: ${held.length} new entries held, ${report.applied} applied; each must be one sent, unchanged`,
    );
  }
}

async function exportStep(db: object, step: Obj, at: string) {
  const collections = (step.export as Obj).collections as string[] | undefined;
  const conflicts = (step.export as Obj).conflicts === true;
  // biome-ignore lint/suspicious/noExplicitAny: the database's collections are dynamic here
  const stream = (db as any).export({ ...(collections ? { collections } : {}), conflicts });
  const text = await new Response(stream).text();
  const want = (step.expect as string[]).map((line) => `${line}\n`).join("");
  if (text !== want) fail(`${at}: the export differs\n got: ${text}\nwant: ${want}`);
}

/** Imports the step's lines; the report, or the error and the line it names, must be the step's. */
async function importStep(db: object, step: Obj, at: string) {
  const options = step.import as Obj;
  const text =
    typeof options.text === "string"
      ? options.text
      : (options.lines as string[]).map((line) => `${line}\n`).join("");
  const expect = step.expect as Obj;
  const onExisting = (options.onExisting as string | undefined) ?? "fail";
  const maxLineBytes = options.maxLineBytes as number | undefined;
  try {
    // biome-ignore lint/suspicious/noExplicitAny: the database's collections are dynamic here
    const report = await (db as any).import(text, {
      onExisting,
      ...(maxLineBytes === undefined ? {} : { maxLineBytes }),
    });
    if (expect.error !== undefined) {
      return fail(
        `${at}: the import must fail with ${expect.error}; it gave ${JSON.stringify(report)}`,
      );
    }
    const want = { records: expect.records, replaced: expect.replaced, skipped: expect.skipped };
    if (JSON.stringify(report) !== JSON.stringify(want)) {
      fail(`${at}: import report ${JSON.stringify(report)}; want ${JSON.stringify(want)}`);
    }
  } catch (e) {
    if (expect.error === undefined || (e as Error).message.startsWith(`${at}:`)) throw e;
    if (code(e) !== expect.error) fail(`${at}: the import failed with ${code(e)}: ${e}`);
    const message = (e as Error).message;
    if (!message.startsWith(`line ${expect.line}: `)) {
      fail(`${at}: the error must name line ${expect.line}: ${message}`);
    }
  }
}

async function runVector(api: StorageApi, vector: Obj): Promise<number> {
  const id = vector.id as string;
  const schemas = vector.schemas;
  if (vector.open !== undefined) {
    const error = ((vector.open as Obj).error as string) ?? "";
    let db: { close(): Promise<void> };
    try {
      db = await api.createTestDatabase({ device: "A", name: "test", schemas });
    } catch (e) {
      if (code(e) !== error) fail(`${id}: opening failed with ${code(e)}: ${e}`);
      return 0;
    }
    await db.close();
    return fail(`${id}: opening must fail with ${error}`);
  }
  let fileChecks = (vector.forms ? 1 : 0) + (vector.ids ? 1 : 0);
  const db = await api.createTestDatabase({ device: "A", name: "test", schemas });
  try {
    const own = unhex(vector.device as string);
    const steps = (vector.steps ?? []) as Obj[];
    for (const [i, step] of steps.entries()) {
      const at = `${id}: step ${i}${step.note ? ` (${step.note})` : ""}`;
      if ("transaction" in step) await localStep(api, db, own, step, at);
      else if ("receive" in step) await receiveStep(api, db, step, at);
      else if ("export" in step) await exportStep(db, step, at);
      else if ("import" in step) await importStep(db, step, at);
      else if (["column", "snapshot", "load", "take", "restart"].some((k) => k in step))
        fileChecks += 1;
      else fail(`${at}: unknown step`);
      await api.checkDerivedTables(db);
    }
  } finally {
    await db.close();
  }
  return fileChecks;
}

/** Runs every storage vector; a failure is listed, and the others still run. */
export async function runStorage(api: StorageApi, vectors: Obj[]): Promise<StorageSummary> {
  const summary: StorageSummary = { files: vectors.length, passed: [], fileChecks: 0, failed: [] };
  for (const vector of vectors) {
    try {
      summary.fileChecks += await runVector(api, vector);
      summary.passed.push(vector.id as string);
    } catch (error) {
      summary.failed.push({ id: vector.id as string, error: String(error) });
    } finally {
      await api.cleanup?.();
    }
  }
  return summary;
}
