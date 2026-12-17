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
  encryptionParts,
  type KeyStore,
  type WayData,
  type WayFunction,
} from "./encryption-data.ts";
import { InvalidValueError, typed } from "./errors.ts";
import { checkLogOptions, type LogOptions } from "./log.ts";
import { address, type LocationOptions, placeOptions } from "./open.ts";
import type { Connector, DeleteOptions } from "./protocol.ts";

export type { AnswerFunction, Encryption, KeyStore } from "./encryption-data.ts";

/**
 * The ways to unlock an encrypted database, and the cost of a new passphrase slot. Opening tries
 * the ways in the order the object lists them (`key`, `fileKey`, `passphrase`, `challenge` and
 * `keyStore`, as written); a challenge or a key store is asked only when its turn comes.
 */
export interface EncryptionOptions {
  /**
   * A 32-byte key the app keeps, for example one from its server after a login (the `appKey`
   * way). It is not the key the database is encrypted with: it unlocks that key.
   */
  key?: Uint8Array;
  /** A name for `key`, stored in the clear so the app can tell its keys apart. Default `""`. */
  keyId?: string;
  /**
   * The 32-byte key the database is encrypted with, which the app keeps itself: it takes no
   * slot of the key file. A new database is made with it.
   */
  fileKey?: Uint8Array;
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
   * Where the app keeps a wrapping key for the database, such as your server: a
   * new database makes a random key and `put`s it there; opening `get`s it. Its functions run
   * in the app's own thread.
   */
  keyStore?: KeyStore;
  /**
   * The Argon2id cost of a new passphrase slot. Memory in KiB from 65,536 (64 MiB) to 1,048,576
   * (1 GiB), passes from 3 to 64, lanes from 1 to 16. Default `{ memory: 65536, passes: 3,
   * lanes: 1 }`. A higher cost makes guessing slower, and opening too.
   */
  passphraseCost?: { memory: number; passes: number; lanes: number };
  /**
   * The address of the encryption build's WebAssembly file (`wasm/encryption/cairndb_wasm_bg.wasm`
   * in the package's `dist` folder), for a bundler that moves it. Default: next to this module.
   * A relative address is read against the page's address; in Node, give a `file:` URL.
   */
  wasmUrl?: URL | string;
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
  /**
   * In a browser: whether `answer` is called while the tab is in the background. By default it
   * is not: a tab in the background waits until it is shown, so that no prompt comes from a tab
   * the person does not see. Give `true` for an `answer` that shows no prompt, such as one made
   * with a browser key your app cannot read. Default `false`.
   */
  answerWhenHidden?: boolean;
}

/** The encryption build, next to this module. */
const BUILD = {
  glue: new URL("./wasm/encryption/cairndb_wasm.js", import.meta.url).href,
  wasm: new URL("./wasm/encryption/cairndb_wasm_bg.wasm", import.meta.url).href,
};

/** The options that are ways to unlock, as `EncryptionOptions` names them. */
const WAYS = ["key", "fileKey", "passphrase", "challenge", "keyStore"] as const;

/**
 * Encryption at rest for a database: give the result to `createDatabase` as `encryption`. Each
 * way given, but `fileKey`, becomes a slot of the database's key file when the database is made;
 * opening tries them in the order the options list them. Every tab, and every later open, gives
 * the same ways.
 *
 * @throws {InvalidValueError} if no way is given, or one is malformed.
 */
