/**
 * Schemas in the form of `spec/data-model.md`, and the TypeScript types of records derived from
 * them. Declare collections with `as const` or pass them straight to `addCollections`, and every
 * record's fields are typed:
 *
 * | Field type | Read as | Written as |
 * |---|---|---|
 * | `string` | `string` | `string` |
 * | `number` | `number` | `number` |
 * | `integer` | `bigint` | `bigint`, or a `number` that is a safe integer |
 * | `date` | `bigint` (milliseconds since 1970) | `bigint`, `number` or `Date` |
 * | `boolean` | `boolean` | `boolean` |
 * | `bytes` | `Uint8Array` | `Uint8Array` |
 * | `counter`, scale 0 | `bigint` | `bigint`, `number` or a decimal string |
 * | `counter`, scale above 0 | decimal string, `"12.50"` | decimal string, `bigint` or `number` (whole) |
 * | `array` | a list of the item type | a list |
 * | `object` | nested fields | nested fields |
 */

/** A merge rule (`spec/merge-rules.md`). A custom rule is `custom:<name>`. */
export type Rule = "keepBoth" | "lastWins" | "counter" | "set" | "text" | `custom:${string}`;

/** The item types of an `array` field. */
export type ItemType = "string" | "number" | "integer" | "boolean" | "date" | "bytes";

interface ValueFieldBase {
  readonly required?: boolean;
  readonly default?: unknown;
  readonly conflicts?: Rule;
  readonly renamedFrom?: string;
}

/** A field of a collection. */
export type FieldSchema =
  | (ValueFieldBase & {
      readonly type: "string" | "number" | "integer" | "boolean" | "date" | "bytes" | "text";
    })
  | (ValueFieldBase & { readonly type: "counter"; readonly scale?: number })
  | (ValueFieldBase & { readonly type: "array"; readonly items: ItemType })
  | {
      readonly type: "object";
      readonly fields: { readonly [name: string]: FieldSchema };
      readonly conflicts?: Rule;
      readonly renamedFrom?: string;
    };

/** How long a collection keeps history (`spec/data-model.md` section 8). */
export type HistorySetting =
  | "forever"
  | "off"
  | { readonly days: number }
  | { readonly changes: number };

/** An expression of a built-in value step (`spec/migrations.md` section 3.3). */
export type MigrateExpression =
  | { readonly copy: string }
  | { readonly value: unknown }
  | { readonly split: string; readonly by: string; readonly part: 0 | 1 }
  | { readonly join: readonly string[]; readonly by: string }
  | { readonly concat: readonly MigrateExpression[] }
  | { readonly trim: string }
  | { readonly lower: string }
  | { readonly upper: string }
  | { readonly number: string };

/**
 * An example of a custom step: an input and the output the function must give for it (an object
 * of outputs, or `true` or `false`), in the form of schema defaults. Large integers may be
 * `bigint`.
 */
export interface MigrationExample {
  readonly input: { readonly [path: string]: unknown };
  readonly output: unknown;
}

/** One step of a collection's `migrate` list (`spec/migrations.md` section 3). */
export type MigrateStep =
  | {
      readonly from: readonly string[];
      readonly set: { readonly [output: string]: MigrateExpression };
    }
  | { readonly from: readonly string[]; readonly deleteIf: { readonly [field: string]: unknown } }
  | {
      readonly from: readonly string[];
      readonly to: readonly string[];
      /** The name of a function given in `migrations`. */
      readonly run: string;
      readonly examples: readonly MigrationExample[];
    }
  | {
      readonly from: readonly string[];
      /** The name of a function given in `migrations`, which returns `true` to delete. */
      readonly delete: string;
      readonly examples: readonly MigrationExample[];
    };

/** A collection in one schema version. */
export interface CollectionSchema {
  readonly primaryKey: string;
  readonly fields: { readonly [name: string]: FieldSchema };
  readonly indexes?: readonly (readonly string[])[];
  readonly conflicts?: Rule;
  readonly onDelete?: "keepBoth" | "editWins" | "deleteWins";
  readonly history?: HistorySetting;
  readonly renamedFrom?: string;
  /**
   * Local-only: the collection's records stay on this device and never sync
   * (`spec/data-model.md` section 3.1). It cannot change between schema versions.
   */
  readonly local?: boolean;
  /**
   * Files kept with records (`spec/data-model.md` section 4.1): `true`, or settings. `maxSize`
   * is the largest file a write puts, in bytes, from 1 to 4 GiB; default 64 MiB. `conflicts`
   * says what two devices' changes of one attachment become; default as the collection's.
   */
  readonly attachments?:
    | boolean
    | { readonly maxSize?: number; readonly conflicts?: "keepBoth" | "lastWins" };
  /**
   * How records of the version before become records of this version (`spec/migrations.md`).
   * Not in version 1, nor in a collection new in this version.
   */
  readonly migrate?: readonly MigrateStep[];
}

