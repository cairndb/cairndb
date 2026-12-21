/**
 * Storing an attachment's content: read once from what the app gives and sent to the engine a
 * piece at a time, each once the one before is stored, so no more than a piece is in memory.
 */

import {
  type AttachmentContent,
  newHandle,
  PIECE,
  PreparedAttachment,
  type PreparedInfo,
  type PutAttachmentOptions,
} from "./attachments.ts";
import { InvalidValueError, NotSupportedError } from "./errors.ts";
import { type DatabaseInternals, internal } from "./internals.ts";
import { pieces } from "./pieces.ts";

/** Stores content on the device and gives the attachment to put. */
export async function prepareAttachment(
  database: DatabaseInternals,
  collection: string,
  content: AttachmentContent,
  options: PutAttachmentOptions = {},
): Promise<PreparedAttachment> {
  const { signal } = options;
  const source = sourceOf(content, options);
  const handle = newHandle();
  try {
    signal?.throwIfAborted();
    await database.request({
      op: "attachmentBegin",
      handle,
      collection,
      type: source.type,
      size: source.size,
      paddingMinimum: database.paddingMinimum,
    });
    for await (const chunk of pieces(source.chunks(signal), PIECE)) {
      signal?.throwIfAborted();
      await database.request({ op: "attachmentChunk", handle, chunk });
    }
    signal?.throwIfAborted();
    const info = await database.request({ op: "attachmentFinish", handle });
    return PreparedAttachment[internal](collection, handle, info as PreparedInfo);
  } catch (error) {
    letGo(source, error);
    if (!(error instanceof NotSupportedError)) await discard(database, handle);
    throw error;
  }
}

/** Lets go of the app's stream. One that fails at it does not hide what went wrong before. */
function letGo(source: Pick<Source, "cancel">, reason: unknown): void {
  try {
    source.cancel?.(reason);
  } catch {
    // The app's stream is the app's to close then.
  }
}

/** Removes what `handle` names. A failure leaves content that the next open removes. */
async function discard(database: DatabaseInternals, handle: string): Promise<void> {
  await database.request({ op: "attachmentDiscard", handle }).catch(() => {});
}

/**
 * Runs `put` with the attachment to put: `content` itself if it is prepared, else prepared now,
 * and removed again if `put` fails.
 */
export async function withPrepared<T>(
  database: DatabaseInternals,
  collection: string,
  content: AttachmentContent | PreparedAttachment,
  options: PutAttachmentOptions | undefined,
  put: (handle: string) => Promise<T>,
): Promise<T> {
  if (content instanceof PreparedAttachment) {
    if (options?.type !== undefined || options?.size !== undefined) {
      throw new InvalidValueError(
        "invalidValue",
        "a prepared attachment has its `type` and `size` already: give them to `prepareAttachment`",
      );
    }
    options?.signal?.throwIfAborted();
    return put(content[internal]);
  }
  const handle = (await prepareAttachment(database, collection, content, options))[internal];
  try {
    return await put(handle);
  } catch (error) {
    await discard(database, handle);
    throw error;
  }
}

/** Content to read once: its type, its size, its bytes, and how to stop a stream early. */
interface Source {
  type: string;
  size: number;
  chunks(signal: AbortSignal | undefined): AsyncIterable<Uint8Array>;
  cancel?(reason: unknown): void;
}

function sourceOf(content: AttachmentContent, options: PutAttachmentOptions): Source {
  const type = options.type ?? "application/octet-stream";
  const known = (size: number): number => {
    if (options.size !== undefined && options.size !== size) {
      throw new InvalidValueError(
        "invalidValue",
        `\`size\` is ${String(options.size)}, but the content has ${size} bytes: leave it out`,
      );
    }
    return size;
  };
  if (typeof Blob !== "undefined" && content instanceof Blob) {
    return {
      type: options.type ?? (content.type || type),
      size: known(content.size),
      async *chunks() {
        for (let at = 0; at < content.size; at += PIECE) {
          yield new Uint8Array(await content.slice(at, at + PIECE).arrayBuffer());
        }
      },
    };
  }
  if (content instanceof ArrayBuffer || ArrayBuffer.isView(content)) {
    const bytes =
      content instanceof ArrayBuffer
        ? new Uint8Array(content)
        : new Uint8Array(content.buffer, content.byteOffset, content.byteLength);
    return {
      type,
      size: known(bytes.length),
      async *chunks() {
        yield bytes;
      },
    };
  }
  const isStream = typeof ReadableStream !== "undefined" && content instanceof ReadableStream;
  if (!isStream && !(typeof content === "object" && content && Symbol.asyncIterator in content)) {
    throw new InvalidValueError(
      "invalidValue",
      "an attachment's content is a Blob, a Uint8Array, an ArrayBuffer, a ReadableStream or an async iterable of Uint8Array",
    );
  }
  const { size } = options;
  const cancel = canceller(content as ReadableStream<unknown> | AsyncIterable<unknown>);
  if (typeof size !== "number" || !Number.isSafeInteger(size) || size < 0) {
    letGo({ cancel }, undefined);
    throw new InvalidValueError(
      "invalidValue",
      "give the `size` of a stream's content in bytes: it is checked before the content is read",
    );
  }
  if (!isStream) {
    return { type, size, chunks: () => onlyBytes(content as AsyncIterable<unknown>), cancel };
  }
  const reader = (content as ReadableStream<unknown>).getReader();
  return {
    type,
    size,
    chunks: (signal) => onlyBytes(readAll(reader, signal)),
    cancel: (reason) => {
      reader.cancel(reason).catch(() => {});
    },
  };
}

/** How to let go of a stream that is not read to its end: a file it reads must be closed. */
function canceller(
  content: ReadableStream<unknown> | AsyncIterable<unknown>,
): (reason: unknown) => void {
  return (reason) => {
    if (typeof ReadableStream !== "undefined" && content instanceof ReadableStream) {
      content.cancel(reason).catch(() => {});
      return;
    }
    // A Node stream, which an iteration that never began does not close; or an iterable.
    const { destroy } = content as { destroy?: unknown };
    if (typeof destroy === "function") destroy.call(content);
    else {
      const iterator = (content as AsyncIterable<unknown>)[Symbol.asyncIterator]();
      // `return` may give a plain value: an iterable need not be written with promises.
      Promise.resolve(iterator.return?.()).catch(() => {});
    }
  };
}

/** A stream's chunks; an abort ends a read that waits for the next one. */
async function* readAll(
  reader: ReadableStreamDefaultReader<unknown>,
  signal: AbortSignal | undefined,
): AsyncGenerator<unknown> {
  const stop = () => {
    reader.cancel(signal?.reason).catch(() => {});
  };
  signal?.addEventListener("abort", stop);
  try {
    for (;;) {
      const { done, value } = await reader.read();
      signal?.throwIfAborted();
      if (done) return;
      yield value;
    }
  } finally {
    signal?.removeEventListener("abort", stop);
  }
}

async function* onlyBytes(chunks: AsyncIterable<unknown>): AsyncGenerator<Uint8Array> {
  for await (const chunk of chunks) {
    if (!(chunk instanceof Uint8Array)) {
      throw new InvalidValueError("invalidValue", "an attachment's stream gives Uint8Array chunks");
    }
    yield chunk;
  }
}
