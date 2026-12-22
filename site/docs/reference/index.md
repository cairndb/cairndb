---
title: Reference
description: The exact rules, errors, the specification, and the decisions behind it.
slug: /reference
---

# Reference

The exact rules behind the guides: the errors, and the specification every implementation of CairnDB follows.

## Lists

- [Errors](../generated/errors.md): every error, what causes it and how to fix it.
- [Database options](../core/database-options.md)
- [Sync options and status](../sync/options.md)
- [Relay options](../relay/options.md)

## Specification

The specification is written with MUST, SHOULD and MAY, and each rule that can be tested has a test case that every implementation runs. The documents are drafts until 1.0.

| Document | Covers |
|---|---|
| [Data model](../generated/spec/data-model.md) | databases, collections, schemas, records, keys, field types, deletion, history, schema changes, errors, upsert and bulk writes, export and import, logging |
| [Merge rules](../generated/spec/merge-rules.md) | what "at the same time" means, each merge rule, conflicts, resolving them, delete against edit |
| [Query format](../generated/spec/query.md) | conditions, comparing values, sorting, paging, counting, indexes, live queries |
| [Storage](../generated/spec/storage.md) | how a database is laid out in SQLite: the change log, value encoding, record tables, writing |
| [Migrations](../generated/spec/migrations.md) | transforming records when the schema changes |

The specification of encryption, the wire format and the relay protocol, and of the planned features such as shared spaces, is in the repository's [`spec/`](https://github.com/cairndb/cairndb/tree/main/spec) folder. The test cases are in [`spec/vectors/`](https://github.com/cairndb/cairndb/tree/main/spec/vectors).

## API

The JavaScript API is described in these guides and in the packages' own guides: [`cairndb`](https://github.com/cairndb/cairndb/blob/main/bindings/js/README.md) and [`@cairndb/react`](https://github.com/cairndb/cairndb/blob/main/integrations/react/README.md). The packages ship their TypeScript types, with a comment on every function and option. A generated API reference is planned.

## Decisions

Each important choice is recorded, with the options considered, as an architecture decision record (ADR) in [`decisions/`](https://github.com/cairndb/cairndb/tree/main/decisions).
