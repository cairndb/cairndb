/**
 * `cairndb/encryption`: encryption at rest (`spec/encryption.md` sections 5 and 11). Importing
 * it is what makes the package load its encryption build, a larger wasm file; an app that never
 * imports it never downloads that build.
 *
 * ```ts
 * import { createDatabase } from "cairndb";
 * import { encryption } from "cairndb/encryption";
 *
 * const db = await createDatabase({ name: "notes", encryption: encryption({ passphrase }) });
 * ```
 *
 * This module is the part every platform shares; `cairndb/encryption` adds the copies that turn
 * encryption on or off and change the key, for the platform.
 */

import {
  type AnswerFunction,
  ENCRYPTION,
  type Encryption,
  type EncryptionParts,
  encryptionParts,
} from "./encryption-data.ts";
import { InvalidValueError, typed } from "./errors.ts";
import type { Connector, DeleteOptions } from "./protocol.ts";

export type { AnswerFunction, Encryption } from "./encryption-data.ts";

/** The ways to unlock an encrypted database, and the cost of a new passphrase slot. */
export interface EncryptionOptions {
  /**
   * A 32-byte key the app keeps, for example one from its server after a login (the `appKey`
   * way). It is not the key the database is encrypted with: it unlocks that key.
   */
  key?: Uint8Array;
  /** A name for `key`, stored in the clear so the app can tell its keys apart. Default `""`. */
  keyId?: string;
  /**
   * A passphrase the person types. It is stretched with Argon2id at `passphraseCost`, which
   * takes about a second and 64 MiB of memory at the default cost.
   */
  passphrase?: string;
  /**
   * A key the app or the browser keeps and never hands out, such as a passkey's PRF: CairnDB
   * gives it a 32-byte challenge, and `answer` returns the key's 32-byte answer. It runs in the
   * app's own thread, where a passkey prompt can show.
   */
  challenge?: ChallengeKey;
  /**
   * The Argon2id cost of a new passphrase slot. Memory in KiB from 65,536 (64 MiB) to 1,048,576
   * (1 GiB), passes from 3 to 64, lanes from 1 to 16. Default `{ memory: 65536, passes: 3,
   * lanes: 1 }`. A higher cost makes guessing slower, and opening too.
   */
  passphraseCost?: { memory: number; passes: number; lanes: number };
}

/** A key that answers challenges (see {@link EncryptionOptions.challenge}). */
export interface ChallengeKey {
  /**
   * What the app uses to find the key again, such as a passkey's credential id; stored in the
   * clear. Default empty.
   */
  id?: string | Uint8Array;
  /** The key's 32-byte answer to `challenge`. Throw, or reject, if the person cancels. */
  answer: AnswerFunction;
}

/** The encryption build, next to this module. */
const BUILD = {
  glue: new URL("./wasm/encryption/cairndb_wasm.js", import.meta.url).href,
  wasm: new URL("./wasm/encryption/cairndb_wasm_bg.wasm", import.meta.url).href,
};

/**
 * Encryption at rest for a database: give the result to `createDatabase` as `encryption`. Each
 * way given becomes a slot of the database's key file when the database is made; opening tries
 * them in the order `key`, `challenge`, `passphrase`. Every tab, and every later open, gives the
 * same ways.
 *
 * @throws {InvalidValueError} if no way is given, or one is malformed.
 */
