/**
 * Attachments as `createDatabase` takes them: what the `attachments` function of
 * `cairndb/attachments` makes. Apart from that module, so that an app that does not import it
 * never names the build that holds them.
 */

import type { EncryptionBuild } from "./encryption-data.ts";
import { InvalidValueError } from "./errors.ts";

export const ATTACHMENTS = Symbol.for("cairndb.attachments");

/** What {@link AttachmentsSupport} carries. */
export interface AttachmentsParts {
  /** The build that holds attachments: the encryption build's glue and wasm file. */
  build: EncryptionBuild;
  /** The smallest padded size of a file's encrypted content, in bytes. */
  paddingMinimum?: number | undefined;
}

/** Attachments for one database, made by the `attachments` function of `cairndb/attachments`. */
export interface AttachmentsSupport {
  readonly [ATTACHMENTS]: AttachmentsParts;
}

/**
 * The plain data of `value`, which must come from the `attachments` function.
 *
 * @throws {InvalidValueError} for anything else, naming the import.
 */
export function attachmentsParts(value: unknown): AttachmentsParts {
  const parts =
    typeof value === "object" && value !== null
      ? (value as Partial<AttachmentsSupport>)[ATTACHMENTS]
      : undefined;
  if (!parts) {
    throw new InvalidValueError(
      "invalidValue",
      '`attachments` is made by the `attachments` function: `import { attachments } from "cairndb/attachments"`, then give `attachments()`',
    );
  }
  return parts;
}
