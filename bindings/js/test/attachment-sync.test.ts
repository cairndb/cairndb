/** The content of attachments between two devices, through the relay program on localhost. */
import assert from "node:assert/strict";
import { join } from "node:path";
import { afterEach, beforeEach, describe, test } from "node:test";
import { attachments } from "../src/attachments-setup.ts";
import { AttachmentUnavailableError, createDatabase } from "../src/node.ts";
import type { AttachmentName } from "../src/protocol.ts";
import { type SyncOptions, sync } from "../src/sync-setup.ts";
import { relayMissing, startRelay, until } from "./relay.ts";
import { tempDir } from "./temp-dir.ts";

const collections = {
  products: {
    schema: {
      primaryKey: "id",
      attachments: true,
      fields: { id: { type: "string" }, name: { type: "string" } },
    },
  },
} as const;

/** Bytes that differ from one mebibyte to the next, so that a misplaced part shows. */
function content(length: number, seed = 0): Uint8Array<ArrayBuffer> {
  const out = new Uint8Array(length);
  for (let i = 0; i < length; i++) out[i] = (i * 31 + (i >> 12) + seed) & 0xff;
  return out;
}

const unavailable = (reason: string) => (error: unknown) =>
  error instanceof AttachmentUnavailableError && error.reason === reason;

