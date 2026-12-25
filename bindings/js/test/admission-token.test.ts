/**
 * `admissionToken`: a new database on a relay with token admission. The token's form is checked
 * against the protocol's vector by the site's sample (`site/samples/run/admission-token.ts`).
 */
import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { afterEach, beforeEach, describe, test } from "node:test";
import { createDatabase, type Database, InvalidValueError } from "../src/node.ts";
import { type AdmissionTokenSource, type SyncOptions, sync } from "../src/sync-setup.ts";
import { ADMISSION_KEY as KEY, admissionToken as token } from "./admission-token.ts";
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

/** Opens the database in `dir`; what the app's `admissionToken` throws goes to `errors`. */
function open(
  relay: string,
  dir: string,
  admissionToken: AdmissionTokenSource | undefined,
  { errors = [], ...tuning }: { errors?: unknown[] } & Partial<SyncOptions> = {},
) {
  return createDatabase({
    name: "notes",
    path: join(dir, "notes.cairndb"),
    deviceFolder: join(dir, "devices"),
    collections: notes,
    encryption: false,
    onListenerError: (error) => errors.push(error),
    sync: sync({
      relay,
      batchWindow: 0,
      deviceKeysKey: false,
      retryLater: 1_000,
      reconnect: { first: 1_000, max: 10_000 },
      ...(admissionToken ? { admissionToken } : {}),
      ...tuning,
    }),
  });
}

const upToDate = (db: Pick<Database, "sync">) =>
  until("the database to be up to date", async () => {
    const status = await db.sync.status();
    return status?.state === "upToDate" && status.pendingUp === 0;
  });

const errorIs = (db: Pick<Database, "sync">, name: string) =>
  until(`the error ${name}`, async () => (await db.sync.status())?.error?.name === name);

describe("the option `admissionToken`", { skip: wasmMissing() }, () => {
  test("it must be a function", () => {
    assert.throws(
      () => sync({ relay: "https://relay.example.org", admissionToken: "x" as never }),
      InvalidValueError,
    );
  });

  test("a fixed `admission` beside it is refused", async () => {
    const db = await open("https://relay.example.org", tempDir(), (id) => token(id));
    try {
      const admission = new Uint8Array(1);
      await assert.rejects(db.sync.create({ admission }), /not both/);
      await db.sync.create();
      const { token: choice } = await db.sync.previewStartOver();
      await assert.rejects(db.sync.startOver(choice, { admission }), /not both/);
    } finally {
      await db.close();
    }
  });
});

