---
title: Errors and hints
description: Catch errors by name, and find what caused them and how to fix them.
---

# Errors and hints

When something goes wrong, CairnDB rejects the call with an error that says what was wrong, where, and how to fix it. Every error has a **name** that is the same in every language CairnDB will support, so you can tell errors apart in code, and a page section that explains it.

## Catch an error

```ts file=samples/run/errors.ts region=catch
```

Every error is an instance of `CairnDBError`, and of a class for its name: `ExistsError`, `NotFoundError`, `InvalidValueError` and so on. Each carries:

| Property | What it holds |
|---|---|
| `code` | The error's name: `"exists"`, `"notFound"`, `"invalidValue"`. Use it, or the class, to tell errors apart. |
| `message` | What was wrong and where. It may quote keys and values. |
| `hint` | A short sentence on how to fix it, one per name. |
| `docsAnchor` | The error's section on the [errors page](../generated/errors.md): `errors#exists`. |

## The errors

The [errors page](../generated/errors.md) lists every error: what causes it and how to fix it. The ones you meet most:

| Name | When |
|---|---|
| [`invalidValue`](../generated/errors.md#invalid-value) | A value does not fit its field, or a write names a field or collection the schema does not have. |
| [`required`](../generated/errors.md#required) | A write leaves a required field without a value. |
| [`exists`](../generated/errors.md#exists) | An insert gives a key that is already there. |
| [`notFound`](../generated/errors.md#not-found) | A write names a record that does not exist. |
| [`invalidQuery`](../generated/errors.md#invalid-query) | A query has a wrong shape, field or value. |
| [`invalidSchema`](../generated/errors.md#invalid-schema) | A schema breaks a rule. |
| [`databaseLocked`](../generated/errors.md#database-locked) | The database is open elsewhere. |
| [`storageFull`](../generated/errors.md#storage-full) | The disk or storage quota is full. Nothing was written. |

## Limits

- Messages may hold keys and values, so [logs](events-and-logs.md) leave them out unless you turn `recordData` on.
- A live query's errors go to its error function, not to a promise: see [Live queries](live-queries.md#handle-errors).

## Learn more

- [Glossary](../getting-started/glossary.md): the terms these pages use.
- [Data model, section 10](../generated/spec/data-model.md#10-errors): errors, and the rules every language follows.
