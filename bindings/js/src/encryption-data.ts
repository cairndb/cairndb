/**
 * Encryption at rest as the platform code passes it around (`spec/encryption.md` sections 5 and
 * 11): what the `encryption` function of `cairndb/encryption` makes, how the package tells it
 * apart from a plain object, and the answering of a challenge slot's challenges.
 *
 * This module holds no address of the encryption build: only `cairndb/encryption` does, so an
 * app that never imports it never downloads that build.
 */

import { CairnDBError, InvalidValueError, KeyUnavailableError } from "./errors.ts";

/** The options of encryption, as the wasm build reads them (`crates/cairndb-wasm`). */
export interface EncryptionWire {
  key?: { identifier: Uint8Array; key: Uint8Array } | undefined;
  passphrase?: string | undefined;
  challenge?: { identifier: Uint8Array; answers: Answered[] } | undefined;
  newFile?: NewFile | undefined;
  passphraseCost?: { memory: number; passes: number; lanes: number } | undefined;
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

/** The challenges to answer before a database opens or a copy is made. */
export interface Asked {
  challenges: Uint8Array[];
  newFile?: NewFile | undefined;
}

/** The function that answers a challenge slot's challenges: the app's, in the app's thread. */
export type AnswerFunction = (challenge: Uint8Array) => Uint8Array | Promise<Uint8Array>;

/** The address of the encryption build: its glue and its wasm file. */
export interface EncryptionBuild {
  glue: string;
  wasm: string;
}

/**
 * Encryption as the package passes it: the options in plain data (sendable to a Worker), the
 * challenge's identifier, and the encryption build. The answer function stays apart, in the
 * app's thread.
 */
export interface EncryptionData {
  wire: EncryptionWire;
  /** The challenge slot's identifier, when the app gives a challenge key. */
  challengeId?: Uint8Array | undefined;
  build: EncryptionBuild;
}

/** What the `encryption` function makes: plain data, and the answer function. */
export interface EncryptionParts {
  data: EncryptionData;
  answer?: AnswerFunction | undefined;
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
 * The options to open with: `parts`' plain options with the answers to `asked`, which the
 * answer function gives in turn.
 *
 * For a database that exists, an answer function that fails leaves the challenge out when a
 * key or passphrase is given too, so that those are tried, as the key file's other ways are
 * (`spec/encryption.md` section 5.2).
 *
 * @throws {KeyUnavailableError} if the answer function fails or gives no answer (the person
 *   cancelled, or the key is not there) and there is no other way to try; a
 *   {@link CairnDBError} it throws is passed on likewise.
 */
export async function answerChallenges(
  parts: EncryptionParts,
  asked: Asked,
): Promise<EncryptionWire> {
  const { data, answer } = parts;
  if (!answer || data.challengeId === undefined) return data.wire;
  const answers: Answered[] = [];
  const otherWays =
    asked.newFile === undefined &&
    (data.wire.key !== undefined || data.wire.passphrase !== undefined);
  try {
    for (const challenge of asked.challenges) {
      answers.push({ challenge, answer: await answerOne(answer, challenge) });
    }
  } catch (error) {
    if (otherWays) return data.wire;
    throw error;
  }
  return {
    ...data.wire,
    challenge: { identifier: data.challengeId, answers },
    newFile: asked.newFile,
  };
}

/** One challenge's answer, checked. */
async function answerOne(answer: AnswerFunction, challenge: Uint8Array): Promise<Uint8Array> {
  let given: unknown;
  try {
    given = await answer(challenge);
  } catch (error) {
    if (error instanceof CairnDBError) throw error;
    throw new KeyUnavailableError(
      "keyUnavailable",
      `the challenge was not answered: ${(error as Error)?.message ?? String(error)}`,
    );
  }
  if (!(given instanceof Uint8Array) || given.length !== 32) {
    throw new KeyUnavailableError(
      "keyUnavailable",
      "the challenge's answer must be a Uint8Array of 32 bytes",
    );
  }
  return given;
}
