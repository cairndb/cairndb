/**
 * Attachments (`spec/data-model.md` section 4.1): files kept with a record. The types the app
 * sees, and how a write names what it puts. Storing content is in `attachment-put.ts`, reading
 * it in `attachment-read.ts`.
 */

import { InvalidValueError } from "./errors.ts";
import { internal } from "./internals.ts";
import type { WriteId } from "./protocol.ts";

/** The content of an attachment to put: a file, bytes, or a stream of bytes. */
export type AttachmentContent =
  | Blob
  | ArrayBuffer
  | ArrayBufferView
  | ReadableStream<Uint8Array>
  | AsyncIterable<Uint8Array>;

/** What a record keeps about an attachment. */
export interface AttachmentInfo {
  /** Its id, unique in the record. Another device may have written it. */
  id: string;
  /** Its media type, such as `image/jpeg`, as it was given; CairnDB does not check it. */
  type: string;
  /** The content's length in bytes. */
  size: number;
  /** The SHA-256 of the content, 64 hex digits. */
  hash: string;
}

/** An attachment a record shows, and where its content is. */
export interface Attachment extends AttachmentInfo {
  /**
   * - `local`: on this device;
   * - `uploading`: on this device, and not on the relay yet;
   * - `remote`: not on this device; a read downloads it;
   * - `unavailable`: it cannot be read, as `reason` says.
   */
  state: "local" | "uploading" | "remote" | "unavailable";
  /**
   * Why the content is `unavailable`: `notFound` (the relay does not have it, or not yet),
   * `noStore` (it is on another device, and content does not sync) or `tampered` (it does not
   * match the attachment).
   */
  reason?: "notFound" | "noStore" | "tampered";
}

/** One version of an attachment in conflict. */
export interface AttachmentVersion {
  /** The attachment; `undefined` if this version removed it. */
  value: AttachmentInfo | undefined;
  author: string | undefined;
  /** The device that wrote it, 32 hex digits. */
  device: string;
  /** When, in milliseconds since 1970. */
  time: number;
  write: WriteId;
}

/** An attachment's open conflict. */
export interface AttachmentConflict {
  /** The attachment before the competing changes; `undefined` if there was none. */
  base: AttachmentInfo | undefined;
  /** The competing versions, in write order, latest last. */
  versions: AttachmentVersion[];
  /** What the record shows meanwhile: the latest version's, `undefined` if it removed it. */
  provisional: AttachmentInfo | undefined;
}

/** How content is put or prepared. */
export interface PutAttachmentOptions {
  /** The media type. Default: a `Blob`'s own type, else `application/octet-stream`. */
  type?: string;
  /** The content's length in bytes: needed for a stream, whose length is not known before. */
  size?: number;
  /** Stops the call: it fails with the signal's reason, and nothing is put. */
  signal?: AbortSignal;
}

/** How content is read. */
export interface ReadAttachmentOptions {
  /** `"stream"` (the default) for a `ReadableStream`, or `"blob"` for a `Blob` of all of it. */
  as?: "stream" | "blob";
  /** Stops the wait for a download, and the read: it fails with the signal's reason. */
  signal?: AbortSignal;
}

/** The metadata of content the engine holds prepared. */
export type PreparedInfo = Omit<AttachmentInfo, "id">;

/**
 * Content stored on this device, ready to be put on a record of the collection it was prepared
 * for, by one write. Content never put is removed by `discardAttachment`, or once the database
 * is opened again.
 */
export class PreparedAttachment {
  /** The collection it was prepared for. */
  readonly collection: string;
  readonly type: string;
  readonly size: number;
  /** The SHA-256 of the content, 64 hex digits. */
  readonly hash: string;
  readonly #handle: string;

  /** @internal The attachment the engine holds under `handle`. */
  static [internal](collection: string, handle: string, info: PreparedInfo): PreparedAttachment {
    return new PreparedAttachment(collection, handle, info);
  }

  private constructor(collection: string, handle: string, info: PreparedInfo) {
    this.collection = collection;
    this.type = info.type;
    this.size = info.size;
    this.hash = info.hash;
    this.#handle = handle;
  }

  /** @internal What the engine knows it by. */
  get [internal](): string {
    return this.#handle;
  }
}

/** The handle of `prepared` for a write, or `invalidValue` for anything else. */
export function handleOf(prepared: unknown): string {
  if (prepared instanceof PreparedAttachment) return prepared[internal];
  throw new InvalidValueError(
    "invalidValue",
    "a write puts an attachment made by `prepareAttachment`: content is stored before the write that puts it",
  );
}

/** The handles of an insert's attachments, by attachment id. */
export function handlesOf(
  attachments: Readonly<Record<string, PreparedAttachment>> | undefined,
): Record<string, string> | undefined {
  if (attachments === undefined) return undefined;
  // Defined, not assigned, so that every id is only an id, `__proto__` too.
  return Object.fromEntries(
    Object.entries(attachments).map(([id, prepared]) => [id, handleOf(prepared)]),
  );
}

/** What a resolve chooses, as the write carries it. */
export function choiceOf(choice: AttachmentVersion | PreparedAttachment | null): {
  attachment?: string;
  write?: WriteId;
} {
  if (choice === null) return {};
  if (choice instanceof PreparedAttachment) return { attachment: choice[internal] };
  const write = (choice as Partial<AttachmentVersion> | undefined)?.write;
  if (typeof write === "object" && write !== null) {
    return { write: { device: write.device, number: write.number } };
  }
  throw new InvalidValueError(
    "invalidValue",
    "an attachment's conflict resolves with one of its versions, a prepared attachment, or `null` to remove it",
  );
}

/** The bytes of content sent to the engine, and asked of it, at a time: 256 KiB. */
export const PIECE = 256 * 1024;

/** The start of every handle this module makes: no two threads or tabs share one. */
let prefix: string | undefined;
let nextHandle = 1;

/** A new name for something the engine keeps between requests. */
export function newHandle(): string {
  prefix ??= Array.from(crypto.getRandomValues(new Uint8Array(16)), (b) =>
    b.toString(16).padStart(2, "0"),
  ).join("");
  return `${prefix}:${nextHandle++}`;
}
