/** Records as reads give them: their fields, and their conflicts with the methods to resolve them. */

import type {
  Attachment,
  AttachmentContent,
  PreparedAttachment,
  PutAttachmentOptions,
  ReadAttachmentOptions,
} from "./attachments.ts";
import type { Collection } from "./collection.ts";
import { InvalidValueError } from "./errors.ts";
import type { DeletionData, FieldConflictData, RecordData } from "./protocol.ts";
import type { AnyShape, Shape } from "./schema.ts";

/** One field's open conflict, as a record shows it. */
export interface FieldConflict {
  /** The value before the competing changes; `undefined` if there was none. */
  base: unknown;
  /** The competing versions, in write order, latest last. */
  versions: FieldConflictData["versions"];
  /** The value the field shows meanwhile: the latest version's. */
  provisional: unknown;
}

/** A record's open delete conflict. */
export interface DeleteConflict {
  /** Every open delete, in write order. */
  deletes: DeletionData[];
}

/** What every record read from a database also offers, besides its fields. */
export interface RecordMethods {
  /** Whether the record has an open field or delete conflict. */
  readonly inConflict: boolean;
  /** The open field conflicts, by field path (empty when there are none). */
  readonly conflicts: Readonly<Record<string, FieldConflict>>;
  /** The open delete conflict, if any. */
  readonly deleteConflict: DeleteConflict | undefined;
  /** Resolves a field's conflict with `value` (one of the versions, or a new value). */
  resolve(field: string, value: unknown): Promise<void>;
  /** Resolves the record's delete conflict: keep it, or delete it. */
  resolveDelete(keep: boolean): Promise<void>;
  /** The record's attachments now: see {@link Collection.attachments}. */
  attachments(): Promise<Attachment[]>;
  /** Puts a file on the record: see {@link Collection.putAttachment}. */
  putAttachment(
    id: string | undefined,
    content: AttachmentContent | PreparedAttachment,
    options?: PutAttachmentOptions,
  ): Promise<string>;
  /** The content of an attachment: see {@link Collection.readAttachment}. */
  readAttachment(id: string, options: ReadAttachmentOptions & { as: "blob" }): Promise<Blob>;
  readAttachment(
    id: string,
    options?: ReadAttachmentOptions & { as?: "stream" },
  ): Promise<ReadableStream<Uint8Array>>;
  readAttachment(
    id: string,
    options?: ReadAttachmentOptions,
  ): Promise<ReadableStream<Uint8Array> | Blob>;
  /** Removes an attachment: see {@link Collection.removeAttachment}. */
  removeAttachment(id: string): Promise<void>;
}

/**
 * A record as reads give it: its fields as own properties, plus {@link RecordMethods} on its
 * prototype. A field named like one of those methods hides it, and the type leaves that method
 * out; use the collection's method of that name then.
 */
export type RecordOf<S extends Shape = AnyShape> = S["record"] &
  (string extends keyof S["record"] ? RecordMethods : Omit<RecordMethods, keyof S["record"]>);

/** A record as the engine sent it, with its fields as properties. */
export function makeRecord<S extends Shape>(
  data: RecordData,
  collection: Collection<S>,
): RecordOf<S> {
  const descriptors: PropertyDescriptorMap = {
    [RECORD]: { value: { data, collection }, enumerable: false },
  };
  for (const [name, value] of Object.entries(data.values)) {
    descriptors[name] = { value, enumerable: true, writable: true, configurable: true };
  }
  return Object.create(recordPrototype, descriptors) as RecordOf<S>;
}

const RECORD = Symbol("cairndb.record");

interface RecordInfo {
  data: RecordData;
  collection: Collection<Shape>;
}

/** What a record's methods work on. */
function infoOf(record: object): RecordInfo {
  const info = (record as Record<symbol, RecordInfo>)[RECORD];
  if (!info) throw new InvalidValueError("invalidValue", "not a record");
  return info;
}

/** The prototype of every record: its conflicts and resolving them, and its attachments. */
const recordPrototype = {
  get inConflict(): boolean {
    return (this as unknown as Record<symbol, RecordInfo>)[RECORD]?.data.inConflict ?? false;
  },
  get conflicts(): Readonly<Record<string, FieldConflict>> {
    return (this as unknown as Record<symbol, RecordInfo>)[RECORD]?.data.conflicts?.fields ?? {};
  },
  get deleteConflict(): DeleteConflict | undefined {
    return (this as unknown as Record<symbol, RecordInfo>)[RECORD]?.data.conflicts?.delete;
  },
  resolve(field: string, value: unknown): Promise<void> {
    const info = (this as unknown as Record<symbol, RecordInfo>)[RECORD];
    if (!info) return Promise.reject(new InvalidValueError("invalidValue", "not a record"));
    return info.collection.resolve(info.data.key, field, value);
  },
  resolveDelete(keep: boolean): Promise<void> {
    const info = (this as unknown as Record<symbol, RecordInfo>)[RECORD];
    if (!info) return Promise.reject(new InvalidValueError("invalidValue", "not a record"));
    return info.collection.resolveDelete(info.data.key, keep);
  },
  async attachments(): Promise<Attachment[]> {
    const { collection, data } = infoOf(this);
    return collection.attachments(data.key);
  },
  async putAttachment(
    id: string | undefined,
    content: AttachmentContent | PreparedAttachment,
    options?: PutAttachmentOptions,
  ): Promise<string> {
    const { collection, data } = infoOf(this);
    return collection.putAttachment(data.key, id, content, options);
  },
  async readAttachment(
    id: string,
    options?: ReadAttachmentOptions,
  ): Promise<ReadableStream<Uint8Array> | Blob> {
    const { collection, data } = infoOf(this);
    return collection.readAttachment(data.key, id, options);
  },
  async removeAttachment(id: string): Promise<void> {
    const { collection, data } = infoOf(this);
    return collection.removeAttachment(data.key, id);
  },
};
