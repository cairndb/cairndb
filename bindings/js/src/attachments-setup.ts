/**
 * `cairndb/attachments`: the `attachments` function, whose result `createDatabase` takes as
 * `attachments`. Its import loads the build of CairnDB that encrypts files (the encryption
 * build); apps that do not import it never download it.
 */

import { ATTACHMENTS, type AttachmentsSupport } from "./attachments-data.ts";
import { InvalidValueError } from "./errors.ts";
import { address } from "./open.ts";

export type {
  Attachment,
  AttachmentConflict,
  AttachmentContent,
  AttachmentInfo,
  AttachmentVersion,
  PreparedAttachment,
  PutAttachmentOptions,
  ReadAttachmentOptions,
} from "./attachments.ts";
export type { AttachmentsSupport } from "./attachments-data.ts";

/** The build that holds attachments, next to this module. */
const BUILD = {
  glue: new URL("./wasm/encryption/cairndb_wasm.js", import.meta.url).href,
  wasm: new URL("./wasm/encryption/cairndb_wasm_bg.wasm", import.meta.url).href,
};

/** What {@link attachments} takes. */
export interface AttachmentsOptions {
  /**
   * The smallest size, in bytes, an encrypted file is padded to: a power of two from 4,096 to
   * 1,048,576. Default 4,096. A larger one hides more about the sizes of small files, and
   * takes that much space for each. In a database that syncs, the larger of this and the sync
   * option `paddingMinimum` is used.
   */
  paddingMinimum?: number;
  /**
   * The address of the build's wasm file, if the app serves it elsewhere. With `encryption` or
   * `sync` too, which load the same file, give it to `encryption`, or else to `sync`: theirs is
   * used.
   */
  wasmUrl?: URL | string;
}

/**
 * Attachments for a database, to give `createDatabase` as `attachments`:
 *
 * ```ts
 * import { attachments } from "cairndb/attachments";
 * const db = await createDatabase({ name: "shop", collections, attachments: attachments() });
 * ```
 *
 * A collection then turns them on in its schema (`attachments: true`), and
 * `collection.putAttachment` and `collection.readAttachment` write and read them.
 */
export function attachments(options: AttachmentsOptions = {}): AttachmentsSupport {
  const { paddingMinimum } = options;
  if (
    paddingMinimum !== undefined &&
    !(
      Number.isSafeInteger(paddingMinimum) &&
      paddingMinimum >= 4096 &&
      paddingMinimum <= 1 << 20 &&
      (paddingMinimum & (paddingMinimum - 1)) === 0
    )
  ) {
    throw new InvalidValueError(
      "invalidValue",
      `\`paddingMinimum\` must be a power of two from 4096 to 1048576; got ${String(paddingMinimum)}`,
    );
  }
  return {
    [ATTACHMENTS]: {
      build: { glue: BUILD.glue, wasm: address("wasmUrl", options.wasmUrl) ?? BUILD.wasm },
      paddingMinimum,
    },
  };
}
