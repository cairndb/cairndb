---
title: Local-only collections
description: Keep the records of a collection on one device, out of sync.
---

# Local-only collections

A **local-only collection** keeps its records on the device that wrote them: they are never sent to other devices. Use one for data that belongs to one device, such as its settings, drafts, or a cache.

## Make a collection local-only

```ts file=samples/run/local-only.ts region=local
```

`local: true` in a collection's schema makes it local-only. Everything else works as in any collection: writes, queries, live queries, conflicts, history and transactions. One transaction may write to local-only and other collections; it is still stored whole or not at all.

When the database [syncs](../sync.md), a local-only collection's changes stay out of it, and its records never arrive from another device. A test with [`cairndb/testing`](testing.md) shows this too.

## Options

| Name | Type | Default | What it does |
|---|---|---|---|
| `local` | boolean | `false` | Keeps the collection's records on this device. |

## Limits

- `local` cannot change between schema versions: changing it fails with [`schemaChangeNotAllowed`](../generated/errors.md#schema-change-not-allowed). To move data between a local-only collection and another, add a new collection and copy the records with ordinary writes.
- [Exports](export-import.md) include local-only collections.
- [Attachments](../attachments.md) of a local-only collection stay on the device too.

## Learn more

- [Glossary](../getting-started/glossary.md): the terms these pages use.
- [Data model, section 3.1](../generated/spec/data-model.md#31-local-only-collections)
