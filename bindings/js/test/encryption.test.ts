/**
 * Encryption at rest in Node (`spec/encryption.md` sections 5 and 11): each way to unlock, a
 * wrong key, the files on disk, the options without the import, and the copies that turn
 * encryption on or off and change the key.
 */
import assert from "node:assert/strict";
import { createHmac } from "node:crypto";
import { existsSync, readdirSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { describe, test } from "node:test";
import type { WireWay } from "../src/encryption-data.ts";
import {
  type ChallengeKey,
  changeEncryptionKey,
  decryptDatabase,
  type Encryption,
  type EncryptionOptions,
  encryptDatabase,
  encryption,
} from "../src/encryption-node.ts";
import {
  createDatabase,
  DatabaseLockedError,
  deleteDatabase,
  InvalidValueError,
  KeyUnavailableError,
  StorageError,
  WrongKeyError,
} from "../src/node.ts";
import { nodeFs } from "../src/node-fs.ts";
import { importGlue } from "../src/wasm.ts";
import { tempDir } from "./temp-dir.ts";
import { wasmMissing } from "./wasm-available.ts";

const skip = wasmMissing();

const notes = {
  notes: {
    schema: {
      primaryKey: "id",
      fields: { id: { type: "string" }, title: { type: "string" } },
    },
  },
} as const;

/** A title no byte on disk may show. */
const SECRET = "a title no disk byte may show";

/** A key kept apart from the app: an HMAC of the challenge, as a non-extractable key gives. */
function challengeKey(secret: string): ChallengeKey {
  return {
    id: "device",
    answer: (challenge) => new Uint8Array(createHmac("sha256", secret).update(challenge).digest()),
  };
}

async function write(path: string, unlock: Encryption | undefined, title = SECRET) {
  const db = await createDatabase({
    name: "notes",
    path,
    collections: notes,
    ...(unlock ? { encryption: unlock } : {}),
  });
  await db.collections.notes.upsert({ id: "a", title });
  await db.close();
}

async function read(path: string, unlock: Encryption | undefined): Promise<unknown> {
  const db = await createDatabase({
    name: "notes",
    path,
    collections: notes,
    ...(unlock ? { encryption: unlock } : {}),
  });
  try {
    return (await db.collections.notes.get("a"))?.title;
  } finally {
    await db.close();
  }
}

/** Makes the key file of a database not made yet at `path`, as a browser does ahead of the open. */
async function makeKeyFile(path: string, ways: WireWay[]) {
  const build = new URL("../src/wasm/encryption/", import.meta.url);
  const wasm = await importGlue(new URL("cairndb_wasm.js", build).href);
  wasm.initSync({ module: readFileSync(new URL("cairndb_wasm_bg.wasm", build)) });
  (globalThis as Record<string, unknown>).__cairndbNodeFs = nodeFs;
  wasm.installNodefs();
  // biome-ignore lint/style/noNonNullAssertion: the encryption build has these
  wasm.forgetUnlocked!(wasm.createKeyFile!(path, "notes", { ways }, 4096));
}

/** A challenge key that counts how many times it is asked. */
function countedKey(secret: string): ChallengeKey & { asked: number } {
  const key = challengeKey(secret);
  const counted = {
    id: "device",
    asked: 0,
    answer: (challenge: Uint8Array) => {
      counted.asked++;
      return key.answer(challenge);
    },
  };
  return counted;
}

/** A key store in memory. */
function memoryStore() {
  const keys = new Map<string, Uint8Array>();
  return {
    keys,
    store: {
      id: "notes",
      get: (id: string | Uint8Array) => keys.get(String(id)),
      put: (id: string | Uint8Array, key: Uint8Array) => {
        keys.set(String(id), key);
      },
    },
  };
}

/** Whether any file in `dir` holds `text`. */
function onDisk(dir: string, text: string): boolean {
  return readdirSync(dir).some((name) => readFileSync(join(dir, name)).includes(text));
}

describe("encryption at rest in Node", { skip }, () => {
  const key = new Uint8Array(32).fill(7);

  for (const [way, options, wrong] of [
    ["a key", { key, keyId: "server" }, { key: new Uint8Array(32).fill(8), keyId: "server" }],
    ["a passphrase", { passphrase: "correct horse" }, { passphrase: "wrong horse" }],
    ["a challenge", { challenge: challengeKey("one") }, { challenge: challengeKey("two") }],
  ] as [string, EncryptionOptions, EncryptionOptions][]) {
    test(`${way} creates, reopens and refuses a wrong secret`, async () => {
      const dir = tempDir();
      const path = join(dir, "notes.cairndb");
      await write(path, encryption(options));
      assert.ok(existsSync(`${path}-key`));
      assert.equal(onDisk(dir, SECRET), false);
      assert.equal(await read(path, encryption(options)), SECRET);
      await assert.rejects(read(path, encryption(wrong)), WrongKeyError);
      // Plain, an encrypted file is not read as a database.
      await assert.rejects(read(path, undefined), InvalidValueError);
    });
  }

  test("a key file made with two ways opens with either", async () => {
    const path = join(tempDir(), "notes.cairndb");
    await write(path, encryption({ passphrase: "correct horse", key }));
    assert.equal(await read(path, encryption({ key })), SECRET);
    assert.equal(await read(path, encryption({ passphrase: "correct horse" })), SECRET);
  });

  test("a challenge not answered leaves the other ways to try", async () => {
    const path = join(tempDir(), "notes.cairndb");
    await write(path, encryption({ passphrase: "correct horse", challenge: challengeKey("one") }));
    const cancelled = {
      id: "device",
      answer: () => {
        throw new Error("the person cancelled");
      },
    };
    const both = encryption({ passphrase: "correct horse", challenge: cancelled });
    assert.equal(await read(path, both), SECRET);
    await assert.rejects(read(path, encryption({ challenge: cancelled })), KeyUnavailableError);
  });

  test("an open encrypted database deletes its key file too", async () => {
    const dir = tempDir();
    const path = join(dir, "notes.cairndb");
    await write(path, encryption({ key }));
    const db = await createDatabase({
      name: "notes",
      path,
      encryption: encryption({ key }),
      collections: notes,
    });
    await db.deleteDatabase();
    assert.deepEqual(
      readdirSync(dir).filter((name) => name.startsWith("notes")),
      [],
    );
  });

  test("a cancelled challenge is KeyUnavailableError", async () => {
    const path = join(tempDir(), "notes.cairndb");
    const cancelled = encryption({
      challenge: {
        answer: () => {
          throw new Error("the person cancelled");
        },
      },
    });
    await assert.rejects(read(path, cancelled), KeyUnavailableError);
  });

  test("options not made by `encryption`, or none to unlock, are refused", async () => {
    const path = join(tempDir(), "notes.cairndb");
    await assert.rejects(
      createDatabase({
        name: "notes",
        path,
        encryption: { passphrase: "x" } as unknown as Encryption,
      }),
      (error: InvalidValueError) => error.message.includes("cairndb/encryption"),
    );
    assert.throws(() => encryption({}), InvalidValueError);
    assert.throws(() => encryption({ key: new Uint8Array(3) }), InvalidValueError);
    await assert.rejects(
      createDatabase({ name: "notes", encryption: encryption({ passphrase: "x" }) }),
      InvalidValueError,
    );
  });

  test("a passphrase cost outside the limits is refused", async () => {
    const path = join(tempDir(), "notes.cairndb");
    const cheap = encryption({
      passphrase: "x",
      passphraseCost: { memory: 1024, passes: 1, lanes: 1 },
    });
    await assert.rejects(write(path, cheap), InvalidValueError);
  });

  test("copies turn encryption on, change the key and turn it off", async () => {
    const dir = tempDir();
    const path = join(dir, "notes.cairndb");
    const first = () => encryption({ key });
    const second = () => encryption({ challenge: challengeKey("two") });
    await write(path, undefined);
    assert.equal(onDisk(dir, SECRET), true);

    await encryptDatabase({ name: "notes", path }, first());
    assert.equal(onDisk(dir, SECRET), false);
    assert.equal(await read(path, first()), SECRET);

    await changeEncryptionKey({ name: "notes", path }, first(), second());
    await assert.rejects(read(path, first()), WrongKeyError);
    assert.equal(await read(path, second()), SECRET);

    await assert.rejects(decryptDatabase({ name: "notes", path }, first()), WrongKeyError);
    await decryptDatabase({ name: "notes", path }, second());
    assert.equal(existsSync(`${path}-key`), false);
    assert.equal(await read(path, undefined), SECRET);
  });

  test("the ways are tried in the order given, and a challenge is asked only in its turn", async () => {
    const path = join(tempDir(), "notes.cairndb");
    await write(path, encryption({ key, challenge: challengeKey("one") }));
    const after = countedKey("one");
    assert.equal(await read(path, encryption({ key, challenge: after })), SECRET);
    assert.equal(after.asked, 0);
    const before = countedKey("one");
    assert.equal(await read(path, encryption({ challenge: before, key })), SECRET);
    assert.equal(before.asked, 1);
    // A wrong key first: the challenge is asked next, once.
    const next = countedKey("one");
    const wrongKey = new Uint8Array(32).fill(9);
    assert.equal(await read(path, encryption({ key: wrongKey, challenge: next })), SECRET);
    assert.equal(next.asked, 1);
  });

  test("a key store keeps a new database's key and gives it back", async () => {
    const path = join(tempDir(), "notes.cairndb");
    const { keys, store } = memoryStore();
    await write(path, encryption({ keyStore: store }));
    assert.equal(keys.get("notes")?.length, 32);
    assert.equal(await read(path, encryption({ keyStore: store })), SECRET);
    const empty = memoryStore().store;
    await assert.rejects(read(path, encryption({ keyStore: empty })), KeyUnavailableError);
    assert.throws(
      () => encryption({ keyStore: { get: () => undefined } } as unknown as EncryptionOptions),
      InvalidValueError,
    );
    // A key store is asked only when the key file has a place for its key, as in Rust.
    let asked = 0;
    const counting = {
      ...store,
      id: "other",
      get: () => {
        asked++;
        return undefined;
      },
    };
    await assert.rejects(
      read(path, encryption({ keyStore: counting, passphrase: "wrong" })),
      WrongKeyError,
    );
    assert.equal(asked, 0);
    // A store that fails ends the open with `storage`.
    const failing = {
      ...store,
      get: () => {
        throw new Error("the store is offline");
      },
    };
    await assert.rejects(read(path, encryption({ keyStore: failing, key })), StorageError);
  });

  test("a plain or missing database is refused before the app is asked anything", async () => {
    const path = join(tempDir(), "plain.cairndb");
    await write(path, undefined);
    let asked = 0;
    const challenge = {
      answer: () => {
        asked++;
        return new Uint8Array(32);
      },
    };
    const { keys, store } = memoryStore();
    for (const options of [{ challenge }, { keyStore: store }, { challenge, key }]) {
      await assert.rejects(read(path, encryption(options)), InvalidValueError);
    }
    // The source of a change must exist: no prompt, and no key put in the store.
    const missing = join(tempDir(), "missing.cairndb");
    await assert.rejects(
      decryptDatabase({ name: "missing", path: missing }, encryption({ keyStore: store })),
      InvalidValueError,
    );
    assert.equal(asked, 0);
    assert.equal(keys.size, 0);
  });

  test("the file key itself opens the database it made", async () => {
    const path = join(tempDir(), "notes.cairndb");
    const fileKey = new Uint8Array(32).fill(3);
    await write(path, encryption({ fileKey, passphrase: "correct horse" }));
    assert.equal(await read(path, encryption({ fileKey })), SECRET);
    assert.equal(await read(path, encryption({ passphrase: "correct horse" })), SECRET);
    await assert.rejects(
      read(path, encryption({ fileKey: new Uint8Array(32).fill(4) })),
      WrongKeyError,
    );
  });

  test("a closed encrypted database is deleted by its location", async () => {
    const dir = tempDir();
    const path = join(dir, "notes.cairndb");
    await write(path, encryption({ key }));
    writeFileSync(`${path}.next`, "left by a change that was not made");
    await deleteDatabase({ name: "notes", path });
    assert.deepEqual(
      readdirSync(dir).filter((name) => name.startsWith("notes")),
      [],
    );
    // Opened without collections, it is deleted by its location too.
    await write(path, encryption({ key }));
    const db = await createDatabase({ name: "notes", path, encryption: encryption({ key }) });
    await db.deleteDatabase();
    assert.deepEqual(
      readdirSync(dir).filter((name) => name.startsWith("notes")),
      [],
    );
  });

  test("a temporary file a stop left is removed at the next open", async () => {
    const dir = tempDir();
    const path = join(dir, "notes.cairndb");
    await write(path, encryption({ key }));
    writeFileSync(`${path}-key.tmp`, "a key file a stop left half written");
    assert.equal(await read(path, encryption({ key })), SECRET);
    assert.equal(existsSync(`${path}-key.tmp`), false);
    // Beside a file that is not CairnDB's, nothing is removed.
    const other = join(dir, "other.bin");
    writeFileSync(other, Buffer.alloc(4096, 7));
    writeFileSync(`${other}-key.tmp`, "not CairnDB's");
    await assert.rejects(read(other, encryption({ key })), InvalidValueError);
    await assert.rejects(read(other, undefined), InvalidValueError);
    assert.equal(existsSync(`${other}-key.tmp`), true);
  });

  test("a key file a creation left is kept when a way opens it", async () => {
    const dir = tempDir();
    const path = join(dir, "notes.cairndb");
    // Only the key file is there, as a creation that stopped leaves it.
    await makeKeyFile(path, [{ kind: "key", identifier: new Uint8Array(), key }]);
    const bytes = readFileSync(`${path}-key`);
    // A cancelled prompt ends the open and leaves that key file as it is.
    const cancelled = {
      id: "device",
      answer: () => {
        throw new Error("cancelled");
      },
    };
    await assert.rejects(read(path, encryption({ challenge: cancelled })), KeyUnavailableError);
    assert.deepEqual(readFileSync(`${path}-key`), bytes);
    await write(path, encryption({ key }));
    // Used, and raised once the database was made (section 5.7): the same file id and slots.
    const after = readFileSync(`${path}-key`);
    assert.deepEqual(after.subarray(22, 38), bytes.subarray(22, 38));
    assert.deepEqual([bytes[21], after[21]], [1, 2]);
    assert.equal(existsSync(`${path}-key.replaced-1`), false);
    assert.equal(await read(path, encryption({ key })), SECRET);
  });

  test("a key file that does not unlock is kept aside, and a damaged one fails the open", async () => {
    const dir = tempDir();
    const path = join(dir, "notes.cairndb");
    await write(path, encryption({ key }));
    // The database moves away, and its key file stays behind.
    const moved = join(dir, "moved.cairndb");
    for (const name of readdirSync(dir)) {
      if (name.startsWith("notes.cairndb") && !name.endsWith("-key") && !name.endsWith(".lock")) {
        renameSync(join(dir, name), join(dir, name.replace("notes", "moved")));
      }
    }
    // An open with another key makes a new database, and keeps the old key file aside.
    const other = new Uint8Array(32).fill(9);
    await write(path, encryption({ key: other }), "another title");
    assert.equal(await read(path, encryption({ key: other })), "another title");
    // Put back beside the moved database, the old key file opens it.
    renameSync(`${path}-key.replaced-1`, `${moved}-key`);
    assert.equal(await read(moved, encryption({ key })), SECRET);
    // A key file that cannot be read is not replaced.
    const damaged = join(dir, "damaged.cairndb");
    writeFileSync(`${damaged}-key`, "not a key file");
    await assert.rejects(write(damaged, encryption({ key })));
    assert.equal(readFileSync(`${damaged}-key`, "utf8"), "not a key file");
    assert.equal(existsSync(`${damaged}-key.replaced-1`), false);
  });

  test("a plain database encrypted or deleted beside another's key file leaves that file", async () => {
    const dir = tempDir();
    const path = join(dir, "notes.cairndb");
    const moved = join(dir, "moved.cairndb");
    await write(path, encryption({ key }));
    const keyFile = readFileSync(`${path}-key`);
    renameSync(path, moved);
    // Plain databases made where it was, deleted by name, twice, and while open.
    await write(path, undefined);
    await deleteDatabase({ name: "notes", path });
    await deleteDatabase({ name: "notes", path });
    assert.equal(existsSync(path), false);
    const db = await createDatabase({ name: "notes", path, collections: notes });
    await db.deleteDatabase();
    assert.deepEqual(readFileSync(`${path}-key`), keyFile);
    // Turning encryption on keeps it aside, and says so under the database's name.
    await write(path, undefined);
    const other = new Uint8Array(32).fill(9);
    const logged: string[] = [];
    await encryptDatabase(
      {
        name: "notes",
        path,
        log: { level: "warn", callback: (e) => logged.push(`${e.database} ${e.event}`) },
      },
      encryption({ key: other }),
    );
    assert.deepEqual(logged, ["notes keyFileReplaced"]);
    assert.deepEqual(readFileSync(`${path}-key.replaced-1`), keyFile);
    assert.equal(await read(path, encryption({ key: other })), SECRET);
    renameSync(`${path}-key.replaced-1`, `${moved}-key`);
    assert.equal(await read(moved, encryption({ key })), SECRET);
  });

  test("a database made with the same key where another was moved away has its own key file", async () => {
    const dir = tempDir();
    const path = join(dir, "notes.cairndb");
    const moved = join(dir, "moved.cairndb");
    await write(path, encryption({ key }));
    const keyFile = readFileSync(`${path}-key`);
    renameSync(path, moved);
    // The key opens the key file left behind, but that one's database was made already.
    await write(path, encryption({ key }), "another title");
    assert.deepEqual(readFileSync(`${path}-key.replaced-1`), keyFile);
    await deleteDatabase({ name: "notes", path });
    assert.equal(existsSync(`${path}-key`), false);
    renameSync(`${path}-key.replaced-1`, `${moved}-key`);
    assert.equal(await read(moved, encryption({ key })), SECRET);
  });

  test("a copy of an open database is refused", async () => {
    const path = join(tempDir(), "notes.cairndb");
    const db = await createDatabase({ name: "notes", path, collections: notes });
    try {
      await assert.rejects(
        encryptDatabase({ name: "notes", path }, encryption({ key })),
        DatabaseLockedError,
      );
    } finally {
      await db.close();
    }
  });
});
