/**
 * Export and import (`spec/data-model.md` section 12): the streams of exports under way, and an
 * import's input read into chunks.
 */

import { InvalidValueError } from "./errors.ts";

/** What an export or import goes through: text, bytes, or a stream of either. */
export type ImportInput =
  | string
  | Uint8Array
  | Blob
  | ReadableStream<Uint8Array | string>
  | AsyncIterable<Uint8Array | string>;

/** Options of {@link Database.export}. */
export interface ExportOptions {
  /** The collections to export; every collection when left out. */
  collections?: readonly string[];
  /**
   * Adds each record's open conflicts to its line: every field in conflict with its base and its
   * versions' values, and whether the record has a delete conflict. Default `false`. The format
   * stays the same, and an import ignores them.
   */
  conflicts?: boolean;
}

/** What an import stored. */
export interface ImportReport {
  /** How many records it inserted. */
  records: number;
}

/** @internal The exports of one database under way, each a stream the engine's chunks fill. */
export class ExportStreams {
  /** Exports under way, by stream number. */
  readonly #exports = new Map<number, ReadableStreamDefaultController<Uint8Array>>();
  #nextStream = 1;

  /**
   * Starts an export: `run` asks the engine for stream number `stream` and settles when the
   * export has ended. Returns the stream the app reads.
   */
  start(run: (stream: number) => Promise<unknown>): ReadableStream<Uint8Array> {
    const stream = this.#nextStream++;
    let controller: ReadableStreamDefaultController<Uint8Array> | undefined;
    const readable = new ReadableStream<Uint8Array>({
      start: (c) => {
        controller = c;
      },
    });
    const c = controller as ReadableStreamDefaultController<Uint8Array>;
    this.#exports.set(stream, c);
    run(stream).then(
      () => {
        this.#exports.delete(stream);
        c.close();
      },
      (error: unknown) => {
        this.#exports.delete(stream);
        c.error(error);
      },
    );
    return readable;
  }

  /** Adds a chunk the engine sent to its stream. */
  chunk(stream: number, chunk: Uint8Array): void {
    this.#exports.get(stream)?.enqueue(chunk);
  }

  /** Fails every export under way with `error`. */
  failAll(error: unknown): void {
    for (const controller of this.#exports.values()) controller.error(error);
    this.#exports.clear();
  }
}

/** An import's input as a list of UTF-8 chunks, in order. */
export async function readChunks(input: ImportInput): Promise<Uint8Array[]> {
  const encoder = new TextEncoder();
  const chunks: Uint8Array[] = [];
  const take = (chunk: unknown) => {
    if (typeof chunk === "string") chunks.push(encoder.encode(chunk));
    else if (chunk instanceof Uint8Array) chunks.push(own(chunk));
    else {
      throw new InvalidValueError(
        "invalidValue",
        "an import reads text: strings or Uint8Array chunks",
      );
    }
  };
  if (typeof input === "string" || input instanceof Uint8Array) {
    take(input);
  } else if (typeof Blob !== "undefined" && input instanceof Blob) {
    take(new Uint8Array(await input.arrayBuffer()));
  } else if (typeof ReadableStream !== "undefined" && input instanceof ReadableStream) {
    const reader = (input as ReadableStream<Uint8Array | string>).getReader();
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      take(value);
    }
  } else if (typeof input === "object" && input !== null && Symbol.asyncIterator in input) {
    for await (const chunk of input as AsyncIterable<Uint8Array | string>) take(chunk);
  } else {
    throw new InvalidValueError(
      "invalidValue",
      "an import reads a string, a Uint8Array, a Blob, a ReadableStream or an async iterable",
    );
  }
  return chunks;
}

/** A view that covers only part of its buffer, copied, so that sending it copies no more. */
function own(chunk: Uint8Array): Uint8Array {
  return chunk.byteOffset === 0 && chunk.byteLength === chunk.buffer.byteLength
    ? chunk
    : chunk.slice();
}
