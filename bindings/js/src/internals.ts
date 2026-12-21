/**
 * What the package's own modules reach of a database, behind a symbol so that apps do not: the
 * collections and queries send their requests through it.
 */

import type { Downloads } from "./attachment-read.ts";
import type { Collection } from "./collection.ts";
import type { ErrorListener, LiveListener, LiveQuery } from "./live.ts";
import type { QueryOptions, ReadKind, Request, WriteOp } from "./protocol.ts";
import type { SchemaVersion, Shape } from "./schema.ts";
import type { WriteResult } from "./transaction.ts";

/** @internal Access for the package's own modules. Not part of the public API. */
export const internal: unique symbol = Symbol("cairndb.internal");

/** @internal What the package's own modules reach of a database. */
export interface DatabaseInternals {
  /** Sends a request to the engine. */
  request(request: Request): Promise<unknown>;
  /** Runs writes in one transaction. */
  write(ops: WriteOp[]): Promise<WriteResult[]>;
  /** Starts a live query. */
  subscribe(
    collection: Collection<Shape>,
    read: ReadKind,
    query: string,
    next: LiveListener,
    error: ErrorListener | undefined,
  ): LiveQuery;
  /** Opens the database with `schemas`, or moves it to them. */
  setSchemas(schemas: readonly SchemaVersion[]): Promise<void>;
  /** The query options reads carry now. */
  queryOptions(): QueryOptions;
  /** The reads of attachments that wait for a download. */
  readonly downloads: Downloads;
  /** The app's `paddingMinimum` of attachments, if it gave one. */
  readonly paddingMinimum: number | undefined;
}