describe("attachments through the relay program", { skip: relayMissing() }, () => {
  let relay: Awaited<ReturnType<typeof startRelay>>;
  // One for each test: a relay lets one address log in 10 times a minute.
  beforeEach(async () => {
    relay = await startRelay();
  });
  afterEach(() => relay?.stop());

  /** How to open the database of the device `name`, again and again. */
  function device(name: string, options: Partial<SyncOptions> = {}) {
    const dir = tempDir();
    return () =>
      createDatabase({
        name: "shop",
        path: join(dir, `${name}.cairndb`),
        deviceFolder: join(dir, "devices"),
        collections,
        encryption: false,
        attachments: attachments(),
        sync: sync({ relay: relay.origin, batchWindow: 0, deviceKeysKey: false, ...options }),
      });
  }
  type Db = Awaited<ReturnType<ReturnType<typeof device>>>;

  /** Pairs `b` with `a`, which syncs already. */
  async function pair(a: Db, b: Db): Promise<void> {
    a.on("pairing", (event) => {
      if (event.kind === "asksToJoin") a.sync.confirmPairing(event.pairing).catch(() => {});
    });
    const { code } = await a.sync.pairingCode("scanned");
    await b.sync.pairWithCode(code);
  }

  const uploaded = (db: Db) =>
    until("the uploads to end", async () => {
      const status = await db.sync.status();
      return status?.state === "upToDate" && status.pendingAttachments.streams === 0;
    });
  const state = async (db: Db, id: string) =>
    (await db.collections.products.attachments("tea")).find((a) => a.id === id)?.state;

  test("a file put on one device is read on the other", async () => {
    const openB = device("b");
    const a = await device("a")();
    let b = await openB();
    try {
      const photo = content(3_000_000);
      const products = a.collections.products;
      await products.insert({ id: "tea", name: "Tea" });
      await a.sync.create();
      await products.putAttachment("tea", "photo", new Blob([photo], { type: "image/jpeg" }));
      await uploaded(a);
      assert.equal(await state(a, "photo"), "local");
      await pair(a, b);
      await until("b to hold the record", () => b.collections.products.get("tea"));
      assert.equal(await state(b, "photo"), "remote");
      const heard: AttachmentName[] = [];
      b.on("attachmentDownloaded", (event) => heard.push(...event.attachments));
      const read = await b.collections.products.readAttachment("tea", "photo", { as: "blob" });
      assert.equal(read.type, "image/jpeg");
      assert.ok(Buffer.from(await read.arrayBuffer()).equals(photo));
      assert.deepEqual(heard, [{ collection: "products", key: "tea", id: "photo" }]);
      assert.equal(await state(b, "photo"), "local");

      // Released, it is downloaded again, also by a read made while sync still connects.
      assert.equal(await b.collections.products.releaseAttachment("tea", "photo"), true);
      assert.equal(await state(b, "photo"), "remote");
      await b.close();
      b = await openB();
      const again = await b.collections.products.readAttachment("tea", "photo", { as: "blob" });
      assert.equal(again.size, photo.length);

      // The other way, and with sync off.
      await b.collections.products.putAttachment("tea", "label", content(100, 7));
      const label = await until("a to hear of the label", async () =>
        (await products.attachments("tea")).some((x) => x.id === "label"),
      ).then(() => products.readAttachment("tea", "label", { as: "blob" }));
      assert.ok(Buffer.from(await label.arrayBuffer()).equals(content(100, 7)));
      assert.equal(await products.releaseAttachment("tea", "label"), true);
      await a.sync.stop();
      await assert.rejects(products.readAttachment("tea", "label"), unavailable("offline"));
    } finally {
      await a.close();
      await b.close();
    }
  });

  /**
   * Holds each `GET` of a part of a file from now on, until `release`; `held` settles once one
   * is.
   */
  function holdParts(): { held: Promise<void>; release(): void } {
    const real = globalThis.fetch;
    let release = () => {};
    const released = new Promise<void>((resolve) => {
      release = resolve;
    });
    let heard = () => {};
    const held = new Promise<void>((resolve) => {
      heard = resolve;
    });
    globalThis.fetch = async (url, init) => {
      if (String(url).includes("/v1/blobs/") && (init?.method ?? "GET") === "GET") {
        heard();
        await released;
      }
      return real(url, init);
    };
    return {
      held,
      release() {
        globalThis.fetch = real;
        release();
      },
    };
  }

  test("a read that waits can be stopped, and gets what replaced its file meanwhile", async () => {
    const a = await device("a")();
    const b = await device("b")();
    const hold = holdParts();
    try {
      await a.collections.products.insert({ id: "tea", name: "Tea" });
      await a.collections.products.putAttachment("tea", "photo", content(2000));
      await a.sync.create();
      await uploaded(a);
      await pair(a, b);
      await until("b to hold the record", () => b.collections.products.get("tea"));
      const photo = (signal?: AbortSignal) =>
        b.collections.products.readAttachment("tea", "photo", {
          as: "blob",
          ...(signal ? { signal } : {}),
        });
      const abort = new AbortController();
      const stopped = photo(abort.signal);
      const waits = photo();
      await hold.held;
      abort.abort(new Error("stopped"));
      await assert.rejects(stopped, /stopped/);
      await a.collections.products.putAttachment("tea", "photo", content(3000));
      await uploaded(a);
      await until("b to hear of the new photo", async () => {
        const [shown] = await b.collections.products.attachments("tea");
        return shown?.size === 3000;
      });
      hold.release();
      assert.equal((await waits).size, 3000);
    } finally {
      hold.release();
      await a.close();
      await b.close();
    }
  });

  test("a file the relay does not have is `notFound`, and the next read finds it", async () => {
    const a = await device("a")();
    const b = await device("b")();
    try {
      await a.collections.products.insert({ id: "tea", name: "Tea" });
      await a.sync.create();
      await uploaded(a);
      await pair(a, b);
      await until("b to hold the record", () => b.collections.products.get("tea"));
      // Nothing of a's goes up until this ends: only the record does.
      const real = globalThis.fetch;
      globalThis.fetch = async (url, init) => {
        if (init?.method === "HEAD") throw new Error("the network is down");
        return real(url, init);
      };
      await a.collections.products.putAttachment("tea", "photo", content(2000));
      await until("b to hear of the photo", async () => (await state(b, "photo")) === "remote");
      await assert.rejects(
        b.collections.products.readAttachment("tea", "photo"),
        unavailable("notFound"),
      );
      globalThis.fetch = real;
      await a.sync.syncNow();
      await uploaded(a);
      const read = await b.collections.products.readAttachment("tea", "photo", { as: "blob" });
      assert.equal(read.size, 2000);
    } finally {
      await a.close();
      await b.close();
    }
  });

  test("a file the relay refuses shows in the status's notices", async () => {
    await relay.stop();
    relay = await startRelay({ CAIRNDB_RELAY_MAX_BLOB_BYTES: "10000" });
    const a = await device("a")();
    try {
      await a.collections.products.insert({ id: "tea", name: "Tea" });
      await a.sync.create();
      await a.collections.products.putAttachment("tea", "photo", content(20_000));
      const notice = await until("the notice", async () =>
        (await a.sync.status())?.notices.find((n) => n.kind === "attachmentNotUploaded"),
      );
      assert.deepEqual(notice, {
        kind: "attachmentNotUploaded",
        attachments: [{ collection: "products", key: "tea", id: "photo" }],
        reason: "tooLarge",
      });
    } finally {
      await a.close();
    }
  });

  test("`attachmentDownload` brings files without a read, and `attachmentStore` keeps them", async () => {
    const a = await device("a")();
    const b = await device("b", { attachmentDownload: { upTo: 1000 }, retryLater: 1000 })();
    try {
      await a.collections.products.insert({ id: "tea", name: "Tea" });
      await a.collections.products.putAttachment("tea", "large", content(1001));
      await a.collections.products.putAttachment("tea", "small", content(1000));
      await a.sync.create();
      await uploaded(a);
      await pair(a, b);
      await until("b to hold the record", () => b.collections.products.get("tea"));
      await until("the small file", async () => (await state(b, "small")) === "local");
      assert.equal(await state(b, "large"), "remote");
    } finally {
      await a.close();
      await b.close();
    }
    const c = await device("c", { attachmentStore: "none" })();
    const d = await device("d", { attachmentStore: "none", attachmentDownload: "all" })();
    try {
      await c.collections.products.insert({ id: "tea", name: "Tea" });
      await c.sync.create();
      await c.collections.products.putAttachment("tea", "photo", content(1000));
      assert.equal(await state(c, "photo"), "local");
      await uploaded(c);
      await pair(c, d);
      await until("d to hold the record", () => d.collections.products.get("tea"));
      const [photo] = await d.collections.products.attachments("tea");
      assert.deepEqual([photo?.state, photo?.reason], ["unavailable", "noStore"]);
      await assert.rejects(
        d.collections.products.readAttachment("tea", "photo"),
        unavailable("noStore"),
      );
    } finally {
      await c.close();
      await d.close();
    }
    for (const options of [
      { attachmentDownload: "some" },
      { attachmentStore: "disk" },
      { attachmentRetryMax: 999 },
    ]) {
      const db = await device("e", options as never)();
      await assert.rejects(db.sync.create(), new RegExp(Object.keys(options)[0] ?? ""));
      await db.close();
    }
  });

  test("a leave waits for a file the relay refuses, names it, and goes on with `anyway`", async () => {
    const small = await startRelay({ CAIRNDB_RELAY_MAX_BLOB_BYTES: "1048576" });
    const db = await device("a", { relay: small.origin })();
    try {
      await db.sync.create();
      await db.collections.products.insert({ id: "tea", name: "Tea" });
      await db.collections.products.putAttachment("tea", "photo", new Blob([content(3_000_000)]));
      await db.sync.leave();
      const change = await until("the refusal", async () => {
        const status = await db.sync.status();
        return status?.change?.notUploaded.length ? status.change : undefined;
      });
      assert.deepEqual(
        [change.waitsFor, change.notUploaded],
        [
          "attachments",
          [
            {
              attachments: [{ collection: "products", key: "tea", id: "photo" }],
              reason: "tooLarge",
            },
          ],
        ],
      );
      await db.sync.leave({ anyway: true });
      await until("the leave", async () => (await db.sync.status())?.state === "stopped");
    } finally {
      await db.close();
      await small.stop();
    }
  });
});
