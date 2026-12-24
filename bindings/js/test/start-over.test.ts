/** Starting over in Node (`db.sync.previewStartOver`, `db.sync.startOver`): `spec/sync.md` 7.11. */
import assert from "node:assert/strict";
import { join } from "node:path";
import { afterEach, beforeEach, describe, test } from "node:test";
import { encryption } from "../src/encryption-node.ts";
import { createDatabase, InvalidValueError } from "../src/node.ts";
import { sync } from "../src/sync-setup.ts";
import { relayMissing, startRelay, until } from "./relay.ts";
import { tempDir } from "./temp-dir.ts";

const notes = {
  notes: {
    schema: {
      primaryKey: "id",
      fields: { id: { type: "string" }, text: { type: "string", required: true } },
    },
  },
} as const;

describe("starting over through the relay program", { skip: relayMissing() }, () => {
  let relay: Awaited<ReturnType<typeof startRelay>> | undefined;

  // One for each test: a relay takes 10 logins a minute from one address.
  beforeEach(async () => {
    relay = await startRelay();
  });

  afterEach(() => relay?.stop());

  function open(dir: string, origin = relay?.origin ?? "") {
    return createDatabase({
      name: "notes",
      path: join(dir, "notes.cairndb"),
      deviceFolder: join(dir, "devices"),
      collections: notes,
      encryption: encryption({ key: new Uint8Array(32).fill(1) }),
      sync: sync({ relay: origin, batchWindow: 0 }),
    });
  }
  type Database = Awaited<ReturnType<typeof open>>;

  const settled = (db: Database) =>
    until("the device to be up to date", async () => {
      const s = await db.sync.status();
      return s?.state === "upToDate" && s.pendingUp === 0 && s;
    });

  /** `joining` becomes a device of the database of `current`. */
  async function pair(current: Database, joining: Database) {
    const off = current.on("pairing", (event) => {
      if (event.kind === "asksToJoin") void current.sync.confirmPairing(event.pairing);
    });
    const made = await current.sync.pairingCode("scanned");
    assert.equal(made.kind, "scanned");
    if (made.kind === "scanned") await joining.sync.pairWithCode(made.code);
    await until(
      "the device to join",
      async () => (await joining.sync.status())?.state === "upToDate",
    );
    off();
  }

  test("a device goes on alone in a new database, and what it removed can come back", async () => {
    const [a, b, c] = [await open(tempDir()), await open(tempDir()), await open(tempDir())];
    try {
      await assert.rejects(a.sync.previewStartOver(), InvalidValueError);
      await a.collections.notes.insert({ id: "1", text: "from a" });
      const { recoveryWords } = await a.sync.create();
      await pair(a, b);
      await settled(a);
      const before = await a.sync.syncId();
      const other = (await b.sync.fingerprint()) ?? "";
      // Nobody removed it, so nothing would be left out.
      await assert.rejects(a.sync.previewStartOver({ leaveOut: [other] }), InvalidValueError);
      await a.sync.removeDevices([other], { anyway: true });
      await until("the removal", async () => (await a.sync.status())?.change === null);

      const steps: { done: number; total: number }[] = [];
      a.on("startOverProgress", ({ done, total }) => steps.push({ done, total }));
      const preview = await a.sync.previewStartOver();
      assert.deepEqual(preview.setAside, []);
      assert.deepEqual(await a.sync.previewStartOver({ leaveOut: [other] }), preview);
      assert.equal(preview.missingAttachments, 0);
      assert.equal(preview.unreadBatches, 0);
      assert.equal(await a.sync.syncId(), before);
      await assert.rejects(a.sync.startOver("00".repeat(32)), InvalidValueError);
      await assert.rejects(a.sync.startOver("no token"), InvalidValueError);
      await assert.rejects(
        a.sync.previewStartOver({ leaveOut: ["11".repeat(32)] }),
        InvalidValueError,
      );

      // A double click: one starts over, the other does nothing.
      const calls = await Promise.allSettled([
        a.sync.startOver(preview.token, { words: 12 }),
        a.sync.startOver(preview.token, { words: 12 }),
      ]);
      const [made, second] = calls;
      assert.ok(made.status === "fulfilled" && second.status === "rejected");
      assert.ok(second.reason instanceof InvalidValueError);
      assert.deepEqual(made.value.report, preview);
      assert.equal(made.value.recoveryWords.split(" ").length, 12);
      assert.notEqual(made.value.recoveryWords, recoveryWords);
      assert.notEqual(await a.sync.syncId(), before);
      assert.deepEqual(steps.at(-1), { done: 1, total: 1 });

      const { devices } = await settled(a);
      assert.equal(devices.length, 1);
      await pair(a, c);
      assert.equal((await c.collections.notes.get("1"))?.text, "from a");
    } finally {
      for (const db of [a, b, c]) await db.close();
    }
  });

  test("the relay is gone: the database opens with another one and starts over", async () => {
    const [gone, dir] = [await startRelay(), tempDir()];
    const first = await open(dir, gone.origin);
    await first.collections.notes.insert({ id: "1", text: "kept" });
    await first.sync.create();
    await settled(first);
    await first.close();
    await gone.stop();
    const db = await open(dir);
    try {
      const preview = await db.sync.previewStartOver();
      assert.equal(preview.unreadBatches, null);
      const { recoveryWords } = await db.sync.startOver(preview.token);
      assert.equal(recoveryWords.split(" ").length, 24);
      await settled(db);
      const found = await open(tempDir());
      try {
        await found.sync.recover(recoveryWords);
        const note = await until("the note", () => found.collections.notes.get("1"));
        assert.equal(note.text, "kept");
      } finally {
        await found.close();
      }
    } finally {
      await db.close();
    }
  });
});
