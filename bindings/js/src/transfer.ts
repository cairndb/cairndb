/**
 * Export and import (`spec/data-model.md` section 12): the streams of exports under way, and an
 * import's input read in pieces of at most {@link IMPORT_PIECE} bytes.
 */

import { InvalidValueError } from "./errors.ts";
import { pieces } from "./pieces.ts";

/** What an export or import goes through: text, bytes, or a stream of either. */
export type ImportInput =
  | string
  | Uint8Array
  | Blob
  | ReadableStream<Uint8Array | string>
  | AsyncIterable<Uint8Array | string>;

/**
 * The stream of an export: its text, and once the text has ended, `report`. Reading the stream
 * does not need the report, and a failed export fails both.
 */
export type ExportStream = ReadableStream<Uint8Array> & {
  /** What the export wrote and what it left out. */
  readonly report: Promise<ExportReport>;
};

/** What an export wrote and what it left out. */
export interface ExportReport {
  /** How many records it wrote. */
  records: number;
  /**
   * How many transactions the database holds set aside and the export does not have, whatever
   * their collections. The export's header says it too, as `setAside`, unless it is 0.
   */
  setAside: number;
}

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
  /**
   * Writes the records as they would be with the set-aside transactions taken back in: those of
   * a removed device that came after its removal, and those that depend on them. Default
   * `false`: the export has what the database shows. The database is not changed, but needs
   * storage for them while the export runs.
   */
  setAside?: boolean;
}

/** What an import does with a record whose key the database holds already. */
export type OnExisting = "fail" | "skip" | "replace";

/** Options of {@link Database.import}. */
export interface ImportOptions {
  /**
   * What happens to a record whose key the database holds already:
   * - `"fail"` (the default): the import fails with {@link ExistsError}, and nothing is stored;
   * - `"skip"`: the record is left as it is;
   * - `"replace"`: the record is made to show the line's values, as an insert of it would give
   *   them, through ordinary changes, as an update makes.
   */
  onExisting?: OnExisting;
  /**
   * The longest line the import reads, in bytes; default 4 MiB, at most 64 MiB. A longer line, or one with more
   * than one value for each 16 bytes of this limit, fails with {@link InvalidValueError}. The
   * memory an import needs is up to about 20 times this limit (80 MiB at the default): raise it only to import records larger
   * than a transaction may be (local-only collections), from input you trust.
   */
  maxLineBytes?: number;
}

/** What an import stored. */
export interface ImportReport {
  /** How many records it inserted. */
  records: number;
  /** How many existing records it replaced (`onExisting: "replace"`), changed or not. */
  replaced: number;
  /** How many existing records it left as they were (`onExisting: "skip"`). */
  skipped: number;
}

/** @internal The exports of one database under way, each a stream the engine's chunks fill. */
export class ExportStreams {
  /** Exports under way, by stream number. */
  readonly #exports = new Map<number, ReadableStreamDefaultController<Uint8Array>>();
  #nextStream = 1;

