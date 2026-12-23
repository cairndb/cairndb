/** Attachments in Node: putting, reading, listing and removing files, in memory and in a file. */
import assert from "node:assert/strict";
import { createReadStream, openAsBlob, statSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { describe, test } from "node:test";
import { attachments } from "../src/attachments-setup.ts";
import {
  AttachmentUnavailableError,
  createDatabase,
  type DatabaseOptions,
  InvalidValueError,
  NoConflictError,
  NotFoundError,
  NotSupportedError,
} from "../src/node.ts";
import { sync as syncOf } from "../src/sync-setup.ts";
import { createTestDatabase, sync } from "../src/testing-node.ts";
import { tempDir } from "./temp-dir.ts";
import { wasmMissing } from "./wasm-available.ts";

const products = {
  products: {
    schema: {
      primaryKey: "id",
      attachments: { maxSize: 3_000_000 },
      fields: { id: { type: "string" }, name: { type: "string" } },
    },
  },
  orders: { schema: { primaryKey: "id", fields: { id: { type: "string" } } } },
} as const;

const open = (options: Partial<DatabaseOptions> = {}) =>
  createDatabase({
    name: "shop",
    storage: "memory",
    ...options,
    collections: products,
    attachments: attachments(),
  });

/** `length` bytes that repeat only every 251. */
function bytes(length: number): Uint8Array<ArrayBuffer> {
  const out = new Uint8Array(length);
  for (let i = 0; i < length; i++) out[i] = i % 251;
  return out;
}

const code = (expected: string) => (error: unknown) =>
  (error as { code?: string }).code === expected;

/** All of `stream`. */
async function collect(stream: ReadableStream<Uint8Array>): Promise<Buffer> {
  const parts: Uint8Array[] = [];
  for await (const part of stream) parts.push(part);
  return Buffer.concat(parts);
}

describe("attachments", { skip: wasmMissing() }, () => {
  for (const thread of ["main", "worker"] as const) {
    test(`a file is put, listed, read, replaced and removed (thread ${thread})`, async () => {
      const dir = tempDir();
      const place = {
        storage: "file" as const,
        path: join(dir, "shop.cairndb"),
        deviceFolder: join(dir, "device"),
        thread,
      };
      const content = bytes(1_500_000);
      let db = await open(place);
      const key = await db.collections.products.insert({ id: "tea", name: "Green tea" });
      const photo = new Blob([content], { type: "image/jpeg" });
      assert.equal(await db.collections.products.putAttachment(key, "photo", photo), "photo");
      const made = await db.collections.products.putAttachment(key, undefined, bytes(0));
      assert.match(made, /^[0-9a-f-]{36}$/);
      await db.close();

      db = await open(place);
      const record = await db.collections.products.get(key);
      assert.ok(record);
      const list = await record.attachments();
      assert.deepEqual(list.map((a) => a.id).sort(), ["photo", made].sort());
      const digest = Buffer.from(await crypto.subtle.digest("SHA-256", content)).toString("hex");
      assert.deepEqual(
        list.find((a) => a.id === "photo"),
        { id: "photo", type: "image/jpeg", size: 1_500_000, hash: digest, state: "local" },
      );
      assert.equal(list.find((a) => a.id === made)?.type, "application/octet-stream");
      const read = await record.readAttachment("photo", { as: "blob" });
      assert.equal(read.type, "image/jpeg");
      assert.ok(Buffer.from(await read.arrayBuffer()).equals(content));
      const stream = await record.readAttachment("photo");
      const parts: Uint8Array[] = [];
      for await (const part of stream) parts.push(part);
      assert.ok(parts.length > 3, "a stream gives the content in pieces");
      assert.ok(parts.every((p) => p.length <= 320 * 1024));
      assert.ok(Buffer.concat(parts).equals(content));
      assert.equal((await record.readAttachment(made, { as: "blob" })).size, 0);

      await record.putAttachment("photo", bytes(10), { type: "image/png" });
      const replaced = (await record.attachments()).find((a) => a.id === "photo");
      assert.deepEqual([replaced?.type, replaced?.size], ["image/png", 10]);
      await record.removeAttachment("photo");
      await assert.rejects(record.readAttachment("photo"), NotFoundError);
      await assert.rejects(record.removeAttachment("photo"), NotFoundError);
      await db.close();
    });
  }

  test("a stream is put with its size, read once and never past it", async () => {
    const db = await open();
    const c = db.collections.products;
    await c.insert({ id: "tea", name: "Tea" });
    const path = join(tempDir(), "photo.jpg");
    writeFileSync(path, bytes(700_000));
    const size = statSync(path).size;
    await c.putAttachment("tea", "a", createReadStream(path), { size, type: "image/jpeg" });
    await c.putAttachment("tea", "b", await openAsBlob(path, { type: "image/jpeg" }));
    for (const id of ["a", "b"]) {
      assert.ok((await collect(await c.readAttachment("tea", id))).equals(bytes(700_000)));
    }
    await assert.rejects(c.putAttachment("tea", "c", createReadStream(path)), InvalidValueError);
    await assert.rejects(
      c.putAttachment("tea", "c", createReadStream(path), { size: size + 1 }),
      InvalidValueError,
    );
    let cancelled = false;
    const endless = new ReadableStream<Uint8Array>({
      pull: (controller) => controller.enqueue(new Uint8Array(100_000)),
      cancel: () => {
        cancelled = true;
      },
    });
    await assert.rejects(c.putAttachment("tea", "c", endless, { size }), InvalidValueError);
    assert.ok(cancelled, "a stream that is not read to its end is cancelled");
    assert.deepEqual(
      (await c.attachments("tea")).map((a) => a.id),
      ["a", "b"],
    );
    await db.close();
  });

  test("what cannot be put is refused, and leaves nothing", async () => {
    const db = await open();
    const { products: c, orders } = db.collections;
    await c.insert({ id: "tea", name: "Tea" });
    await orders.insert({ id: "1" });
    await assert.rejects(c.putAttachment("tea", "a", bytes(3_000_001)), InvalidValueError);
    await assert.rejects(c.putAttachment("tea", "a", bytes(3), { size: 4 }), InvalidValueError);
    await assert.rejects(c.putAttachment("tea", "a", "text" as never), InvalidValueError);
    await assert.rejects(c.putAttachment("tea", "a", bytes(3), { type: "x" }), InvalidValueError);
    await assert.rejects(c.putAttachment("milk", "a", bytes(3)), NotFoundError);
    await assert.rejects(orders.putAttachment("1", "a", bytes(3)), InvalidValueError);
    await assert.rejects(orders.attachments("1"), InvalidValueError);
    await assert.rejects(c.attachments("milk"), NotFoundError);
    const stopped = AbortSignal.abort(new Error("stopped"));
    await assert.rejects(c.putAttachment("tea", "a", bytes(3), { signal: stopped }), /stopped/);
    await assert.rejects(c.readAttachment("tea", "a", { as: "text" as never }), InvalidValueError);
    assert.deepEqual(await c.attachments("tea"), []);
    await db.close();
  });

  test("prepared attachments go in a transaction, all or nothing, once", async () => {
    const db = await open();
    const c = db.collections.products;
    const photo = await c.prepareAttachment(bytes(5), { type: "image/png" });
    assert.deepEqual([photo.type, photo.size, photo.collection], ["image/png", 5, "products"]);
    await c.insert({ id: "tea", name: "Tea" });
    await assert.rejects(
      db.transaction((tx) => {
        tx.products.putAttachment("tea", "photo", photo);
        tx.products.insert({ id: "tea", name: "Again" });
      }),
      code("exists"),
    );
    // The transaction failed, so the attachment can be put again.
    const [id, key] = await db.transaction((tx) => [
      tx.products.putAttachment("tea", "photo", photo),
      tx.products.insert({ id: "milk", name: "Milk" }),
    ]);
    assert.deepEqual([id, key], ["photo", "milk"]);
    await assert.rejects(c.putAttachment("milk", "photo", photo), InvalidValueError);
    const label = await c.prepareAttachment(bytes(7));
    await c.insert({ id: "rice", name: "Rice" }, { attachments: { label } });
    assert.equal((await c.readAttachment("rice", "label", { as: "blob" })).size, 7);
    const dropped = await c.prepareAttachment(bytes(7));
    await c.discardAttachment(dropped);
    await assert.rejects(c.putAttachment("milk", "photo", dropped), InvalidValueError);
    await assert.rejects(
      db.transaction((tx) => {
        tx.products.putAttachment("tea", "photo", bytes(3) as never);
      }),
      InvalidValueError,
    );
    await db.close();
  });

  test("a stream that is stopped or abandoned ends its read", async () => {
    const db = await open();
    const c = db.collections.products;
    await c.insert({ id: "tea", name: "Tea" });
    await c.putAttachment("tea", "photo", bytes(1_000_000));
    const abort = new AbortController();
    const reader = (await c.readAttachment("tea", "photo", { signal: abort.signal })).getReader();
    await reader.read();
    abort.abort(new Error("stopped"));
    await assert.rejects(reader.read(), /stopped/);
    await (await c.readAttachment("tea", "photo")).cancel();
    // A read goes on while the attachment is replaced: what was opened is given or refused,
    // never mixed.
    const stream = await c.readAttachment("tea", "photo");
    await c.putAttachment("tea", "photo", bytes(10));
    await collect(stream).then(
      (all) => assert.ok(all.equals(bytes(1_000_000))),
      (error) => assert.ok(error instanceof AttachmentUnavailableError, String(error)),
    );
    const unread = await c.readAttachment("tea", "photo");
    await db.close();
    await assert.rejects(collect(unread), code("databaseClosed"));
  });

  test("a read aborted while another call is awaited ends", { timeout: 60_000 }, async () => {
    const db = await open();
    const c = db.collections.products;
    await c.insert({ id: "tea", name: "Green tea" });
    await c.putAttachment("tea", "photo", bytes(100_000));
    const reason = new Error("stopped");
    for (let turn = 0; turn < 20; turn++) {
      const stop = new AbortController();
      const other = c.get("tea");
      const read = c.readAttachment("tea", "photo", { as: "blob", signal: stop.signal });
      read.catch(() => {});
      await other;
      for (let n = 0; n < turn; n++) await Promise.resolve();
      stop.abort(reason);
      // It may have been over already.
      const content = await read.catch((error: unknown) => error);
      assert.ok(content === reason || (content as Blob).size === 100_000);
    }
    await db.close();
  });

  test("two devices that replace one attachment conflict, and one resolves it", async () => {
    const options = { collections: products, attachments: attachments() };
    const a = await createTestDatabase({ ...options, device: "A", time: 1000 });
    const b = await createTestDatabase({ ...options, device: "B", time: 2000 });
    await a.collections.products.insert({ id: "tea", name: "Tea" });
    await sync(a, b);
    await a.collections.products.putAttachment("tea", "photo", bytes(1));
    await b.collections.products.putAttachment("tea", "photo", bytes(2));
    await sync(a, b);
    const c = a.collections.products;
    assert.equal((await c.get("tea"))?.inConflict, true);
    const conflict = (await c.attachmentConflicts("tea")).photo;
    assert.deepEqual(
      conflict?.versions.map((v) => v.value?.size),
      [1, 2],
    );
    assert.equal(conflict?.base, undefined);
    // The version shown is device B's; its content does not travel without a relay.
    const [shown] = await c.attachments("tea");
    assert.deepEqual([shown?.size, shown?.state, shown?.reason], [2, "unavailable", "noStore"]);
    await assert.rejects(
      c.readAttachment("tea", "photo"),
      (e: unknown) => e instanceof AttachmentUnavailableError && e.reason === "noStore",
    );
    const own = conflict?.versions[0];
    assert.ok(own);
    await c.resolveAttachment("tea", "photo", own);
    assert.equal((await c.readAttachment("tea", "photo", { as: "blob" })).size, 1);
    await assert.rejects(c.resolveAttachment("tea", "photo", null), NoConflictError);
    await a.close();
    await b.close();
  });

  test("`paddingMinimum` pads what is stored, given to `attachments` or to `sync`", async () => {
    // A relay nothing listens at: what waits to go up is counted with its padding.
    const relay = "http://127.0.0.1:9";
    const minimum = { paddingMinimum: 65_536 };
    for (const [own, synced] of [
      [minimum, {}],
      [{}, minimum],
    ]) {
      const db = await createDatabase({
        name: "shop",
        storage: "memory",
        collections: products,
        attachments: attachments(own),
        sync: syncOf({ relay, ...synced }),
      });
      await db.collections.products.insert({ id: "tea", name: "Tea" });
      await db.sync.create();
      await db.collections.products.putAttachment("tea", "photo", bytes(3));
      const pending = (await db.sync.status())?.pendingAttachments;
      assert.equal(pending?.streams, 1);
      assert.ok((pending?.bytes ?? 0) >= 65_536, JSON.stringify(pending));
      await db.close();
    }
  });

  test("history shows what was put and removed, under any id", async () => {
    const options = { collections: products, attachments: attachments() };
    const a = await createTestDatabase({ ...options, device: "A", time: 1000 });
    const b = await createTestDatabase({ ...options, device: "B", time: 2000 });
    const c = a.collections.products;
    await c.insert({ id: "tea", name: "Tea" });
    await sync(a, b);
    // An id another device chose must not reach an object's prototype.
    await c.putAttachment("tea", "__proto__", bytes(1));
    await b.collections.products.putAttachment("tea", "__proto__", bytes(2));
    await sync(a, b);
    assert.deepEqual(Object.keys(await c.attachmentConflicts("tea")), ["__proto__"]);
    await c.removeAttachment("tea", "__proto__");
    assert.deepEqual(await c.attachments("tea"), []);
    const history = (await c.history("tea")).map((entry) =>
      Object.entries(entry.attachments ?? {}).map(([id, put]) => [id, put?.size ?? null]),
    );
    assert.deepEqual(history, [[], [["__proto__", 1]], [["__proto__", 2]], [["__proto__", null]]]);
    await a.close();
    await b.close();
  });

  test("a refused put closes the stream it was given", async () => {
    const db = await open();
    const c = db.collections.products;
    await c.insert({ id: "tea", name: "Tea" });
    const path = join(tempDir(), "photo.jpg");
    writeFileSync(path, bytes(10));
    for (const options of [{}, { size: 3_000_001 }]) {
      const file = createReadStream(path);
      await assert.rejects(c.putAttachment("tea", "a", file, options), InvalidValueError);
      assert.ok(file.destroyed);
    }
    // One whose `return` is not asynchronous, and one that cannot be iterated twice.
    let closed = 0;
    let used = false;
    const plain = {
      [Symbol.asyncIterator]: () => {
        if (used) throw new Error("already used");
        return {
          next: () => ({ done: false, value: bytes(10) }),
          return: () => {
            closed++;
            return { done: true, value: undefined };
          },
        };
      },
    } as unknown as AsyncIterable<Uint8Array>;
    await assert.rejects(c.putAttachment("tea", "a", plain, { size: 5 }), InvalidValueError);
    assert.ok(closed > 0);
    used = true;
    await assert.rejects(c.putAttachment("tea", "a", plain, {}), InvalidValueError);
    const prepared = await c.prepareAttachment(bytes(3));
    await assert.rejects(
      c.putAttachment("tea", "a", prepared, { type: "image/png" }),
      InvalidValueError,
    );
    await db.close();
  });

  test("a database opened without attachments says how to turn them on", async () => {
    const options = { name: "shop", storage: "memory" as const };
    await assert.rejects(
      createDatabase({ ...options, collections: products }),
      (e: unknown) => e instanceof NotSupportedError && /cairndb\/attachments/.test(e.message),
    );
    // Also when another add-on loads a build that has them.
    await assert.rejects(
      createDatabase({
        ...options,
        collections: products,
        sync: syncOf({ relay: "http://127.0.0.1:9" }),
      }),
      NotSupportedError,
    );
    const db = await createDatabase({ ...options, collections: { orders: products.orders } });
    await db.collections.orders.insert({ id: "1" });
    await assert.rejects(
      db.collections.orders.putAttachment("1", "a", bytes(1)),
      (e: unknown) => e instanceof NotSupportedError && /cairndb\/attachments/.test(e.message),
    );
    await assert.rejects(db.collections.orders.removeAttachment("1", "a"), NotSupportedError);
    await db.close();
    await assert.rejects(
      createDatabase({ ...options, attachments: {} as never }),
      InvalidValueError,
    );
    assert.throws(() => attachments({ paddingMinimum: 5000 }), InvalidValueError);
  });
});