export function encryption(options: EncryptionOptions): Encryption {
  if (typeof options !== "object" || options === null) {
    throw new InvalidValueError("invalidValue", "`encryption` takes an object of options");
  }
  const text = new TextEncoder();
  const { key, keyId, passphrase, challenge, passphraseCost } = options;
  if (key === undefined && passphrase === undefined && challenge === undefined) {
    throw new InvalidValueError(
      "invalidValue",
      "`encryption` needs a way to unlock the database: `key`, `passphrase` or `challenge`",
    );
  }
  if (key !== undefined && !(key instanceof Uint8Array && key.length === 32)) {
    throw new InvalidValueError("invalidValue", "`key` must be a Uint8Array of 32 bytes");
  }
  if (keyId !== undefined && typeof keyId !== "string") {
    throw new InvalidValueError("invalidValue", "`keyId` must be a string");
  }
  if (passphrase !== undefined && (typeof passphrase !== "string" || passphrase === "")) {
    throw new InvalidValueError("invalidValue", "`passphrase` must be a string, not empty");
  }
  if (challenge !== undefined && typeof challenge?.answer !== "function") {
    throw new InvalidValueError("invalidValue", "`challenge.answer` must be a function");
  }
  const id = challenge?.id;
  if (id !== undefined && typeof id !== "string" && !(id instanceof Uint8Array)) {
    throw new InvalidValueError("invalidValue", "`challenge.id` must be a string or a Uint8Array");
  }
  const parts: EncryptionParts = {
    data: {
      wire: {
        key: key ? { identifier: text.encode(keyId ?? ""), key: key.slice() } : undefined,
        passphrase,
        passphraseCost: passphraseCost ? { ...passphraseCost } : undefined,
      },
      challengeId: challenge
        ? typeof id === "string"
          ? text.encode(id)
          : (id?.slice() ?? new Uint8Array())
        : undefined,
      build: BUILD,
    },
    answer: challenge?.answer,
  };
  return { [ENCRYPTION]: parts };
}

/** Where a database is, as `deleteDatabase` takes it: its name, and in Node its `path`. */
export interface DatabaseLocation {
  /** The database name. In browsers it names the database's storage. */
  name: string;
  /** As in `createDatabase`. */
  storage?: "opfs" | "file";
  /** Node: the database file. */
  path?: string;
}

/** The copies of `cairndb/encryption` for the platform `connector`. */
export function copies(connector: Connector, defaultStorage: "opfs" | "file") {
  const change = async (
    location: DatabaseLocation,
    kind: "encrypt" | "decrypt" | "changeKey",
    from: unknown,
    to: unknown,
  ): Promise<void> => {
    const options: DeleteOptions = {
      name: location.name,
      storage: location.storage ?? defaultStorage,
      path: location.path,
    };
    if (!connector.changeFiles) {
      throw new InvalidValueError("invalidValue", "this platform cannot change database files");
    }
    await connector
      .changeFiles({
        location: options,
        change: kind,
        from: from === undefined ? undefined : encryptionParts(from, "current"),
        to: to === undefined ? undefined : encryptionParts(to, "next"),
      })
      .catch(typed);
  };
  return {
    /**
     * Turns encryption on for a plain database that no tab or process has open: it is copied
     * into an encrypted file, and the files are swapped. A stop at any point leaves the database
     * plain or encrypted, never lost. Open it afterwards with the same `encryption`.
     *
     * @throws {DatabaseLockedError} if the database is open.
     */
    encryptDatabase(location: DatabaseLocation, encryption: Encryption): Promise<void> {
      return change(location, "encrypt", undefined, encryption);
    },
    /**
     * Turns encryption off for an encrypted database that is not open, unlocked by
     * `encryption`: it is copied into a plain file and the key file is removed.
     *
     * @throws {WrongKeyError} if `encryption` does not unlock it.
     */
    decryptDatabase(location: DatabaseLocation, encryption: Encryption): Promise<void> {
      return change(location, "decrypt", encryption, undefined);
    },
    /**
     * Gives an encrypted database that is not open a new key: it is copied into a file
     * encrypted with a new key, whose key file has the ways of `next`. Someone who kept an old
     * copy of the files and an old secret cannot open the new file.
     *
     * @throws {WrongKeyError} if `current` does not unlock it.
     */
    changeEncryptionKey(
      location: DatabaseLocation,
      current: Encryption,
      next: Encryption,
    ): Promise<void> {
      return change(location, "changeKey", current, next);
    },
  };
}
