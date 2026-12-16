/**
 * Encryption at rest as the platform code passes it around (`spec/encryption.md` sections 5 and
 * 11): what the `encryption` function of `cairndb/encryption` makes, how the package tells it
 * apart from a plain object, and the answering of a challenge slot's challenges.
 *
 * This module holds no address of the encryption build: only `cairndb/encryption` does, so an
 * app that never imports it never downloads that build.
 */

import { CairnDBError, InvalidValueError, KeyUnavailableError, StorageError } from "./errors.ts";

/**
 * One way to unlock, as the package passes it (sendable to a Worker). A challenge way and a key
 * store way are answered by the app's functions, which stay in the app's thread.
 */
export type WayData =
  | { kind: "key"; identifier: Uint8Array; key: Uint8Array }
  | { kind: "fileKey"; key: Uint8Array }
  | { kind: "passphrase"; passphrase: string }
  | { kind: "challenge"; identifier: Uint8Array }
  | { kind: "keyStore"; identifier: Uint8Array };

/** One way as the wasm build reads it (`crates/cairndb-wasm/src/encryption.rs`). */
export type WireWay =
  | { kind: "key"; identifier: Uint8Array; key: Uint8Array }
  | { kind: "fileKey"; key: Uint8Array }
  | { kind: "passphrase"; passphrase: string }
  | { kind: "challenge"; identifier: Uint8Array; answers: Answered[] };

/** The options of encryption, as the wasm build reads them. */
export interface EncryptionWire {
  /** The ways to try, in the app's order. */
  ways?: WireWay[] | undefined;
  /** What `unlockKeyFile` gave: the key file unlocked ahead of the open. */
  unlocked?: number | undefined;
  newFile?: NewFile | undefined;
  passphraseCost?: PassphraseCost | undefined;
}

/** The Argon2id cost of a new passphrase slot (memory in KiB). */
export interface PassphraseCost {
  memory: number;
  passes: number;
  lanes: number;
}

/** One challenge and the key's answer to it. */
export interface Answered {
  challenge: Uint8Array;
  answer: Uint8Array;
}

/** The file id and slot id of a database not made yet, for its challenge slot. */
export interface NewFile {
  fileId: Uint8Array;
  slotId: Uint8Array;
}

/** A new key file's challenge, and the file it is for. */
export interface Asked {
  challenges: Uint8Array[];
  newFile?: NewFile | undefined;
}

/** The function that answers a challenge slot's challenges: the app's, in the app's thread. */
export type AnswerFunction = (challenge: Uint8Array) => Uint8Array | Promise<Uint8Array>;

/**
 * Where the app keeps a database's wrapping key, such as the app's server: as Rust's
 * `KeyStore`. `get` gives the key kept under `id`, or `undefined` if there is none; `put` keeps
 * a new one, for a new database.
 */
export interface KeyStore {
  /** The name the key is kept under; stored in the clear in the key file. Default empty. */
  id?: string | Uint8Array;
  get(id: string | Uint8Array): Uint8Array | undefined | Promise<Uint8Array | undefined>;
  put(id: string | Uint8Array, key: Uint8Array): void | Promise<void>;
}

/** The address of the encryption build: its glue and its wasm file. */
export interface EncryptionBuild {
  glue: string;
  wasm: string;
}

/**
 * Encryption as the package passes it: the ways in plain data, in the app's order (sendable to a
 * Worker), and the encryption build. The app's functions stay apart, in the app's thread.
 */
export interface EncryptionData {
  ways: WayData[];
  passphraseCost?: PassphraseCost | undefined;
  build: EncryptionBuild;
}

/**
 * What the code that unlocks asks the app's functions, for the way at index `way`: the answer
 * to a challenge, or the key store's key (`get`), made and kept when there is none (`create`,
 * for a new database).
 */
export type WayRequest =
  | { way: number; challenge: Uint8Array }
  | { way: number; keyStore: "get" | "create" };

