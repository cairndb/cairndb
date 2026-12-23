/**
 * Unlocking an encrypted database before it opens (`spec/encryption.md` section 5.2), in the
 * code that holds the files (a browser tab's Worker, or Node's process) or checks a tab's ways
 * against the key file the holding tab sends.
 *
 * The ways are tried one at a time, in the order the app gave them, as the Rust crate's
 * `Encryption::or` does. A challenge way or a key store way asks the app's function only when it
 * is reached, so no prompt shows when a way before it opens the database; a challenge way asks
 * its challenges one at a time and stops at the first answer that opens it, so a key whose
 * challenge slots share an id prompts once. The key file unlocked stays in the wasm build's
 * memory, and the database opens with the number it gives.
 */

import type {
  Asked,
  EncryptionData,
  EncryptionWire,
  WayRequest,
  WireWay,
} from "./encryption-data.ts";
import { type ErrorData, toErrorData } from "./errors.ts";

/** Asks the app's functions (`encryption-data.ts`, `answerWay`), wherever they are. */
export type Ask = (request: WayRequest) => Promise<Uint8Array | undefined>;

/** What is at a database's location before the open (the wasm build's `keyFileForOpen`). */
export interface KeyFileAtOpen {
  /** Whether a database is there: its main file is not empty. */
  database: boolean;
  /** The key file's bytes, if there is one the ways are tried on. */
  keyFile?: Uint8Array;
}

/**
 * The encryption to open the database at a location with, given what is there (`at`): its key
 * file unlocked by `data`'s ways; or, with no database, the ways a new key file is made with. A
 * key file a creation left there (`spec/encryption.md` section 5.7) is tried first and kept if a
 * way opens it, as the open does, so a key file another tab checked against stays the same. One
 * whose database was made, and is gone, is not in `at`: the open keeps it aside.
 *
 * @throws `invalidValue` if `existing` and there is no database (the source of a change),
 *   before the app is asked anything; otherwise as {@link unlockExisting} and
 *   {@link waysForNew}.
 */
export async function waysForOpen(
  data: EncryptionData,
  at: KeyFileAtOpen,
  ask: Ask,
  wasm: UnlockWasm,
  existing = false,
): Promise<EncryptionWire> {
  if (at.database) {
    return { unlocked: await unlockExisting(data, at.keyFile ?? new Uint8Array(), ask, wasm) };
  }
  if (existing) throw { code: "invalidValue", message: "there is no database to change" };
  if (at.keyFile !== undefined) {
    try {
      return { unlocked: await unlockExisting(data, at.keyFile, ask, wasm) };
    } catch (error) {
      // A failure of the app's own functions (a cancelled prompt, a key store that throws) ends
      // the open, so the key file other tabs may have checked against stays, and so does a
      // damaged key file. Otherwise none of the ways opens it, or a key store has no key for
      // it: the open keeps it aside under a new name and makes a new one.
      if (appFailures.has(error as object) || !replaceable(error)) throw error;
    }
  }
  return waysForNew(data, ask, wasm);
}

/** Whether a key file that failed with `error` is one the open keeps aside and replaces. */
function replaceable(error: unknown): boolean {
  const code = (error as { code?: unknown } | null)?.code;
  return code === "wrongKey" || code === "keyUnavailable";
}

/** Errors that the app's own functions gave (`ask` failed), not the key file. */
const appFailures = new WeakSet<object>();

/** The encryption build's functions used here. */
export interface UnlockWasm {
  keyFileChallenges?(keyFile: Uint8Array, identifier: Uint8Array): Uint8Array[];
  keyFileHasKeySlot?(keyFile: Uint8Array, identifier: Uint8Array): boolean;
  unlockKeyFile?(keyFile: Uint8Array, encryption: EncryptionWire): number;
  newFileChallenge?(): Asked;
}

/**
 * Unlocks the key file `keyFile` of an existing database with the first of `data`'s ways that
 * opens it, asking the app's functions only for the ways reached. Gives the number to open with.
 *
 * @throws a key store's failure (`storage`, or the CairnDB error it throws) at once; else the
 *   error of the first damage found (`storage`, `formatTooNew`, `unsupportedSuite`), else the
 *   first `keyUnavailable` (a key store with no key, a cancelled prompt), else `wrongKey`; as
 *   the open would.
 */