describe("a relay with token admission", { skip: relayMissing() }, () => {
  let relay: Awaited<ReturnType<typeof startRelay>> | undefined;
  let origin = "";

  // One for each test: a relay takes 10 logins a minute from one address.
  beforeEach(async () => {
    relay = await startRelay({
      CAIRNDB_RELAY_ADMISSION: "token",
      CAIRNDB_RELAY_ADMISSION_KEYS: KEY.toString("hex"),
      CAIRNDB_RELAY_DATABASES_PER_SUBJECT: "2",
    });
    origin = relay.origin;
  });

  afterEach(() => relay?.stop());

  test("a device creates a database, and another pairs without a token", async () => {
    const asked: string[] = [];
    const a = await open(origin, tempDir(), async (syncId) => {
      asked.push(syncId);
      return token(syncId, { subject: "pair" });
    });
    const b = await open(origin, tempDir(), () => assert.fail("a paired device needs no token"));
    try {
      await a.collections.notes.insert({ id: "1", text: "from a" });
      await a.sync.create();
      await upToDate(a);
      assert.deepEqual(asked, [await a.sync.syncId()]);
      a.on("pairing", (event) => {
        if (event.kind === "asksToJoin") a.sync.confirmPairing(event.pairing).catch(() => {});
      });
      const { code } = await a.sync.pairingCode("scanned");
      await b.sync.pairWithCode(code);
      await until("b to hold a's note", () => b.collections.notes.get("1"));
    } finally {
      await a.close();
      await b.close();
    }
  });

  test("the token is asked for when the database is created there, also after a restart", async () => {
    const dir = tempDir();
    // Never connected: `create` works, and nothing is asked.
    const offline = await open(origin, dir, () => assert.fail("asked too early"), { start: false });
    const { recoveryWords } = await offline.sync.create();
    await offline.sync.stop();
    await offline.close();
    assert.equal(recoveryWords.split(" ").length, 24);

    const made: Uint8Array[] = [];
    const db = await open(origin, dir, (syncId) => {
      made.push(token(syncId, { subject: "restart" }));
      return made[0] as Uint8Array;
    });
    try {
      await upToDate(db);
      assert.equal(made.length, 1);
    } finally {
      await db.close();
    }
    // The token is a secret that admits whoever holds it: it is not kept.
    for (const name of ["notes.cairndb", "notes.cairndb-wal"]) {
      const file = join(dir, name);
      if (existsSync(file))
        assert.ok(!readFileSync(file).includes(Buffer.from(made[0] as Uint8Array)));
    }
  });

  test("when the function fails, sync asks again, and the app hears of its error", async () => {
    const errors: unknown[] = [];
    const answers: AdmissionTokenSource[] = [
      () => {
        throw new Error("signed out");
      },
      () => Promise.reject(new Error("server down")),
      () => "text" as never,
      (syncId) => token(syncId, { subject: "fails" }),
    ];
    const db = await open(
      origin,
      tempDir(),
      (id) => (answers.shift() as AdmissionTokenSource)(id),
      {
        errors,
      },
    );
    try {
      await db.sync.create();
      await errorIs(db, "admissionUnavailable");
      // Writing does not wait for it.
      await db.collections.notes.insert({ id: "1", text: "meanwhile" });
      await upToDate(db);
      assert.deepEqual(
        errors.map((error) => (error as Error).message.replace(/ must give .*/, "")),
        ["signed out", "server down", "`admissionToken`"],
      );
      assert.equal((await db.sync.status())?.error, null);
    } finally {
      await db.close();
    }
  });

  test("a token the relay refuses stops sync until the app asks again", async () => {
    const bad = [
      (syncId: string) => token(syncId, { key: Buffer.alloc(32, 1) }),
      (syncId: string) => token(syncId, { expires: Date.now() - 1_000 }),
      () => token("ab".repeat(16)),
    ];
    let asked = 0;
    const db = await open(origin, tempDir(), (syncId) => {
      asked++;
      return (bad.shift() ?? ((id) => token(id, { subject: "refused" })))(syncId);
    });
    try {
      await db.sync.create();
      for (const times of [1, 2, 3]) {
        await until(`refusal ${times}`, async () => {
          const status = await db.sync.status();
          return (
            asked === times &&
            status?.state === "stopped" &&
            status.error?.name === "admissionRefused"
          );
        });
        // Not asked again by itself.
        await new Promise((resolve) => setTimeout(resolve, 300));
        assert.equal(asked, times);
        await db.sync.syncNow();
      }
      await upToDate(db);
    } finally {
      await db.close();
    }
  });

  test("past the account's limit the app sees `quotaExceeded`; starting over asks anew", async () => {
    const asked: string[] = [];
    const source: AdmissionTokenSource = (syncId) => {
      asked.push(syncId);
      return token(syncId, { subject: "limit" });
    };
    const db = await open(origin, tempDir(), source);
    try {
      await db.sync.create();
      await upToDate(db);
      for (const expected of ["upToDate", "quotaExceeded"]) {
        const { token: choice } = await db.sync.previewStartOver();
        await db.sync.startOver(choice);
        if (expected === "upToDate") await upToDate(db);
        else await errorIs(db, expected);
      }
      assert.equal(new Set(asked).size, 3, "a new database each time");
    } finally {
      await db.close();
    }
  });

  test("without the option, the relay's refusal shows", async () => {
    const db = await open(origin, tempDir(), undefined);
    try {
      await db.sync.create();
      await errorIs(db, "admissionRefused");
    } finally {
      await db.close();
    }
  });
});
