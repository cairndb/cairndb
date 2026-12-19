/**
 * Sync in Node (`db.sync`, `cairndb/sync`): two devices through the relay program on
 * localhost, and the option checks. The relay program is the workspace's `cairndb-relay`
 * binary, built by `cargo build -p cairndb-relay-server`; without it, the two-device tests are
 * skipped (unless `REQUIRE_RELAY` is set).
 */
import assert from "node:assert/strict";
import { type ChildProcess, spawn } from "node:child_process";
import { existsSync } from "node:fs";
import { createServer } from "node:net";
import { join } from "node:path";
import { after, before, describe, test } from "node:test";
import { fileURLToPath } from "node:url";
import { encryption } from "../src/encryption-node.ts";
import { createDatabase, InvalidValueError } from "../src/node.ts";
import { type PairingEvent, type SyncStatus, sync } from "../src/sync-setup.ts";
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

const RELAY = fileURLToPath(
  new URL(
    `../../../target/debug/cairndb-relay${process.platform === "win32" ? ".exe" : ""}`,
    import.meta.url,
  ),
);

function relayMissing(): string | false {
  if (existsSync(RELAY)) return false;
  if (process.env.REQUIRE_RELAY) throw new Error(`no relay program at ${RELAY}`);
  return "no relay program (run `cargo build -p cairndb-relay-server`)";
}

const skip = wasmMissing();
const noRelay = skip || relayMissing();

/** A free port on localhost. */
function freePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const server = createServer();
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const port = (server.address() as { port: number }).port;
      server.close(() => resolve(port));
    });
  });
}

/** Waits until `check` gives a value other than `undefined` or `false`. */
async function until<T>(what: string, check: () => Promise<T | undefined | false>): Promise<T> {
  const end = Date.now() + 30_000;
  for (;;) {
    const value = await check();
    if (value !== undefined && value !== false) return value;
    if (Date.now() > end) throw new Error(`timed out waiting for ${what}`);
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
}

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

describe("two devices through the relay program", { skip: noRelay }, () => {
  let relay: ChildProcess | undefined;
  let origin = "";

  before(async () => {
    const port = await freePort();
    origin = `http://127.0.0.1:${port}`;
    relay = spawn(RELAY, [], {
      env: {
        ...process.env,
        CAIRNDB_RELAY_LISTEN: `127.0.0.1:${port}`,
        CAIRNDB_RELAY_ORIGIN: origin,
        CAIRNDB_RELAY_ADMISSION: "open",
        CAIRNDB_RELAY_STORE: join(tempDir(), "relay.sqlite3"),
      },
      stdio: "ignore",
    });
    await until("the relay to listen", async () => {
      try {
        return (await fetch(`${origin}/v1/health`)).ok;
      } catch {
        return false;
      }
    });
  });

  after(async () => {
    if (relay && relay.exitCode === null) {
      const exited = new Promise((resolve) => relay?.once("exit", resolve));
      relay.kill();
      await exited;
    }
  });

  /** A device's database in a file, encrypted, with sync to the relay. */
  function device(name: string) {
    const dir = tempDir();
    return createDatabase({
      name: "notes",
      path: join(dir, `${name}.cairndb`),
      deviceFolder: join(dir, "devices"),
      collections: notes,
      encryption: encryption({ key: new Uint8Array(32).fill(name.charCodeAt(0)) }),
      sync: sync({ relay: origin, batchWindow: 0 }),
    });
  }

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
});
