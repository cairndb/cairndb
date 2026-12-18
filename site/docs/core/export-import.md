---
title: Export and import
---

# Export and import

An **export** writes the records of a database, or of the collections you choose, as text that other programs can read. An **import** reads such text into a database. Use them to move data between databases and apps, or to let people take their data with them.

The examples on this page use this database:

```ts file=samples/run/export-import.ts region=open
```

## Export records

```ts file=samples/run/export-import.ts region=export-text
```

`export()` gives a stream of text in **JSON Lines** form: one JSON object per line. The first line is a header with the database name and schema version; then comes one line per record, with its key and its values. Integers and dates are written as exact whole numbers, counters as decimal strings (`"12.50"`), and bytes as base64.

## Export to a file (Node)

```ts file=samples/run/export-import.ts region=export-file
```

In Node, the database writes the whole export first, then the stream gives it, so it needs memory for the whole text. In browsers, the stream gives the text in pieces as the database writes it.

## Import records

```ts file=samples/run/export-import.ts region=import
```

`import` takes the text as a string, bytes, a `Blob`, a stream or an async iterable (such as a Node file stream). It inserts each record into the collection of the same name, checked like any insert, and reports how many it inserted. Fields are matched by name, so the importing database's schema may differ, as long as each record fits it.

An import is all or nothing: if any line fails, nothing is stored, and the error message names the line.

## Options

| Name | Type | Default | What it does |
|---|---|---|---|
| `collections` (of `export`) | list of names | every collection | The collections to export. |
| `conflicts` (of `export`) | boolean | `false` | Adds the open [conflicts](conflicts.md) of each record in conflict to its line, under `conflicts`, with two members: `fields`, each field in conflict by its path (`address.city` for a field in a nested object) with its `base` and its `versions` (their values, oldest write first), and `delete`, `true` when the record has a delete conflict. A value that is absent, such as a `base` when there was none, is written as `null`. Lines of records not in conflict have no `conflicts`. Use it to show or check conflicts in another program. The format stays the same, and an import ignores them: the imported records have no conflicts. |

With `conflicts: true`, a record whose `title` two devices changed at once is written as:

```
{"collection":"notes","conflicts":{"delete":false,"fields":{"title":{"base":"Hello","versions":["Hi","Hey"]}}},"key":"n2","values":{"title":"Hey"}}
```

## Limits

- An export is **not a backup**. It holds each record's current values, not its history or changes, so a database imported from it is a new start. A field in conflict is exported with the value it shows; with `conflicts: true` its conflict is written too, but an import does not bring it back. Backup is planned (see the [roadmap](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md)).
- Imported records are new records of the importing device. A key the database already holds fails the import with [`exists`](../generated/errors.md#exists).
- An input that is not an export of collections the schema has fails with [`invalidValue`](../generated/errors.md#invalid-value); an export in a newer format fails with [`formatTooNew`](../generated/errors.md#format-too-new).
- In the alpha, an import reads its whole input into memory before it writes, so very large imports need the memory to hold them. In Node, an export is also made in memory in full.
- An import of any size is stored in as many transactions as the size limit of a transaction needs (4 MiB less 64 bytes once CairnDB has encoded them), all committed together. One record whose encoding alone is over that limit fails the import with [`invalidValue`](../generated/errors.md#invalid-value) and stores nothing.
- Other devices receive a large import as several transactions, so a device that takes them in may hold part of the import for a while before the rest arrives.

## Learn more

- [Glossary](../getting-started/glossary.md): the terms these pages use.
- [Data model, section 12](../generated/spec/data-model.md#12-export-and-import): the format, exactly.
