---
title: Export and import
description: Write records as text that other programs can read, and read such text into a database.
---

# Export and import

An **export** writes a database's records as text that other programs can read. An **import** reads such text into a database. Use them to move data between databases and apps, or to let people take their data with them.

:::warning An export is not a backup

It holds each record's current values, not its history, its conflicts, the [changes set aside](#export-work-that-was-set-aside) or its [attachments](../attachments.md). A database imported from it is a new start. Backup is [planned](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md); in Node, you can [copy the closed file](copied-databases.md).

:::

The examples on this page use this database:

```ts file=samples/run/export-import.ts region=open
```

## Export records

```ts file=samples/run/export-import.ts region=export-text
```

`export()` gives a stream of text in **JSON Lines** form, one JSON object per line. The first line is a header with the database name and schema version. Then comes one line per record, with its key and its values. Integers and dates are written as exact whole numbers, counters as decimal strings (`"12.50"`), and bytes as base64.

An export is plain text, also when the database is [encrypted](../encryption-at-rest.md).

## Export to a file (Node)

```ts file=samples/run/export-import.ts region=export-file
```

In Node, the whole export is made in memory first. In browsers, the stream gives the text in pieces as the database writes it.

## Import records

```ts file=samples/run/export-import.ts region=import
```

`import` takes a string, bytes, a `Blob`, a stream or an async iterable, such as a Node file stream. It inserts each record into the collection of the same name, and reports how many it inserted (`records`), replaced (`replaced`) and skipped (`skipped`).

- **All or nothing.** If any line fails, nothing is stored, and the error message names the line.
- **Fields are matched by name**, so the importing database's schema may differ, as long as each record fits it.

## Import into a database that holds the records

```ts file=samples/run/export-import.ts region=on-existing
```

`onExisting` says what happens to a record whose key the database already holds:

| `onExisting` | The record |
|---|---|
| `"fail"` (the default) | makes the import fail with [`exists`](../generated/errors.md#exists) |
| `"skip"` | is left as it is; its line is not checked against the schema |
| `"replace"` | is changed to show the line's values; a field the line leaves out gets its default, or no value |

`"replace"` writes ordinary changes, which stay in the record's [history](records.md#read-a-records-history) and [sync](../sync.md) like any others. It sets the fields that differ, adds the difference to each counter, and adds and removes set values. So an amount that another device adds to a counter at the same time is kept on top of the imported value. A field in [conflict](conflicts.md) is set too, which closes the conflict; an open delete conflict stays open.

A key given twice in one import meets, the second time, the record the first line wrote.

## Export conflicts too

With `conflicts: true`, the line of each record in [conflict](conflicts.md) also shows the conflict, for a program that lists or checks them:

```json
{"collection":"notes","conflicts":{"delete":false,"fields":{"title":{"base":"Hello","versions":["Hi","Hey"]}}},"key":"n2","values":{"title":"Hey"}}
```

`fields` holds each field in conflict by its path, with its `base` and its `versions`, oldest first; `delete` is `true` when the record has a delete conflict. A value that is absent is written as `null`. An import ignores conflicts: the imported records have none.

## Export work that was set aside

When a [device is removed](../sync/devices.md#remove-a-device), the other devices can set aside changes it made, and changes that depend on them. The records then do not show those changes, and neither does an export. The export says so: `report` of its stream resolves to the number of `records` written and the number of transactions it left out, `setAside`. The header line has `setAside` too, when there are any.

```ts file=samples/run/export-import.ts region=set-aside
```

With `setAside: true`, the export has the records as they would be with those changes in. Use it when a thief removed the person's own devices, and what those devices wrote was set aside. It also has what a removed device wrote after its removal, so check the text before you import it. The database does not change, but it needs storage for the changes while the export runs.

`report` can count transactions with `setAside: true` too: changes made under another schema, changes that wait for others that have not arrived, and changes that stayed out when the database [started over](../sync/devices.md#start-over).

## Options

| Name | Type | Default | What it does |
|---|---|---|---|
| `collections` (of `export`) | list of names | every collection | The collections to export |
| `conflicts` (of `export`) | boolean | `false` | Adds each record's open conflicts to its line, as above |
| `setAside` (of `export`) | boolean | `false` | Writes the records with the changes that were set aside, as above |
| `onExisting` (of `import`) | `"fail"`, `"skip"` or `"replace"` | `"fail"` | What happens to a record the database already holds, as above |
| `maxLineBytes` (of `import`) | number of bytes, 1 to 64 MiB | 4 MiB | The longest line the import reads. It bounds the memory an import needs, up to about 20 times this size (80 MiB at the default), since the input may come from anyone. Raise it only for input you trust |

## Large imports

`import` reads its input a piece at a time, so a large file is never in memory whole. An input larger than 1 MiB waits in the database until its end has come, and the records show only then. The database answers other calls meanwhile, except during the final step, which stores the records.

- **Disk space.** While it runs, the database file grows by the input's size, besides the records it stores. A database made by CairnDB gives the space back afterwards; a file made by an older version keeps it for later changes. A full disk fails the import with [`storageFull`](../generated/errors.md#storage-full), and nothing is stored. For a database in memory, the waiting input is in memory too.
- **Traces.** The waiting input can stay in the file's free space until it is written over. Import data you must not leave behind into an [encrypted database](../encryption-at-rest.md).
- **Sync.** Other devices receive a large import as several transactions, so one may hold part of it for a while.

## Limits

- An input that is not an export of collections the schema has fails with [`invalidValue`](../generated/errors.md#invalid-value). An export in a newer format fails with [`formatTooNew`](../generated/errors.md#format-too-new).
- With `"replace"`, a line that leaves out a `required` field with no default fails with [`required`](../generated/errors.md#required), and a counter whose total on this device would leave 64 bits fails with [`counterOverflow`](../generated/errors.md#counter-overflow).
- A line longer than `maxLineBytes`, or holding more than one value for each 16 bytes of it (262,144 by default), fails with `invalidValue`. Large records can pass the default, because bytes grow by a third in base64; so can very many small values, long strings of control characters, or a large field in conflict. Give such an import a higher `maxLineBytes`.
- One record that alone is over the size limit of a [transaction](transactions.md#limits) (4 MiB less 64 bytes once encoded) fails the import with `invalidValue`. The import as a whole can be any size.

## Learn more

- [Glossary](../getting-started/glossary.md)
- [Data model specification, section 12](../generated/spec/data-model.md#12-export-and-import): the format, exactly.
