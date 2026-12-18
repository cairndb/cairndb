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

`import` takes the text as a string, bytes, a `Blob`, a stream or an async iterable (such as a Node file stream). It inserts each record into the collection of the same name, checked like any insert, and reports how many records it inserted (`records`), replaced (`replaced`) and skipped (`skipped`). Fields are matched by name, so the importing database's schema may differ, as long as each record fits it.

An import is all or nothing: if any line fails, nothing is stored, and the error message names the line.

`import` reads its input a piece at a time, so a large file or stream never sits in memory whole. An input larger than one piece (1 MiB) waits in the database until its end has come, then is imported as one, and the records show only then. The database answers other calls meanwhile. For a database kept in a file, the waiting input is in the file, which grows by the input's size while the import runs. A database made by CairnDB gives the space back after the import; a file made by an older version keeps it for later changes. Dropping the waiting input is not erasure: it can stay in the file's free space until it is written over, so import data you must not leave behind into an [encrypted database](../encryption-at-rest.md). For a database kept in memory (in Node, one opened without a `path`; in a browser, one opened with `storage: "memory"`), the waiting input is in memory too. The final step, which stores the records, makes other calls wait until it ends.

## Import into a database that holds the records

```ts file=samples/run/export-import.ts region=on-existing
```

By default, a record whose key the database already holds fails the import with [`exists`](../generated/errors.md#exists). The `onExisting` option chooses otherwise:

- `"skip"` leaves the record as it is. Its line is not checked against the schema. The report counts it under `skipped`.
- `"replace"` makes the record show the line's values, as if the line were inserted: a field the line leaves out gets its default, or no value. The import does this with ordinary changes of this device, which stay in the record's [history](records.md#read-a-records-history): it sets the fields whose values differ, adds the difference to each counter, and adds and removes set values. A field in [conflict](conflicts.md) is set too, which closes the conflict. A record that already shows the line's values gets no change, but the report still counts it under `replaced`. Once sync comes (planned: see the [roadmap](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md)), these changes reach other devices like any others, so an amount that another device adds to a counter at the same time is kept on top of the imported value.

A key given twice in one import meets, the second time, the record the first line wrote: by default the import fails, and with `"skip"` or `"replace"` the second line is skipped or replaces the first.

## Options

| Name | Type | Default | What it does |
|---|---|---|---|
| `collections` (of `export`) | list of names | every collection | The collections to export. |
| `conflicts` (of `export`) | boolean | `false` | Adds the open [conflicts](conflicts.md) of each record in conflict to its line, under `conflicts`, with two members: `fields`, each field in conflict by its path (`address.city` for a field in a nested object) with its `base` and its `versions` (their values, oldest write first), and `delete`, `true` when the record has a delete conflict. A value that is absent, such as a `base` when there was none, is written as `null`. Lines of records not in conflict have no `conflicts`. Use it to show or check conflicts in another program. The format stays the same, and an import ignores them: the imported records have no conflicts. |
| `onExisting` (of `import`) | `"fail"`, `"skip"` or `"replace"` | `"fail"` | What a record whose key the database holds gets: the import fails, the record is left as it is, or it is made to show the line's values. Use `"skip"` to add only the records you do not have, and `"replace"` to bring records back to the export's values. |
| `maxLineBytes` (of `import`) | number of bytes, 1 to 64 MiB | 4 MiB | The longest line the import reads. It bounds the memory an import needs, up to about 20 times this size (80 MiB at the default), since the input may come from anyone. Raise it only to import records larger than the default allows, from input you trust. |

With `conflicts: true`, a record whose `title` two devices changed at once is written as:

```
{"collection":"notes","conflicts":{"delete":false,"fields":{"title":{"base":"Hello","versions":["Hi","Hey"]}}},"key":"n2","values":{"title":"Hey"}}
```

## Limits

- An export is **not a backup**. It holds each record's current values, not its history or changes, so a database imported from it is a new start. A field in conflict is exported with the value it shows; with `conflicts: true` its conflict is written too, but an import does not bring it back. Backup is planned (see the [roadmap](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md)).
- Imported records are new records of the importing device. A key the database already holds fails the import with [`exists`](../generated/errors.md#exists), unless `onExisting` says otherwise. A replaced record keeps its history, and an open delete conflict on it stays open.
- An input that is not an export of collections the schema has fails with [`invalidValue`](../generated/errors.md#invalid-value); an export in a newer format fails with [`formatTooNew`](../generated/errors.md#format-too-new).
- A line longer than `maxLineBytes` (4 MiB by default), or holding more than one value for each 16 bytes of it (262,144 by default), fails the import with [`invalidValue`](../generated/errors.md#invalid-value). A record close to the size limit of a transaction (below) can pass the default, since bytes are written in base64, a third larger; so can very many small values, long strings of control characters, or a large field in conflict exported with `conflicts: true`. Import such records, or a large one of a [local-only collection](local-only.md), with a higher `maxLineBytes`.
- With `"replace"`, a line that leaves out a `required` field with no default fails with [`required`](../generated/errors.md#required), and a counter whose total on this device would leave 64 bits fails with [`counterOverflow`](../generated/errors.md#counter-overflow). Nothing is stored.
- A large import makes the database file grow by the input's size while it runs, besides the records it stores. A full disk fails it with [`storageFull`](../generated/errors.md#storage-full), and nothing is stored.
- In Node, an export is made in memory in full.
- An import of any size is stored in as many transactions as the size limit of a transaction needs (4 MiB less 64 bytes once CairnDB has encoded them), all committed together. One record whose encoding alone is over that limit fails the import with [`invalidValue`](../generated/errors.md#invalid-value) and stores nothing.
- Once sync comes (planned: see the [roadmap](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md)), other devices receive a large import as several transactions, so a device that takes them in may hold part of the import for a while before the rest arrives.

## Learn more

- [Glossary](../getting-started/glossary.md): the terms these pages use.
- [Data model, section 12](../generated/spec/data-model.md#12-export-and-import): the format, exactly.
