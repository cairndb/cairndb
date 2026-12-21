/**
 * Runs the attachment vectors of `spec/vectors/attachments/` (described in
 * `spec/vectors/README.md`, "Attachment vectors") through the JavaScript API, in Node
 * (`test/attachment-vectors.test.ts`) and in browsers (`browser-test/attachment-vectors.spec.ts`),
 * so it imports nothing: the caller passes the API.
 *
 * - `merge-*`: devices put, remove and resolve attachments and sync; every device must show the
 *   expected attachments and conflicts, and read the content of each one it holds.
 * - `received-*`: entries taken in or refused as the vector says.
 * - `encoding-*`: puts and removals whose log entries must be the vector's bytes. The API never
 *   gives an attachment's key or address, nor takes one, so those 64 bytes of each put, which are
 *   random here, are left out of the comparison; the vector's own entries must be taken in and
 *   show the same attachments. The keys and streams are tested by the encryption vectors.
 */

/** What the runner needs from `cairndb` and `cairndb/testing`. */
export interface AttachmentsApi {
  /** Opens a test database that holds attachments. */
  // biome-ignore lint/suspicious/noExplicitAny: the database's collections are dynamic here
  createTestDatabase(options: Record<string, unknown>): Promise<any>;
  sync(...databases: object[]): Promise<unknown>;
  setTime(db: object, time: number): Promise<void>;
  checkDerivedTables(db: object): Promise<void>;
  entries(db: object): Promise<Uint8Array[]>;
  applyEntries(
    db: object,
    list: Uint8Array[],
  ): Promise<{
    applied: number;
    alreadyHeld: number;
    heldBack: number;
    refused: { index: number; error: { code: string } }[];
  }>;
  /** Runs after each vector, once its databases are closed: to delete their files. */
  cleanup?(): Promise<void>;
}

// biome-ignore lint/suspicious/noExplicitAny: the vectors' JSON, and a database whose collections are dynamic
type Any = any;

const TEXT = new TextEncoder();

function hex(bytes: Uint8Array): string {
  return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
}

function unhex(text: string): Uint8Array {
  return Uint8Array.from(text.match(/../g) ?? [], (b) => Number.parseInt(b, 16));
}

async function sha256(bytes: Uint8Array): Promise<string> {
  return hex(new Uint8Array(await crypto.subtle.digest("SHA-256", bytes as BufferSource)));
}

/** `value` as JSON with sorted keys, to compare two of them. */
function text(value: unknown): string {
  return JSON.stringify(value, (_, v) =>
    v !== null && typeof v === "object" && !Array.isArray(v)
      ? Object.fromEntries(Object.entries(v).sort(([a], [b]) => (a < b ? -1 : 1)))
      : v,
  );
}

function check(at: string, actual: unknown, expected: unknown): void {
  if (text(actual) !== text(expected)) {
    throw new Error(`${at}:\n got: ${text(actual)}\nwant: ${text(expected)}`);
  }
}

/** The contents a vector puts, by their hash, to name them back. */
class Contents {
  readonly #byHash = new Map<string, string>();

  async add(content: string): Promise<Uint8Array> {
    const bytes = TEXT.encode(content);
    this.#byHash.set(await sha256(bytes), content);
    return bytes;
  }

