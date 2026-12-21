/**
 * The engine's side of attachments (`attachments.ts`): the requests about them, and what each
 * session has under way, so that a tab that closes leaves nothing behind.
 */

import type { ErrorData } from "./errors.ts";
import type { AttachmentRequest, WriteOp } from "./protocol.ts";

/** The attachment calls of the wasm database, in the build that has them. */
export interface WasmAttachments {
  attachmentBegin(
    handle: string,
    collection: string,
    type: string,
    size: number,
    paddingMinimum?: number,
  ): void;
  attachmentChunk(handle: string, chunk: Uint8Array): void;
  attachmentFinish(handle: string): unknown;
  attachmentDiscard(handle: string): void;
  attachments(collection: string, key: string): unknown;
  attachmentConflicts(collection: string, key: string): unknown;
  attachmentOpen(
    handle: string,
    collection: string,
    key: string,
    id: string,
    again: boolean,
  ): unknown;
  attachmentNext(handle: string, length: number): { bytes: Uint8Array; done: boolean };
  attachmentEnd(handle: string): void;
  attachmentRelease(collection: string, key: string, id: string): boolean;
}

function noAttachments(): ErrorData {
  return {
    code: "notSupported",
    message:
      "this database was opened without attachments: give `attachments` from `cairndb/attachments` to createDatabase",
  };
}

/** What the sessions of one engine have under way. */
export class EngineAttachments {
  /** The content being prepared, prepared or read, by handle, with the session it is of. */
  readonly #handles = new Map<string, string>();

  /** Runs an attachment request of `session`. */
  run(db: Partial<WasmAttachments>, session: string, request: AttachmentRequest): unknown {
    if (!db.attachmentBegin) throw noAttachments();
    const wasm = db as WasmAttachments;
    switch (request.op) {
      case "attachmentBegin":
        wasm.attachmentBegin(
          request.handle,
          request.collection,
          request.type,
          request.size,
          request.paddingMinimum,
        );
        this.#handles.set(request.handle, session);
        return undefined;
      case "attachmentChunk":
        wasm.attachmentChunk(request.handle, request.chunk);
        return undefined;
      case "attachmentFinish":
        return wasm.attachmentFinish(request.handle);
      case "attachmentDiscard":
        this.#handles.delete(request.handle);
        wasm.attachmentDiscard(request.handle);
        return undefined;
      case "attachments":
        return wasm.attachments(request.collection, request.key);
      case "attachmentConflicts":
        return wasm.attachmentConflicts(request.collection, request.key);
      case "attachmentOpen": {
        const { handle, collection, key, id, again } = request;
        const opened = wasm.attachmentOpen(handle, collection, key, id, again);
        this.#handles.set(handle, session);
        return opened;
      }
      case "attachmentNext": {
        let over = true;
        try {
          const next = wasm.attachmentNext(request.handle, request.length);
          over = next.done;
          return next;
        } finally {
          if (over) this.#handles.delete(request.handle);
        }
      }
      case "attachmentEnd":
        this.#handles.delete(request.handle);
        wasm.attachmentEnd(request.handle);
        return undefined;
      case "attachmentRelease":
        return wasm.attachmentRelease(request.collection, request.key, request.id);
    }
  }

  /** `ops` are stored: the prepared attachments they put are no session's any more. */
  written(ops: readonly WriteOp[]): void {
    if (this.#handles.size === 0) return;
    for (const op of ops) {
      if ("attachment" in op && op.attachment !== undefined) this.#handles.delete(op.attachment);
      if ("attachments" in op) {
        for (const handle of Object.values(op.attachments ?? {})) this.#handles.delete(handle);
      }
    }
  }

  /** Ends what a session that closed had under way. */
  dropSession(db: Partial<WasmAttachments> | undefined, session: string): void {
    for (const [handle, owner] of this.#handles) {
      if (owner !== session) continue;
      this.#handles.delete(handle);
      try {
        db?.attachmentEnd?.(handle);
        db?.attachmentDiscard?.(handle);
      } catch {
        // Content left behind goes when the database opens next.
      }
    }
  }

  /** The database closed: nothing is under way. */
  clear(): void {
    this.#handles.clear();
  }
}
