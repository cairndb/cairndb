---
title: Several databases
description: Open several databases at once, to keep data apart.
---

# Several databases

An app can open several databases at once, each under its own name. Use separate databases for data that should stay apart: each person's data on a shared computer, or work and personal data.

## Open several databases

```ts file=samples/run/several.ts region=several
```

Each database is independent: it has its own storage, its own device id, its own schema versions and its own [sync](../sync.md). A transaction, a query and a live query each work within one database.

If the data belongs together and only needs grouping, use several collections in one database instead: a [transaction](transactions.md) can then write to all of them at once.

## Limits

- A database is open in one place at a time. In Node, opening the same file twice, in one process or two, fails with [`databaseLocked`](../generated/errors.md#database-locked); close the first connection, or share it. In browsers, the tabs of one site share each open database.
- With the React hooks, make one set of hooks per database with `createHooks()`: see [React](../integrations/react.md).

## Learn more

- [Glossary](../getting-started/glossary.md): the terms these pages use.
- [Database](database.md)
- [Data model, section 2](../generated/spec/data-model.md#2-database)