/** The app's function of a way that needs one. */
export type WayFunction =
  | { answer: AnswerFunction; answerWhenHidden: boolean }
  | { store: KeyStore; id: string | Uint8Array };

/** What the `encryption` function makes: plain data, and the app's functions by way index. */
export interface EncryptionParts {
  data: EncryptionData;
  functions: Map<number, WayFunction>;
}

/** The property under which an {@link Encryption} holds its parts. */
export const ENCRYPTION = Symbol.for("cairndb.encryption");

/**
 * Encryption at rest for one database, made by the `encryption` function of
 * `cairndb/encryption`. Give it to `createDatabase` as `encryption`.
 */
export interface Encryption {
  /** @internal */
  readonly [ENCRYPTION]: EncryptionParts;
}

/**
 * The parts of `value`, which must come from the `encryption` function.
 *
 * @throws {InvalidValueError} for anything else, naming the import.
 */
export function encryptionParts(value: unknown, what = "encryption"): EncryptionParts {
  const parts =
    typeof value === "object" && value !== null
      ? (value as Partial<Encryption>)[ENCRYPTION]
      : undefined;
  if (!parts) {
    throw new InvalidValueError(
      "invalidValue",
      `\`${what}\` is made by the \`encryption\` function: \`import { encryption } from "cairndb/encryption"\`, then give \`encryption({ passphrase })\` or another way to unlock. The import loads the build of CairnDB that encrypts; apps that do not import it never download it`,
    );
  }
  return parts;
}

/**
 * Answers `request` with the app's functions in `parts`: a challenge's 32-byte answer, or the
 * key store's key (`undefined` when it has none and `request` only gets one).
 *
 * @throws {KeyUnavailableError} if a challenge's `answer` fails (the person cancelled) or a
 *   function gives no proper answer; {@link StorageError} if the key store's `get` or `put`
 *   fails, as the Rust crate's key store does. A {@link CairnDBError} the app's function throws
 *   (for example a `KeyUnavailableError` for a cancelled prompt) is passed on.
 */
export async function answerWay(
  parts: EncryptionParts,
  request: WayRequest,
): Promise<Uint8Array | undefined> {
  const given = parts.functions.get(request.way);
  if (given === undefined) {
    throw new InvalidValueError("invalidValue", "no function answers this way");
  }
  if ("challenge" in request) {
    if (!("answer" in given)) throw new InvalidValueError("invalidValue", "not a challenge way");
    return checked(
      await called(() => given.answer(request.challenge), unavailable),
      "the challenge's answer",
    );
  }
  if (!("store" in given)) throw new InvalidValueError("invalidValue", "not a key store way");
  const { store, id } = given;
  const kept = await called(() => store.get(id), storeFailed);
  if (kept !== undefined && kept !== null) return checked(kept, "the key store's key");
  if (request.keyStore === "get") return undefined;
  const key = crypto.getRandomValues(new Uint8Array(32));
  await called(() => store.put(id, key.slice()), storeFailed);
  return key;
}

/** Calls one of the app's functions; a failure that is not a CairnDB error becomes `failed`. */
async function called<T>(
  call: () => T | Promise<T>,
  failed: (message: string) => CairnDBError,
): Promise<T> {
  try {
    return await call();
  } catch (error) {
    if (error instanceof CairnDBError) throw error;
    throw failed((error as Error)?.message ?? String(error));
  }
}

function unavailable(message: string): CairnDBError {
  return new KeyUnavailableError("keyUnavailable", `the key was not given: ${message}`);
}

function storeFailed(message: string): CairnDBError {
  return new StorageError("storage", `the key store failed: ${message}`);
}

/** `given`, which must be 32 bytes. */
function checked(given: unknown, what: string): Uint8Array {
  if (!(given instanceof Uint8Array) || given.length !== 32) {
    throw new KeyUnavailableError("keyUnavailable", `${what} must be a Uint8Array of 32 bytes`);
  }
  return given;
}