export function encryption(options: EncryptionOptions): Encryption {
  if (typeof options !== "object" || options === null) {
    throw new InvalidValueError("invalidValue", "`encryption` takes an object of options");
  }
  const text = new TextEncoder();
  const bytesOf = (id: string | Uint8Array | undefined, what: string): Uint8Array => {
    if (id === undefined) return new Uint8Array();
    if (typeof id === "string") return text.encode(id);
    if (id instanceof Uint8Array) return id.slice();
    throw new InvalidValueError("invalidValue", `\`${what}\` must be a string or a Uint8Array`);
  };
  const ways: WayData[] = [];
  const functions = new Map<number, WayFunction>();
  for (const name of Object.keys(options)) {
    if (!(WAYS as readonly string[]).includes(name)) continue;
    const way = name as (typeof WAYS)[number];
    if (options[way] === undefined) continue;
    switch (way) {
      case "key":
      case "fileKey": {
        const key = options[way];
        if (!(key instanceof Uint8Array && key.length === 32)) {
          throw new InvalidValueError(
            "invalidValue",
            `\`${way}\` must be a Uint8Array of 32 bytes`,
          );
        }
        if (way === "fileKey") {
          ways.push({ kind: "fileKey", key: key.slice() });
          break;
        }
        const { keyId } = options;
        if (keyId !== undefined && typeof keyId !== "string") {
          throw new InvalidValueError("invalidValue", "`keyId` must be a string");
        }
        ways.push({ kind: "key", identifier: text.encode(keyId ?? ""), key: key.slice() });
        break;
      }
      case "passphrase": {
        const { passphrase } = options;
        if (typeof passphrase !== "string" || passphrase === "") {
          throw new InvalidValueError("invalidValue", "`passphrase` must be a string, not empty");
        }
        ways.push({ kind: "passphrase", passphrase });
        break;
      }
      case "challenge": {
        const { challenge } = options;
        if (typeof challenge?.answer !== "function") {
          throw new InvalidValueError("invalidValue", "`challenge.answer` must be a function");
        }
        functions.set(ways.length, {
          answer: challenge.answer,
          answerWhenHidden: challenge.answerWhenHidden === true,
        });
        ways.push({ kind: "challenge", identifier: bytesOf(challenge.id, "challenge.id") });
        break;
      }
      case "keyStore": {
        const { keyStore } = options;
        if (typeof keyStore?.get !== "function" || typeof keyStore?.put !== "function") {
          throw new InvalidValueError(
            "invalidValue",
            "`keyStore` must have the functions `get` and `put`",
          );
        }
        const id = keyStore.id ?? "";
        functions.set(ways.length, { store: keyStore, id });
        ways.push({ kind: "keyStore", identifier: bytesOf(id, "keyStore.id") });
        break;
      }
    }
  }
  if (ways.length === 0) {
    throw new InvalidValueError(
      "invalidValue",
      "`encryption` needs a way to unlock the database: `key`, `passphrase`, `challenge`, `keyStore` or `fileKey`",
    );
  }
  const cost = options.passphraseCost;
  const wasm = address("wasmUrl", options.wasmUrl) ?? BUILD.wasm;
  return {
    [ENCRYPTION]: {
      data: {
        ways,
        passphraseCost: cost ? { ...cost } : undefined,
        build: { glue: BUILD.glue, wasm },
      },
      functions,
    },
  };
}

/**
 * Where a database is, as `deleteDatabase` takes it: its name, and in Node its `path`; in
 * browsers, with the `folder` and addresses `createDatabase` was given.
 */
export interface DatabaseLocation extends Omit<LocationOptions, "wasmUrl"> {
  /** The database name. In browsers it names the database's storage. */
  name: string;
  /** As in `createDatabase`. */
  storage?: "opfs" | "file";
  /** Node: the database file. */
  path?: string;
  /** A log callback, as `createDatabase` takes it: told what the copy logs. */
  log?: LogOptions;
}

/** The copies of `cairndb/encryption` for the platform `connector`. */
export function copies(connector: Connector, defaultStorage: "opfs" | "file") {
  const change = async (
    location: DatabaseLocation,
    kind: "encrypt" | "decrypt" | "changeKey",
    from: unknown,
    to: unknown,
  ): Promise<void> => {
    checkLogOptions(location.log);
    if ((location as LocationOptions).wasmUrl !== undefined) {
      throw new InvalidValueError(
        "invalidValue",
        "the copies run on the encryption build: give its address as `encryption({ wasmUrl })`, not in the location",
      );
    }
    const options: DeleteOptions = {
      name: location.name,
      storage: location.storage ?? defaultStorage,
      path: location.path,
      log: location.log,
      ...placeOptions(location),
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
