/**
 * Encryption at rest in Node (`spec/encryption.md` sections 5 and 11): each way to unlock, a
 * wrong key, the files on disk, the options without the import, and the copies that turn
 * encryption on or off and change the key.
 */
import assert from "node:assert/strict";
import { createHmac } from "node:crypto";
import { existsSync, readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, test } from "node:test";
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
  InvalidValueError,
  KeyUnavailableError,
  WrongKeyError,
} from "../src/node.ts";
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
