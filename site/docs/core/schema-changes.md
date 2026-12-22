---
title: Schema changes and migrations
description: Change your schema in a new version, and transform old records with a migration.
---

# Schema changes and migrations

Your app's data changes shape over time: a new field, a renamed one, a name split in two. For each change you add a **schema version**, a numbered version of all your collections' schemas, and keep the old ones in your code. CairnDB moves each device's database to the newest version when it opens.

Many changes need nothing more. When old records need a new shape, a version carries a **migration**:

![A change stored under version 1 holds the name Ada Lovelace. The migration to version 2 splits it, and version 2 reads the first name Ada and the last name Lovelace. The stored change stays as it was.](../img/migration.svg)

Devices that still run an older version of your app keep working and syncing with newer ones.

## Give every version

```ts file=samples/run/schema-changes.ts region=v1
```

With `schemas` instead of `collections`, you give the full list of versions, oldest first, numbered from 1. Collections are then reached with `db.collection(name)`, because TypeScript cannot know which version a database runs.

## From collections to schemas

An app that started with `collections` already has version 1. To change its schema:

1. Replace `collections` with `schemas: [{ version: 1, collections: { ... } }]`. Put each collection's `schema` there, unchanged.
2. Add version 2 after it.

If your app called `addCollections`, each call added one more version: every collection so far, without their `migrate` lists, and the newest version's `conflicts` setting. Write those out too, in the same order.

## Add a field

```ts file=samples/run/schema-changes.ts region=v2
```

Many changes need no migration: records that existed before simply read the new field's default, or no value. These changes are allowed:

| Change | What happens to existing records |
|---|---|
| Add a field | It must be optional or have a `default`. Old records read the default, or no value. |
| Remove a field | Its values stay stored, so devices on older versions keep working, but are no longer shown. |
| Rename a field | Give the new field `renamedFrom` with the old name. Values move with it. |
| Change a merge rule | Between `keepBoth`, `lastWins` and custom rules. |
| Change `onDelete`, `history` or a `default` | Allowed. |
| Add or remove a collection or an index | Allowed. |

These are refused with [`schemaChangeNotAllowed`](../generated/errors.md#schema-change-not-allowed): changing a field's type, making an optional field required, changing a rule to or from `counter`, `set` or `text`, changing the primary key, and changing a collection's `local` setting. To change a field's type, add a new field and fill it with a migration.

A version you have used must never change. Changing it fails with `schemaChangeNotAllowed` too: add a new version instead.

## Transform records with a migration

```ts file=samples/run/schema-changes.ts region=v3
```

A collection in a new version can have a `migrate` list of **steps**. Each step reads fields of the version before (`from`) and either sets fields of the new version or deletes records:

| Step | Form | What it does |
|---|---|---|
| Built-in value step | `from`, `set` | Sets each field in `set` from an expression. |
| Built-in delete step | `from`, `deleteIf` | Deletes records whose fields equal the values given. |
| Custom value step | `from`, `to`, `run`, `examples` | Sets the fields in `to` with a function of your app. |
| Custom delete step | `from`, `delete`, `examples` | Deletes records for which a function of your app returns `true`. |

The built-in expressions: `copy`, `value`, `split`, `join`, `concat`, `trim`, `lower`, `upper` and `number`. Prefer them: their results are defined exactly, so they are the same on every platform.

## Write a migration function

```ts file=samples/run/schema-changes.ts region=custom
```

A custom step names a function you give in `migrations`. It gets the step's `from` fields and returns the `to` fields. It must give the **same result on every device and every platform, forever**: no clock, no random numbers, no other records, no locale-dependent text functions. Integers and dates arrive as `bigint`, and integer results must be `bigint` too.

Each custom step has **examples**: inputs and the outputs your function must give. CairnDB runs them every time the database opens, so a function that changed by mistake is caught. Put in the inputs where platforms differ most: text beyond ASCII, large integers, fractions.

Keep the functions of every version in your app: with [sync](../sync.md), a change made under version 1 can arrive from another device at any time, and the database reads it through every later version's migration.

## How a migration runs

A migration **never rewrites your data**. Instead, each device reads changes made under an older version through the migration, and merges them with the changes made under the new version as usual. This is what lets devices on different versions keep working together: when they sync, a change from a device still on an old version is translated on arrival, and nothing written at the same time is lost.

When a database moves to a new version, it translates the existing records while it opens. The `migrationProgress` event reports how far it has got. This takes time on large collections: see [Performance](../performance.md).

## When a migration function fails

If a function throws or gives a result of the wrong type, the record keeps the values it had before for that step's fields, and the database sends a `migrationFailed` event with the record's key and the message. Opening goes on.

- Fix the function, change `functionsBuild`, and open again: failed translations are tried again. `db.retryMigrations()` does the same on an open database.
- In **development mode**, a failing function makes opening fail with [`migrationFailed`](../generated/errors.md#migration-failed) instead, and the database stays on the version it had.

## Options

Options of `createDatabase`:

| Name | Type | Default | What it does |
|---|---|---|---|
| `schemas` | list of schema versions | none | Every schema version, oldest first. Instead of `collections`. |
| `migrations` | object, or URL in browsers | none | The custom functions by name: in Node, an object of functions; in browsers, the URL of a module that exports `migrations`. |
| `functionsBuild` | string | none | A version of your functions. Change it whenever a function changes: failed translations are tried again. |
| `development` | boolean | `false` | A failing function stops opening. Never in release builds. |
| `batchWrites` | whole number, at least 1 | `1000` | About how many changes one batch translates, each batch saved on its own. Lower it to use less memory and get `migrationProgress` more often; raise it to finish a large move sooner. |
| `on.migrationProgress`, `on.migrationFailed` | functions | none | Listeners for the events sent while opening. |

`db.addSchemaVersion(version)` moves an open database to the next version.

## Limits

- A migration cannot read or fill a counter, a set or an `object` field as a whole: move such data with ordinary writes.
- Each step reads only its own record. It cannot look at other records.
- A database moved to a newer version by a newer build of your app does not open in an older build: [`schemaTooOld`](../generated/errors.md#schema-too-old).

## Learn more

- [Glossary](../getting-started/glossary.md): the terms these pages use.
- [Migrations](../generated/spec/migrations.md): every rule, exactly.
- [Data model, section 9](../generated/spec/data-model.md#9-schema-changes): schema changes.
- [ADR 0010](https://github.com/cairndb/cairndb/blob/main/decisions/0010-migrations-translate-writes.md): why migrations translate changes instead of rewriting data.