export async function unlockExisting(
  data: EncryptionData,
  keyFile: Uint8Array,
  ask: Ask,
  wasm: UnlockWasm,
): Promise<number> {
  const { keyFileChallenges, keyFileHasKeySlot, unlockKeyFile } = wasm;
  if (!keyFileChallenges || !keyFileHasKeySlot || !unlockKeyFile) throw noEncryptionBuild();
  if (keyFile.length === 0) {
    // A database with no key file: refused before any way asks the app, as the open refuses it.
    throw {
      code: "invalidValue",
      message:
        "the database file has no key file beside it, and was left as it is: it is not encrypted, or it is an encrypted database whose key file is lost, which cannot be opened",
    };
  }
  let damage: ErrorData | undefined;
  let unavailable: ErrorData | undefined;
  const attempt = (way: WireWay): number | undefined => {
    try {
      return unlockKeyFile(keyFile, { ways: [way] });
    } catch (error) {
      const found = toErrorData(error);
      if (found.code === "keyUnavailable") unavailable ??= found;
      else if (found.code !== "wrongKey") damage ??= found;
      return undefined;
    }
  };
  for (const [index, way] of data.ways.entries()) {
    let opened: number | undefined;
    if (way.kind === "challenge") {
      let challenges: Uint8Array[];
      try {
        challenges = keyFileChallenges(keyFile, way.identifier);
      } catch (error) {
        damage ??= toErrorData(error);
        continue;
      }
      for (const challenge of challenges) {
        let answer: Uint8Array | undefined;
        try {
          answer = await ask({ way: index, challenge });
        } catch (error) {
          const failed = toErrorData(error);
          appFailures.add(failed);
          unavailable ??= failed;
          break;
        }
        if (!answer) break;
        opened = attempt({
          kind: "challenge",
          identifier: way.identifier,
          answers: [{ challenge, answer }],
        });
        if (opened !== undefined) break;
      }
    } else if (way.kind === "keyStore") {
      let hasSlot: boolean;
      try {
        hasSlot = keyFileHasKeySlot(keyFile, way.identifier);
      } catch (error) {
        damage ??= toErrorData(error);
        continue;
      }
      // The store is asked only for a key the key file has a place for; its failure ends the
      // open, as in the Rust crate.
      if (!hasSlot) continue;
      let key: Uint8Array | undefined;
      try {
        key = await ask({ way: index, keyStore: "get" });
      } catch (error) {
        if (typeof error === "object" && error !== null) appFailures.add(error);
        throw error;
      }
      if (!key) {
        unavailable ??= {
          code: "keyUnavailable",
          message: "the key store has no key for this database",
        };
        continue;
      }
      opened = attempt({ kind: "key", identifier: way.identifier, key });
    } else {
      opened = attempt(way);
    }
    if (opened !== undefined) return opened;
  }
  throw (
    damage ??
    unavailable ?? {
      code: "wrongKey",
      message: "none of the keys or secrets given opens the database's key file",
    }
  );
}

/**
 * The ways of `data` for a database not made yet: each becomes a slot of its key file, so a
 * challenge way answers the new slot's challenge, and a key store way gets its key, or makes
 * one and keeps it there.
 *
 * @throws `keyUnavailable` if a challenge is not answered, or the key store's failure
 *   (`storage`): the database cannot be made without them.
 */
export async function waysForNew(
  data: EncryptionData,
  ask: Ask,
  wasm: UnlockWasm,
): Promise<EncryptionWire> {
  const ways: WireWay[] = [];
  let newFile: Asked["newFile"];
  for (const [index, way] of data.ways.entries()) {
    if (way.kind === "challenge") {
      if (!wasm.newFileChallenge) throw noEncryptionBuild();
      if (newFile) {
        throw {
          code: "invalidValue",
          message: "a new database takes one challenge way: give the others once it is made",
        };
      }
      const asked = wasm.newFileChallenge();
      const challenge = asked.challenges[0] as Uint8Array;
      const answer = await ask({ way: index, challenge });
      if (!answer) throw { code: "keyUnavailable", message: "the challenge was not answered" };
      newFile = asked.newFile;
      ways.push({
        kind: "challenge",
        identifier: way.identifier,
        answers: [{ challenge, answer }],
      });
    } else if (way.kind === "keyStore") {
      const key = await ask({ way: index, keyStore: "create" });
      if (!key) throw { code: "keyUnavailable", message: "the key store gave no key" };
      ways.push({ kind: "key", identifier: way.identifier, key });
    } else {
      ways.push(way);
    }
  }
  return { ways, newFile, passphraseCost: data.passphraseCost };
}

function noEncryptionBuild(): ErrorData {
  return { code: "invalidValue", message: "this wasm build has no encryption at rest" };
}
