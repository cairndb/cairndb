/**
 * Sync in Node (`db.sync`, `cairndb/sync`): two devices through the relay program on
 * localhost (`relay.ts`), and the option checks.
 */
import assert from "node:assert/strict";
import { copyFileSync, readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { after, before, describe, test } from "node:test";
import { encryption } from "../src/encryption-node.ts";
import { createDatabase, DatabaseNotEmptyError, InvalidValueError } from "../src/node.ts";
import { type PairingEvent, type RecoveryEvent, type SyncStatus, sync } from "../src/sync-setup.ts";
import { relayMissing, startRelay, until } from "./relay.ts";
import { tempDir } from "./temp-dir.ts";
import { wasmMissing } from "./wasm-available.ts";

const notes = {
  notes: {
    schema: {
      primaryKey: "id",
      fields: { id: { type: "string" }, text: { type: "string", required: true } },
    },
  },
} as const;

const skip = wasmMissing();
const noRelay = relayMissing();

describe("sync options", { skip }, () => {
  test("`relay` must be an origin", () => {
    for (const relay of [
      "relay.example.org",
      "https://relay.example.org/v1",
      "ftp://x.org",
      "http://relay.example.org",
    ]) {
      assert.throws(() => sync({ relay }), InvalidValueError);
    }
    assert.doesNotThrow(() => sync({ relay: new URL("https://relay.example.org") }));
    for (const relay of ["http://127.0.0.1:8080", "http://localhost:8080", "http://[::1]:8080"]) {
      assert.doesNotThrow(() => sync({ relay }));
    }
    assert.throws(
      () => sync({ relay: "https://relay.example.org", deviceKeysKey: new Uint8Array(31) }),
      InvalidValueError,
    );
  });

  test('a database that syncs refuses `durability: "normal"`', async () => {
    await assert.rejects(
      createDatabase({
        name: "notes",
        storage: "memory",
        durability: "normal",
        sync: sync({ relay: "https://relay.example.org" }),
      }),
      (error: unknown) => error instanceof InvalidValueError && /durability/.test(error.message),
    );
  });

  test("a database file that syncs is encrypted, or plain only when the app says so", async () => {
    const dir = tempDir();
    const options = {
      name: "notes",
      path: join(dir, "plain.cairndb"),
      deviceFolder: join(dir, "devices"),
      sync: sync({ relay: "https://relay.example.org", start: false, deviceKeysKey: false }),
    };
    await assert.rejects(
      createDatabase(options),
      (error: unknown) => error instanceof InvalidValueError && /encryption/.test(error.message),
    );
    const plain = await createDatabase({ ...options, encryption: false });
    await plain.close();
  });

  test("Node warns once when the device keys are unsealed, unless the app says so", async () => {
    const warned: string[] = [];
    const listen = (warning: Error & { code?: string }) => {
      if (warning.code === "CAIRNDB_UNSEALED_DEVICE_KEYS") warned.push(warning.message);
    };
    process.on("warning", listen);
    try {
      const dir = tempDir();
      const open = async (name: string, quiet = false) => {
        const db = await createDatabase({
          name: "notes",
          path: join(dir, `${name}.cairndb`),
          deviceFolder: join(dir, "devices"),
          encryption: false,
          sync: sync({
            relay: "https://relay.example.org",
            start: false,
            ...(quiet ? { deviceKeysKey: false } : {}),
          }),
        });
        await db.close();
        await new Promise((resolve) => setImmediate(resolve));
      };
      await open("quiet", true);
      assert.equal(warned.length, 0);
      await open("first");
      await open("second");
      assert.equal(warned.length, 1);
      assert.match(warned[0] ?? "", /deviceKeysKey/);
    } finally {
      process.off("warning", listen);
    }
  });

  test("`sync` must come from the `sync` function", async () => {
    await assert.rejects(
      createDatabase({ name: "notes", storage: "memory", sync: {} as never }),
      InvalidValueError,
    );
  });

  test("an option outside its values is refused, naming it", async () => {
    const db = await createDatabase({
      name: "notes",
      storage: "memory",
      collections: notes,
      sync: sync({ relay: "https://relay.example.org", batchWindow: -1 }),
    });
    try {
      await assert.rejects(db.sync.create(), /batchWindow/);
    } finally {
      await db.close();
    }
  });

  test("`compressBeforeEncryption` takes true and false only", async () => {
    const create = async (value: unknown) => {
      const db = await createDatabase({
        name: "notes",
        storage: "memory",
        collections: notes,
        sync: sync({
          relay: "https://relay.example.org",
          compressBeforeEncryption: value as boolean,
        }),
      });
      try {
        return await db.sync.create();
      } finally {
        await db.close();
      }
    };
    await assert.rejects(create("no"), /compressBeforeEncryption/);
    for (const value of [true, false]) {
      assert.equal((await create(value)).recoveryWords.split(" ").length, 24);
    }
  });

  test("a database opened without `sync` refuses sync calls", async () => {
    const db = await createDatabase({ name: "notes", storage: "memory", collections: notes });
    try {
      await assert.rejects(db.sync.create(), InvalidValueError);
      await assert.rejects(db.sync.status(), InvalidValueError);
    } finally {
      await db.close();
    }
  });
});

/** A device's database in a file, encrypted, with sync to the relay at `relay`. */
function deviceOf(relay: string, name: string) {
  const dir = tempDir();
  return createDatabase({
    name: "notes",
    path: join(dir, `${name}.cairndb`),
    deviceFolder: join(dir, "devices"),
    collections: notes,
    encryption: encryption({ key: new Uint8Array(32).fill(name.charCodeAt(0)) }),
    sync: sync({ relay, batchWindow: 0 }),
  });
}

describe("two devices through the relay program", { skip: noRelay }, () => {
  let relay: Awaited<ReturnType<typeof startRelay>> | undefined;
  let origin = "";

  before(async () => {
    relay = await startRelay();
    origin = relay.origin;
  });

  after(() => relay?.stop());

  const device = (name: string) => deviceOf(origin, name);

  test("a device creates, another pairs with a scanned code, and writes go both ways", async () => {
    const a = await device("a");
    const b = await device("b");
    try {
      await a.collections.notes.insert({ id: "1", text: "from a, before sync" });
      const { recoveryWords } = await a.sync.create();
      assert.equal(recoveryWords.split(" ").length, 24);
      assert.equal(await b.sync.status(), undefined);
      const statuses: SyncStatus[] = [];
      a.on("syncStatus", (s) => statuses.push(s));
      await a.sync.start();
      await until("a to be up to date", async () => {
        const s = await a.sync.status();
        return s?.state === "upToDate" && s.pendingUp === 0;
      });
      assert.ok(statuses.some((s) => s.state === "upToDate"));
      const fingerprintA = await a.sync.fingerprint();
      assert.match(fingerprintA ?? "", /^[0-9a-f]{64}$/);

      // Pairing: A confirms the device that asks; B joins.
      const eventsA: PairingEvent[] = [];
      const eventsB: PairingEvent[] = [];
      a.on("pairing", (event) => {
        eventsA.push(event);
        if (event.kind === "asksToJoin") a.sync.confirmPairing(event.pairing).catch(() => {});
      });
      b.on("pairing", (event) => eventsB.push(event));
      const code = await a.sync.pairingCode("scanned");
      assert.equal(code.kind, "scanned");
      assert.ok(code.code instanceof Uint8Array);
      const joined = await b.sync.pairWithCode(code.code);
      assert.match(joined.fingerprint, /^[0-9a-f]{64}$/);
      await until("b to hold a's note", () => b.collections.notes.get("1"));
      assert.ok(
        eventsA.some((e) => e.kind === "asksToJoin" && e.fingerprint === joined.fingerprint),
      );
      assert.ok(eventsB.some((e) => e.kind === "joining"));
      assert.equal(await b.sync.fingerprint(), joined.fingerprint);
      assert.equal(await b.sync.syncId(), await a.sync.syncId());

      // Writes after pairing, both ways.
      await b.collections.notes.insert({ id: "2", text: "from b" });
      await until("a to hold b's note", () => a.collections.notes.get("2"));
      await a.collections.notes.update("1", { text: "edited on a" });
      await until("b to see a's edit", async () => {
        const note = await b.collections.notes.get("1");
        return note?.text === "edited on a";
      });
      const devices = (await a.sync.status())?.devices ?? [];
      assert.deepEqual(
        devices
          .filter((d) => d.current)
          .map((d) => d.fingerprint)
          .sort(),
        [fingerprintA, joined.fingerprint].sort(),
      );
    } finally {
      await a.close();
      await b.close();
    }
  });

  test("the last device leaves only when told to, and a leave can be given up", async () => {
    const a = await device("l");
    const change = async () => (await a.sync.status())?.change;
    try {
      await a.sync.create();
      assert.equal(await change(), null);
      await assert.rejects(a.sync.cancelChange(), InvalidValueError);
      await a.sync.leave();
      assert.deepEqual(await change(), {
        kind: "leave",
        devices: [],
        keep: [],
        waitsFor: "connection",
        missing: [],
        notUploaded: [],
      });
      await a.sync.start();
      await until(
        "the leave to wait for another device",
        async () => (await change())?.waitsFor === "otherDevice",
      );
      await a.sync.cancelChange();
      assert.equal(await change(), null);
      const other = "ab".repeat(32);
      await assert.rejects(a.sync.removeDevices([other], { anyway: true }), InvalidValueError);
      await a.sync.leave({ anyway: true });
      await until(
        "the device to have left",
        async () => (await a.sync.status())?.state === "stopped",
      );
    } finally {
      await a.close();
    }
  });

  test("a device that synced resumes when it opens again", async () => {
    const dir = tempDir();
    const options = {
      name: "notes",
      path: join(dir, "a.cairndb"),
      deviceFolder: join(dir, "devices"),
      collections: notes,
      encryption: false as const,
      sync: sync({ relay: origin, batchWindow: 0, deviceKeysKey: new Uint8Array(32).fill(7) }),
    };
    const first = await createDatabase(options);
    await first.sync.create();
    await first.sync.start();
    await until(
      "the database to be up to date",
      async () => (await first.sync.status())?.state === "upToDate",
    );
    const fingerprint = await first.sync.fingerprint();
    await first.close();

    // The device keys are sealed: without the key that sealed them, sync cannot resume.
    const keyless = await createDatabase({ ...options, sync: sync({ relay: origin }) });
    await assert.rejects(keyless.sync.status(), (error: Error) => /no key/.test(error.message));
    await keyless.close();

    const again = await createDatabase(options);
    try {
      assert.equal(await again.sync.fingerprint(), fingerprint);
      await again.collections.notes.insert({ id: "x", text: "after a restart" });
      await until("the write to be sent", async () => {
        const s = await again.sync.status();
        return s?.state === "upToDate" && s.pendingUp === 0;
      });
    } finally {
      await again.close();
    }
  });

  test("device keys sealed after they were kept unsealed leave no unsealed copy", async () => {
    const dir = tempDir();
    const devices = join(dir, "devices");
    const options = {
      name: "notes",
      path: join(dir, "a.cairndb"),
      deviceFolder: devices,
      collections: notes,
      encryption: false as const,
      sync: sync({ relay: origin, start: false, deviceKeysKey: false }),
    };
    const first = await createDatabase(options);
    await first.sync.create();
    await first.close();
    // The seeds as kept unsealed: a first byte 0, then the 32 bytes.
    const records = () => readdirSync(devices).filter((name) => name.endsWith(".sqlite"));
    const seeds: Uint8Array[] = [];
    for (const name of records()) {
      const record = new DatabaseSync(join(devices, name), { readOnly: true });
      try {
        for (const row of record.prepare("SELECT value FROM sync_keys").all()) {
          const value = row.value as Uint8Array;
          if (value[0] === 0) seeds.push(value.subarray(1));
        }
      } finally {
        record.close();
      }
    }
    assert.ok(seeds.length > 0);

    // Opened with a key, the device keys are sealed in place, and none is left in the files.
    const deviceKeysKey = new Uint8Array(32).fill(9);
    const sealed = await createDatabase({
      ...options,
      sync: sync({ relay: origin, start: false, deviceKeysKey }),
    });
    // Checked while the record is still open, before its close checkpoints the WAL, and after.
    const noSeedLeft = () => {
      for (const name of readdirSync(devices)) {
        const bytes = readFileSync(join(devices, name));
        for (const seed of seeds) {
          assert.equal(bytes.indexOf(seed), -1, `a seed is left in ${name}`);
        }
      }
    };
    try {
      await sealed.sync.fingerprint();
      noSeedLeft();
    } finally {
      await sealed.close();
    }
    noSeedLeft();
  });
});

// A relay of its own: one takes 10 logins a minute from an address.
describe("a recovery with the words through the relay program", { skip: noRelay }, () => {
  let relay: Awaited<ReturnType<typeof startRelay>> | undefined;

  before(async () => {
    relay = await startRelay();
  });

  after(() => relay?.stop());

  const device = (name: string) => deviceOf(relay?.origin ?? "", name);

  /** Waits until `db` is up to date and sent all it wrote. */
  const settled = (db: Awaited<ReturnType<typeof device>>) =>
    until("the device to be up to date", async () => {
      const s = await db.sync.status();
      return s?.state === "upToDate" && s.pendingUp === 0 && s;
    });

  /** Calls `recover`, and gives the first `recovery` event after it. */
  function recover(db: Awaited<ReturnType<typeof device>>, words: string, syncId?: string) {
    return new Promise<RecoveryEvent>((resolve, reject) => {
      const off = db.on("recovery", (event) => {
        off();
        resolve(event);
      });
      db.sync.recover(words, syncId === undefined ? {} : { syncId }).catch(reject);
    });
  }

  test("the recovery words bring the database back when every device is lost", async () => {
    const lost = await device("a");
    await lost.collections.notes.insert({ id: "1", text: "kept by the relay" });
    const { recoveryWords } = await lost.sync.create();
    await settled(lost);
    const syncId = await lost.sync.syncId();
    const fingerprint = await lost.sync.fingerprint();
    await lost.close();

    const found = await device("n");
    try {
      await assert.rejects(found.sync.recover("not the words"), InvalidValueError);
      assert.deepEqual(await recover(found, recoveryWords), { kind: "joining", syncId });
      const note = await until("the note", () => found.collections.notes.get("1"));
      assert.equal(note.text, "kept by the relay");
      const { devices, needsWords } = await settled(found);
      assert.equal(needsWords, false);
      assert.equal(devices.filter((d) => d.current).length, 2);
      // Now a device as any other: it removes the lost one, and writes.
      await found.sync.removeDevices([fingerprint ?? ""]);
      await until("the lost device to be removed", async () => {
        const status = await found.sync.status();
        return status?.devices.find((d) => d.fingerprint === fingerprint)?.current === false;
      });
      await found.collections.notes.insert({ id: "2", text: "from the new device" });
      await settled(found);
    } finally {
      await found.close();
    }
  });

  test("a recovery that ends without a database changes nothing", async () => {
    const a = await device("a");
    const { recoveryWords: words } = await a.sync.create();
    await a.close();
    const db = await device("n");
    try {
      const strangers =
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
      assert.deepEqual(await recover(db, strangers), { kind: "failed", reason: "notFound" });
      assert.equal(await db.sync.status(), undefined);
      const wrongId = "00".repeat(16);
      assert.deepEqual(await recover(db, words, wrongId), { kind: "failed", reason: "notFound" });
      await assert.rejects(db.sync.recover(words, { syncId: "zz" }), InvalidValueError);
      // The same database can sync as a new one.
      await db.sync.create();
      await settled(db);
      // A database that syncs already is not recovered into.
      await assert.rejects(db.sync.recover(words), InvalidValueError);
      await settled(db);
    } finally {
      await db.close();
    }
  });

  test("a recovery needs an empty database", async () => {
    const db = await device("n");
    try {
      await db.collections.notes.insert({ id: "1", text: "mine" });
      const words =
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
      await assert.rejects(db.sync.recover(words), DatabaseNotEmptyError);
    } finally {
      await db.close();
    }
  });

  test("a recovery without a connection says so", async () => {
    const own = await startRelay();
    const db = await deviceOf(own.origin, "n");
    await own.stop();
    try {
      const words =
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
      assert.deepEqual(await recover(db, words), { kind: "failed", reason: "offline" });
    } finally {
      await db.close();
    }
  });
});

describe("a restored file that syncs", { skip: noRelay }, () => {
  test("a file put back from a backup says how many changes only it holds", async () => {
    // Its own relay: it opens many connections, which a relay limits for each address.
    const relay = await startRelay();
    const origin = relay.origin;
    const dir = tempDir();
    const options = {
      name: "notes",
      path: join(dir, "a.cairndb"),
      deviceFolder: join(dir, "devices"),
      collections: notes,
      encryption: false as const,
      sync: sync({ relay: origin, batchWindow: 0, deviceKeysKey: false }),
    };
    const first = await createDatabase(options);
    await first.sync.create();
    await first.sync.start();
    await until(
      "the database to be up to date",
      async () => (await first.sync.status())?.state === "upToDate",
    );
    const device = await first.sync.fingerprint();
    await first.close();

    // Two changes that are never sent, and a backup that holds them.
    const stopped = {
      ...options,
      sync: sync({ relay: origin, start: false, deviceKeysKey: false }),
    };
    const offline = await createDatabase(stopped);
    await offline.collections.notes.insert({ id: "1", text: "one" });
    await offline.collections.notes.insert({ id: "2", text: "two" });
    await offline.close();
    copyFileSync(options.path, join(dir, "backup"));
    const later = await createDatabase(stopped);
    await later.collections.notes.insert({ id: "3", text: "after the backup" });
    await later.close();
    copyFileSync(join(dir, "backup"), options.path);

    const restored = await createDatabase(options);
    try {
      await restored.collections.notes.insert({ id: "4", text: "after the restore" });
      const notice = await until("the notice", async () => {
        const notices = (await restored.sync.status())?.notices ?? [];
        return notices.find((notice) => notice.kind === "onlyInThisCopy");
      });
      assert.deepEqual(notice, { kind: "onlyInThisCopy", device, changes: 2 });
      assert.notEqual(await restored.sync.fingerprint(), device);
    } finally {
      await restored.close();
      await relay.stop();
    }
  });
});
