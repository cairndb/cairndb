/**
 * Reading an attachment's content: a wait for its download if it is not on the device, then a
 * stream whose every pull is one request to the engine, so no more than a piece is in memory
 * unless the app asks for a `Blob`.
 */

import { newHandle, PIECE, type ReadAttachmentOptions } from "./attachments.ts";
import { AttachmentUnavailableError, InvalidValueError } from "./errors.ts";
import type { DatabaseInternals } from "./internals.ts";
import type { AttachmentName } from "./protocol.ts";

/** How often a read that waits for a download looks again by itself, in milliseconds. */
const LOOK_AGAIN = 1000;

/** Reads the content of the attachment `name`. */
export async function readAttachment(
  database: DatabaseInternals,
  name: AttachmentName,
  options: ReadAttachmentOptions = {},
): Promise<ReadableStream<Uint8Array> | Blob> {
  const { as = "stream", signal } = options;
  if (as !== "stream" && as !== "blob") {
    throw new InvalidValueError("invalidValue", `\`as\` is "stream" or "blob"; got ${String(as)}`);
  }
  const handle = newHandle();
  const { type } = await openContent(database, handle, name, signal);
  const stream = contentStream(database, handle, signal);
  if (as === "stream") return stream;
  const parts: Uint8Array<ArrayBuffer>[] = [];
  const reader = stream.getReader();
  for (;;) {
    const { done, value } = await reader.read();
    if (done) return new Blob(parts, { type });
    parts.push(value as Uint8Array<ArrayBuffer>);
  }
}

/**
 * Opens the content under `handle`. Content that is not on the device is downloaded first: the
 * engine asks sync for it, and the read looks again when the engine says it came, and once a
 * second. Each look asks again if nothing is: the attachment was replaced meanwhile, or another
 * tab holds the database now. It fails as the engine does once no download is to be had.
 */
async function openContent(
  database: DatabaseInternals,
  handle: string,
  name: AttachmentName,
  signal: AbortSignal | undefined,
): Promise<{ type: string }> {
  for (let again = false; ; again = true) {
    signal?.throwIfAborted();
    // Listened for from before the try, so that no news between the two is missed.
    const news = database.downloads.listen(name);
    try {
      const opened = await database.request({ op: "attachmentOpen", handle, ...name, again });
      signal?.throwIfAborted();
      return opened as { type: string };
    } catch (error) {
      if (signal?.aborted) {
        // It may be open, whatever error the app gave as its reason.
        endRead(database, handle);
        throw signal.reason;
      }
      const waits = error instanceof AttachmentUnavailableError && error.reason === "downloading";
      if (!waits) {
        // The engine may open it after the app's `timeout`: the handle, which holds the
        // attachment's key, is not kept.
        endRead(database, handle);
        throw error;
      }
      await news.wait(LOOK_AGAIN, signal);
    } finally {
      news.stop();
    }
  }
}

function endRead(database: DatabaseInternals, handle: string): void {
  database.request({ op: "attachmentEnd", handle }).catch(() => {});
}

/** What ends the read of a stream the app let go. */
interface OpenRead {
  database: DatabaseInternals;
  handle: string;
  /**
   * The app's signal and its listener. Held weakly: another listener of the app's on the same
   * signal may hold the stream, which would then never be collected.
   */
  signal?: WeakRef<AbortSignal>;
  stop?: WeakRef<() => void>;
}

/**
 * Ends the read of a stream the app let go without reading it to its end or cancelling it: the
 * engine would keep the attachment's key until the database closes. The garbage collector says
 * when, so it may take long.
 */
const letGo = new FinalizationRegistry<OpenRead>(({ database, handle, signal, stop }) => {
  const listener = stop?.deref();
  if (listener) signal?.deref()?.removeEventListener("abort", listener);
  endRead(database, handle);
});

/** The content opened under `handle` as a stream. */
function contentStream(
  database: DatabaseInternals,
  handle: string,
  signal: AbortSignal | undefined,
): ReadableStream<Uint8Array> {
  let stop = () => {};
  // Names the source in `letGo`.
  const token = {};
  const open: OpenRead = { database, handle };
  const over = () => {
    signal?.removeEventListener("abort", stop);
    letGo.unregister(token);
  };
  const source: UnderlyingDefaultSource<Uint8Array> = {
    start(controller) {
      // The signal may outlive the stream: its listener must not keep a stream the app let go.
      const held = new WeakRef(controller);
      stop = () => {
        over();
        endRead(database, handle);
        held.deref()?.error(signal?.reason);
      };
      if (!signal) return;
      // Aborted since the content was opened: the event is over, and no listener hears it.
      if (signal.aborted) {
        stop();
        return;
      }
      signal.addEventListener("abort", stop);
      open.signal = new WeakRef(signal);
      open.stop = new WeakRef(stop);
    },
    async pull(controller) {
      let next: { bytes: Uint8Array; done: boolean };
      try {
        next = (await database.request({
          op: "attachmentNext",
          handle,
          length: PIECE,
        })) as typeof next;
      } catch (error) {
        over();
        endRead(database, handle);
        throw error;
      }
      // Stopped meanwhile. A pull that gave nothing and did not fail would leave the reader waiting.
      if (signal?.aborted) throw signal.reason;
      if (next.bytes.length > 0) controller.enqueue(next.bytes);
      if (next.done) {
        over();
        controller.close();
      }
    },
    cancel() {
      over();
      endRead(database, handle);
    },
  };
  // The source, not the stream: Safari collects the stream's object while a reader or a `Response`
  // still reads it. The source lives as long as anything can ask it for more. No function made here
  // may hold it.
  letGo.register(source, open, token);
  return new ReadableStream(source, { highWaterMark: 0 });
}

/** The reads that wait for a download, told when the engine says one ended. */
export class Downloads {
  readonly #waiting = new Map<string, Set<() => void>>();

  /** Listens for the end of the download of `name`; `wait` settles then, or after `ms`. */
  listen(name: AttachmentName): {
    wait(ms: number, signal: AbortSignal | undefined): Promise<void>;
    stop(): void;
  } {
    const at = nameKey(name);
    let wake = () => {};
    const news = new Promise<void>((resolve) => {
      wake = resolve;
    });
    const set = this.#waiting.get(at) ?? new Set();
    this.#waiting.set(at, set);
    set.add(wake);
    return {
      async wait(ms, signal) {
        if (signal?.aborted) return;
        const timer = setTimeout(wake, ms);
        signal?.addEventListener("abort", wake);
        try {
          await news;
        } finally {
          clearTimeout(timer);
          signal?.removeEventListener("abort", wake);
        }
      },
      stop: () => {
        set.delete(wake);
        if (set.size === 0 && this.#waiting.get(at) === set) this.#waiting.delete(at);
      },
    };
  }

  /** The content of these attachments is on the device now. */
  ended(attachments: readonly AttachmentName[]): void {
    for (const name of attachments) {
      for (const wake of this.#waiting.get(nameKey(name)) ?? []) wake();
    }
  }

  /** The database closes: every read looks again, and fails. */
  endAll(): void {
    for (const set of this.#waiting.values()) for (const wake of set) wake();
  }
}

function nameKey({ collection, key, id }: AttachmentName): string {
  return JSON.stringify([collection, key, id]);
}
