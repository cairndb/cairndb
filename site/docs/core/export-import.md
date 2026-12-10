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

An import is one transaction: if any line fails, nothing is stored, and the error message names the line.

## Options

| Name | Type | Default | What it does |
|---|---|---|---|
| `collections` (of `export`) | list of names | every collection | The collections to export. |

## Limits

- An export is **not a backup**. It holds each record's current values, not its history, conflicts or changes, so a database imported from it is a new start. A field in conflict is exported with the value it shows. Backup is planned (see the [roadmap](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md)).
- Imported records are new records of the importing device. A key the database already holds fails the import with [`exists`](../generated/errors.md#exists).
- An input that is not an export of collections the schema has fails with [`invalidValue`](../generated/errors.md#invalid-value); an export in a newer format fails with [`formatTooNew`](../generated/errors.md#format-too-new).
- In the alpha, an import reads its whole input into memory before it writes, so very large imports need the memory to hold them. In Node, an export is also made in memory in full.
- An import is one transaction, so its records in collections that sync (every collection but [local-only](local-only.md) ones) may take at most 4 MiB less 64 bytes (4,194,240 bytes) once CairnDB has encoded them. A larger import fails with [`invalidValue`](../generated/errors.md#invalid-value) and stores nothing: split the export's record lines into several inputs, each with the header line, and import them one after another. Each input is then a transaction of its own, so the import as a whole is no longer all or nothing: if one input fails, the inputs before it stay stored, and importing them again fails with `exists`. Fix the failing input and import it and the ones after it.

## Learn more

- [Glossary](../getting-started/glossary.md): the terms these pages use.
- [Data model, section 12](../generated/spec/data-model.md#12-export-and-import): the format, exactly.