/** One schema version of a database: the form the core and the test vectors use. */
export interface SchemaVersion {
  readonly version: number;
  readonly collections: { readonly [name: string]: CollectionSchema };
  readonly conflicts?: Rule;
}

/** What `addCollections` takes: each collection's schema, by name. */
export interface CollectionsInput {
  readonly [name: string]: { readonly schema: CollectionSchema };
}

type ItemValue<I> = I extends "string"
  ? string
  : I extends "number"
    ? number
    : I extends "integer" | "date"
      ? bigint
      : I extends "boolean"
        ? boolean
        : I extends "bytes"
          ? Uint8Array
          : unknown;

type CounterValue<F> = F extends { readonly scale: infer S }
  ? S extends 0
    ? bigint
    : number extends S
      ? bigint | string
      : string
  : bigint;

/** The value of field schema `F` as reads give it. */
export type FieldValue<F> = F extends { readonly type: "string" | "text" }
  ? string
  : F extends { readonly type: "number" }
    ? number
    : F extends { readonly type: "integer" | "date" }
      ? bigint
      : F extends { readonly type: "boolean" }
        ? boolean
        : F extends { readonly type: "bytes" }
          ? Uint8Array
          : F extends { readonly type: "counter" }
            ? CounterValue<F>
            : F extends { readonly type: "array"; readonly items: infer I }
              ? ItemValue<I>[]
              : F extends { readonly type: "object"; readonly fields: infer Fs }
                ? FieldsValue<Fs, never>
                : unknown;

/** Fields that always have a value when read: counters, sets, required fields. */
type AlwaysSet<F> = F extends { readonly type: "counter" }
  ? true
  : F extends { readonly conflicts: "set" }
    ? true
    : F extends { readonly required: true }
      ? true
      : false;

type Simplify<T> = { [K in keyof T]: T[K] } & {};

type FieldsValue<Fs, Key> = Simplify<
  {
    -readonly [K in keyof Fs as K extends Key
      ? K
      : AlwaysSet<Fs[K]> extends true
        ? K
        : never]: FieldValue<Fs[K]>;
  } & {
    -readonly [K in keyof Fs as K extends Key
      ? never
      : AlwaysSet<Fs[K]> extends true
        ? never
        : K]?: FieldValue<Fs[K]>;
  }
>;

/** The fields of a record of collection schema `S`, as reads give them. */
export type SchemaRecordOf<S> = S extends {
  readonly fields: infer Fs;
  readonly primaryKey: infer Key;
}
  ? FieldsValue<Fs, Key>
  : Record<string, unknown>;

type ItemInput<I> = I extends "integer"
  ? bigint | number
  : I extends "date"
    ? bigint | number | Date
    : ItemValue<I>;

/** The value of field schema `F` as writes take it. */
export type FieldInput<F> = F extends { readonly type: "integer" }
  ? bigint | number
  : F extends { readonly type: "date" }
    ? bigint | number | Date
    : F extends { readonly type: "counter" }
      ? bigint | number | string
      : F extends { readonly type: "array"; readonly items: infer I }
        ? ItemInput<I>[]
        : F extends { readonly type: "object"; readonly fields: infer Fs }
          ? FieldsInput<Fs, never>
          : FieldValue<F>;

type NeedsInput<F> = F extends { readonly required: true }
  ? F extends { readonly default: unknown }
    ? false
    : true
  : false;

type FieldsInput<Fs, Key> = Simplify<
  {
    -readonly [K in keyof Fs as K extends Key
      ? never
      : NeedsInput<Fs[K]> extends true
        ? K
        : never]: FieldInput<Fs[K]>;
  } & {
    -readonly [K in keyof Fs as K extends Key
      ? K
      : NeedsInput<Fs[K]> extends true
        ? never
        : K]?: FieldInput<Fs[K]> | null;
  }
>;

/** What an insert into a collection of schema `S` takes. The key may be left out. */
export type InsertOf<S> = S extends {
  readonly fields: infer Fs;
  readonly primaryKey: infer Key;
}
  ? FieldsInput<Fs, Key>
  : Record<string, unknown>;