  /**
   * Starts an export: `run` asks the engine for stream number `stream` and settles when the
   * export has ended, with its report. Returns the stream the app reads.
   */
  start(run: (stream: number) => Promise<unknown>): ExportStream {
    const stream = this.#nextStream++;
    let controller: ReadableStreamDefaultController<Uint8Array> | undefined;
    const readable = new ReadableStream<Uint8Array>({
      start: (c) => {
        controller = c;
      },
      // An app that stops reading gets no more chunks, but still the report.
      cancel: () => {
        this.#exports.delete(stream);
      },
    });
    const c = controller as ReadableStreamDefaultController<Uint8Array>;
    this.#exports.set(stream, c);
    const report = run(stream).then(
      (answer) => {
        if (this.#exports.delete(stream)) c.close();
        return answer as ExportReport;
      },
      (error: unknown) => {
        this.#exports.delete(stream);
        c.error(error);
        throw error;
      },
    );
    // An app that reads only the stream learns of a failure there.
    report.catch(() => {});
    return Object.assign(readable, { report });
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

/** The most bytes of an import's input sent to the database at a time: 1 MiB. */
export const IMPORT_PIECE = 1 << 20;

/** The most UTF-16 code units of a string encoded at a time: at most 3 bytes each. */
const STRING_SLICE = IMPORT_PIECE / 4;

/** The most bytes `maxLineBytes` may be: 64 MiB. */
const MAX_LINE_LIMIT = 64 << 20;

/** Checks `maxLineBytes`; `undefined` for the default. */
export function maxLineBytesOption(value: unknown): number | undefined {
  if (value === undefined) return undefined;
  if (
    typeof value === "number" &&
    Number.isSafeInteger(value) &&
    value >= 1 &&
    value <= MAX_LINE_LIMIT
  ) {
    return value;
  }
  throw new InvalidValueError(
    "invalidValue",
    `\`maxLineBytes\` must be a whole number of bytes from 1 to ${MAX_LINE_LIMIT}; got ${String(value)}`,
  );
}

/** Checks `onExisting` and gives its default. */
export function onExistingOption(value: unknown): OnExisting {
  if (value === undefined) return "fail";
  if (value === "fail" || value === "skip" || value === "replace") return value;
  throw new InvalidValueError(
    "invalidValue",
    `\`onExisting\` is "fail", "skip" or "replace"; got ${String(value)}`,
  );
}

/**
 * An import's input as UTF-8 bytes in pieces of at most {@link IMPORT_PIECE} bytes, in order:
 * small chunks are joined and large ones split, so that no more than about one piece is in
 * memory at a time (besides what the app holds itself, such as a whole string).
 */
export function importPieces(input: ImportInput): AsyncGenerator<Uint8Array> {
  return pieces(utf8Chunks(input), IMPORT_PIECE);
}

/** The input's chunks as UTF-8 bytes. */
async function* utf8Chunks(input: ImportInput): AsyncGenerator<Uint8Array> {
  const text = new TextSlicer();
  const take = (chunk: unknown): Iterable<Uint8Array> => {
    if (typeof chunk === "string") return text.encode(chunk);
    if (chunk instanceof Uint8Array) return [...text.end(), chunk];
    throw new InvalidValueError(
      "invalidValue",
      "an import reads text: strings or Uint8Array chunks",
    );
  };
  if (typeof input === "string" || input instanceof Uint8Array) {
    yield* take(input);
  } else if (typeof Blob !== "undefined" && input instanceof Blob) {
    for (let at = 0; at < input.size; at += IMPORT_PIECE) {
      yield new Uint8Array(await input.slice(at, at + IMPORT_PIECE).arrayBuffer());
    }
  } else if (typeof ReadableStream !== "undefined" && input instanceof ReadableStream) {
    const reader = (input as ReadableStream<Uint8Array | string>).getReader();
    try {
      for (;;) {
        const { done, value } = await reader.read();
        if (done) break;
        yield* take(value);
      }
    } finally {
      reader.releaseLock();
    }
  } else if (typeof input === "object" && input !== null && Symbol.asyncIterator in input) {
    for await (const chunk of input as AsyncIterable<Uint8Array | string>) yield* take(chunk);
  } else {
    throw new InvalidValueError(
      "invalidValue",
      "an import reads a string, a Uint8Array, a Blob, a ReadableStream or an async iterable",
    );
  }
  yield* text.end();
}

/**
 * Encodes strings a slice at a time. A string that ends inside a character (a high surrogate)
 * keeps that half for the next string, so text split anywhere is encoded as one.
 */
class TextSlicer {
  readonly #encoder = new TextEncoder();
  #pending = "";

  *encode(chunk: string): Generator<Uint8Array> {
    const text = this.#pending + chunk;
    this.#pending = "";
    let end = text.length;
    if (end > 0 && isHighSurrogate(text.charCodeAt(end - 1))) {
      this.#pending = text.slice(end - 1);
      end -= 1;
    }
    for (let at = 0; at < end; ) {
      let to = Math.min(at + STRING_SLICE, end);
      if (to < end && isHighSurrogate(text.charCodeAt(to - 1))) to -= 1;
      yield this.#encoder.encode(text.slice(at, to));
      at = to;
    }
  }

  /** The half character kept, if any, encoded as it is. */
  *end(): Generator<Uint8Array> {
    if (this.#pending) yield this.#encoder.encode(this.#pending);
    this.#pending = "";
  }
}

function isHighSurrogate(code: number): boolean {
  return code >= 0xd800 && code <= 0xdbff;
}