  form(info: { type: string; hash: string } | undefined): unknown {
    return info ? { mediaType: info.type, content: this.#byHash.get(info.hash) } : null;
  }
}

/** Checks that `db` shows the attachments `expect` lists, and what it holds of their content. */
async function checkState(at: string, db: Any, contents: Contents, expect: Any): Promise<void> {
  for (const [name, records] of Object.entries<Any>(expect)) {
    const collection = db.collection(name);
    for (const [key, record] of Object.entries<Any>(records)) {
      const where = `${at}: \`${key}\``;
      const found = await collection.get(key);
      check(`${where} exists`, found !== undefined, record.exists !== false);
      if (!found) continue;
      check(`${where}: values`, { ...found }, record.values);
      const attachments: Record<string, unknown> = {};
      // A collection that does not turn attachments on refuses to list them.
      const list = await collection.attachments(key).catch((error: Any) => {
        if (record.attachments || !/does not turn attachments on/.test(error.message)) throw error;
        return [];
      });
      for (const attachment of list) {
        attachments[attachment.id] = contents.form(attachment);
        if (attachment.state === "local") {
          const blob = await collection.readAttachment(key, attachment.id, { as: "blob" });
          check(`${where}: content`, await blob.text(), record.attachments[attachment.id].content);
        } else {
          check(
            `${where}: state`,
            [attachment.state, attachment.reason],
            ["unavailable", "noStore"],
          );
        }
      }
      check(`${where}: attachments`, attachments, record.attachments ?? {});
      const conflicts: Record<string, unknown> = {};
      for (const [id, c] of Object.entries<Any>(await collection.attachmentConflicts(key))) {
        conflicts[id] = {
          base: contents.form(c.base),
          versions: c.versions.map((v: Any) => ({
            value: contents.form(v.value),
            device: String.fromCharCode(Number.parseInt(v.device.slice(0, 2), 16)),
            time: v.time,
          })),
        };
      }
      check(`${where}: conflicts`, conflicts, record.attachmentConflicts ?? {});
      check(
        `${where}: in conflict`,
        found.inConflict,
        ["conflicts", "deleteConflict", "attachmentConflicts"].some((k) => k in record),
      );
    }
  }
}

async function writeStep(db: Any, contents: Contents, step: Any): Promise<void> {
  const collection = db.collection(step.collection);
  const prepare = async (put: Any) =>
    collection.prepareAttachment(await contents.add(put.content), { type: put.mediaType });
  switch (step.op) {
    case "insert": {
      const attachments: Record<string, unknown> = {};
      for (const [id, put] of Object.entries(step.attachments ?? {})) {
        attachments[id] = await prepare(put);
      }
      await collection.insert(step.values, { attachments });
      return;
    }
    case "update":
      return collection.update(step.key, step.values);
    case "delete":
      return collection.delete(step.key);
    case "resolveDelete":
      return collection.resolveDelete(step.key, step.keep);
    case "putAttachment":
      return collection.putAttachment(step.key, step.id, await contents.add(step.content), {
        type: step.mediaType,
      });
    case "removeAttachment":
      return collection.removeAttachment(step.key, step.id);
    case "resolveAttachment":
      return collection.resolveAttachment(
        step.key,
        step.id,
        step.value === null ? null : await prepare(step.value),
      );
    default:
      throw new Error(`the step \`${step.op}\` is not a write`);
  }
}

async function mergeVector(api: AttachmentsApi, vector: Any): Promise<void> {
  const devices = new Map<string, Any>();
  const contents = new Contents();
  try {
    for (const device of vector.devices) {
      devices.set(device, await api.createTestDatabase({ device, schemas: [vector.schema] }));
    }
    for (const [index, step] of vector.steps.entries()) {
      const at = `step ${index}`;
      if (step.sync) {
        await api.sync(...step.sync.map((d: string) => devices.get(d)));
      } else if (step.check) {
        for (const d of step.check) {
          await checkState(`${at}: ${d}`, devices.get(d), contents, step.expect);
        }
      } else {
        const db = devices.get(step.device);
        await api.setTime(db, step.time);
        const failed = await writeStep(db, contents, step).then(
          () => undefined,
          (error) => error.code ?? String(error),
        );
        check(`${at}: error`, failed, step.expectError);
      }
      for (const db of devices.values()) await api.checkDerivedTables(db);
    }
    for (const [name, db] of devices) await checkState(name, db, contents, vector.expect);
  } finally {
    for (const db of devices.values()) await db.close();
  }
}

async function receivedVector(api: AttachmentsApi, vector: Any): Promise<void> {
  for (const [index, step] of vector.steps.entries()) {
    // Each step on a fresh device, so refusals never depend on what came before.
    const db = await api.createTestDatabase({ schemas: vector.schemas });
    try {
      const report = await api.applyEntries(db, step.receive.map(unhex));
      const refused = report.refused.map((r) => ({ index: r.index, error: r.error.code }));
      check(`step ${index}: ${step.note}`, { ...report, refused }, step.expect);
      await api.checkDerivedTables(db);
    } finally {
      await db.close();
    }
    await api.cleanup?.();
  }
}

/** The bytes of `entry` with those of each of `names`, found in `like`, set to zero. */
function without(entry: Uint8Array, like: string, names: string[]): string {
  const out = new Uint8Array(entry);
  for (const name of names) {
    for (let at = like.indexOf(name); at >= 0; at = like.indexOf(name, at + 1)) {
      if (at % 2 === 0) out.fill(0, at / 2, (at + name.length) / 2);
    }
  }
  return hex(out);
}

async function encodingVector(api: AttachmentsApi, vector: Any): Promise<void> {
  const random: string[] = [];
  const contents: Record<string, Uint8Array> = {};
  for (const [name, content] of Object.entries<Any>(vector.contents)) {
    random.push(content.attachmentKey, content.address);
    contents[name] = Uint8Array.from({ length: content.length }, (_, i) => i % 251);
  }
  const db = await api.createTestDatabase({ schemas: vector.schemas });
  try {
    for (const [index, step] of vector.steps.entries()) {
      const at = `step ${index}`;
      await api.setTime(db, step.time);
      const prepared = new Map<unknown, unknown>();
      for (const w of step.transaction) {
        for (const put of [...Object.values<Any>(w.attachments ?? {}), ...(w.content ? [w] : [])]) {
          const content = contents[put.content] as Uint8Array;
          prepared.set(
            put,
            await db.collection(w.collection).prepareAttachment(content, { type: put.mediaType }),
          );
        }
      }
      await db.transaction((tx: Any) => {
        for (const w of step.transaction) {
          const c = tx.collection(w.collection);
          if (w.op === "insert") {
            const attachments = Object.fromEntries(
              Object.entries(w.attachments ?? {}).map(([id, put]) => [id, prepared.get(put)]),
            );
            c.insert(w.values, { attachments });
          } else if (w.op === "putAttachment") c.putAttachment(w.key, w.id, prepared.get(w));
          else if (w.op === "removeAttachment") c.removeAttachment(w.key, w.id);
          else throw new Error(`${at}: unknown write ${w.op}`);
        }
      });
      const entry = new Uint8Array((await api.entries(db)).at(-1) as Uint8Array);
      entry.set(unhex(vector.device), 2);
      const want = step.expect.entry;
      check(`${at}: the entry`, without(entry, want, random), without(unhex(want), want, random));
      check(`${at}: the digest`, await sha256(unhex(want)), step.expect.digest);
      await api.checkDerivedTables(db);
    }
    // The vector's own entries, on another device, show the same attachments.
    const other = await api.createTestDatabase({ device: "B", schemas: vector.schemas });
    try {
      const list = vector.steps.map((s: Any) => unhex(s.expect.entry));
      const { applied } = await api.applyEntries(other, list);
      check("the vector's entries: applied", applied, list.length);
      for (const name of Object.keys(vector.schemas[0].collections)) {
        for (const record of await db.collection(name).find().exec()) {
          const metadata = async (from: Any) =>
            (await from.collection(name).attachments(record.id)).map((a: Any) => [
              a.id,
              a.type,
              a.size,
              a.hash,
            ]);
          check(`\`${record.id}\``, await metadata(other), await metadata(db));
        }
      }
    } finally {
      await other.close();
    }
  } finally {
    await db.close();
  }
}

/** Runs every attachment vector; the ids that passed, and why the others did not. */
export async function runAttachments(
  api: AttachmentsApi,
  vectors: Any[],
): Promise<{ passed: string[]; failed: { id: string; error: string }[] }> {
  const passed: string[] = [];
  const failed: { id: string; error: string }[] = [];
  for (const vector of vectors) {
    const run = { merge: mergeVector, received: receivedVector, encoding: encodingVector }[
      String(vector.id).split("-")[0] as "merge"
    ];
    try {
      await run(api, vector);
      passed.push(vector.id);
    } catch (error) {
      failed.push({ id: vector.id, error: String((error as Error).message ?? error) });
    }
    await api.cleanup?.();
  }
  return { passed, failed };
}