/**
 * What an update takes: fields by name, nested objects as objects, or field paths such as
 * `"address.city"`. `null` unsets a field.
 */
export type UpdateOf<S> = S extends {
  readonly fields: infer Fs;
  readonly primaryKey: infer Key;
}
  ? { -readonly [K in Exclude<keyof Fs, Key>]?: FieldInput<Fs[K]> | null } & {
      readonly [path: string]: unknown;
    }
  : Record<string, unknown>;

/**
 * What an upsert into a collection of schema `S` takes: what an insert or an update takes, and
 * the key, which an upsert needs to find the record.
 */
export type UpsertInputOf<S> = S extends {
  readonly fields: infer Fs;
  readonly primaryKey: infer Key;
}
  ? (FieldsInput<Fs, Key> | UpdateOf<S>) & {
      -readonly [K in keyof Fs & Key]: FieldInput<Fs[K]>;
    }
  : Record<string, unknown>;

/** The merge rule a field gives itself, or the one it inherits. */
type RuleOf<F, Inherited> = F extends { readonly conflicts: infer R } ? R : Inherited;

/**
 * The paths of the fields in `Fs` that are not objects, as `[path, field schema, merge rule]`:
 * `"name"`, or `"address.city"` inside an object. A field without its own rule takes its
 * object's, then the collection's (`spec/data-model.md` section 6.3); `unknown` when none gives
 * one, as the database's rule is not known here.
 */
type LeafFields<Fs, Rule, Prefix extends string = ""> = {
  [K in keyof Fs & string]: Fs[K] extends { readonly type: "object"; readonly fields: infer Inner }
    ? LeafFields<Inner, RuleOf<Fs[K], Rule>, `${Prefix}${K}.`>
    : [`${Prefix}${K}`, Fs[K], RuleOf<Fs[K], Rule>];
}[keyof Fs & string];

/** Whether TypeScript knows only a widened form of schema `S`, not its field names. */
type Widened<S> = S extends { readonly fields: infer Fs }
  ? string extends keyof Fs
    ? true
    : false
  : true;

type Leaves<S> = S extends { readonly fields: infer Fs }
  ? LeafFields<Fs, RuleOf<S, unknown>>
  : never;

/** The field paths of schema `S`, for `resolve`: every field that is not an object. */
export type FieldPathOf<S> = Widened<S> extends true ? string : Leaves<S>[0];

/** The paths of the counters of schema `S`, for `add`. */
export type CounterPathOf<S> =
  Widened<S> extends true
    ? string
    : Extract<Leaves<S>, [string, { readonly type: "counter" }, unknown]>[0];

/**
 * The paths of the sets of schema `S`, with the type of their items as writes take them: the
 * arrays whose rule is `set`, or not given (the database's rule may be `set`).
 */
export type SetsOf<S> =
  Widened<S> extends true
    ? [string, unknown]
    : Leaves<S> extends infer P
      ? P extends [infer Path, { readonly type: "array"; readonly items: infer I }, infer R]
        ? "set" extends R
          ? [Path, ItemInput<I>]
          : never
        : never
      : never;

/** The record and input types of each collection in `C`. */
export type Shapes<C extends CollectionsInput> = {
  [K in keyof C]: {
    record: SchemaRecordOf<C[K]["schema"]>;
    insert: InsertOf<C[K]["schema"]>;
    update: UpdateOf<C[K]["schema"]>;
    upsert: UpsertInputOf<C[K]["schema"]>;
    field: FieldPathOf<C[K]["schema"]>;
    counter: CounterPathOf<C[K]["schema"]>;
    set: SetsOf<C[K]["schema"]>;
  };
};

/** The shape of a collection whose schema is not known to TypeScript. */
export interface AnyShape {
  record: Record<string, unknown>;
  insert: Record<string, unknown>;
  update: Record<string, unknown>;
}

/**
 * One collection's types. The optional ones type writes more closely; without them, an upsert
 * takes what an insert or an update takes, and field names are any string.
 */
export interface Shape {
  record: object;
  insert: object;
  update: object;
  /** What an upsert takes. */
  upsert?: object;
  /** The field paths, for `resolve`. */
  field?: string;
  /** The counters' paths, for `add`. */
  counter?: string;
  /** The sets' paths with their item types, for `setAdd` and `setRemove`. */
  set?: [string, unknown];
}
