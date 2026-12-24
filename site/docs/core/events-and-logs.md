---
title: Events and logs
description: Listen to what happens in a database, and log what it does.
---

# Events and logs

A database tells your app about things that happen without being asked, through **events**, and can send a **log** of what it does to a function you give. Use events to react (a slow query, a failed migration), and logs to see what the database did when something went wrong.

## Log what the database does

```ts file=samples/run/events-and-logs.ts region=log
```

Your `callback` gets each log entry as it happens: its `level`, the `database` name, an `event` word to filter on (such as `opened`, `committed`, `schemaMoved` or `imported`) and a `message` for people.

Log entries hold no record data: no keys and no values. Error messages can quote both, so entries leave them out, unless you set `recordData: true`. Turn that on only where your logs are as private as the database.

## Listen to events

```ts file=samples/run/events-and-logs.ts region=on
```

`db.on(event, listener)` adds a listener and returns a function that removes it. To catch the events sent while the database opens, give the listeners in `createDatabase`'s `on` option instead.

| Event | When | What it holds |
|---|---|---|
| `slowQuery` | In development mode, a query read the whole collection because no index serves it. A live query warns once, when it starts. In browsers, only the tab that made the query gets it. | `collection`, `fields`, `suggestedIndex`, `message` |
| `migrationProgress` | A move to a new schema version translated more records. | `version`, `translated`, `total` |
| `startOverProgress` | [Starting over](../sync/devices.md#start-over) has gone through more of the database. | `done`, `total` (transactions) |
| `migrationFailed` | A migration function failed on a record. | `version`, `collection`, `key`, `step` (the step's place in the version's `migrate` list, from 0), `write` (the change it failed on: its `device` and `number`), `message` |
| `ruleFailure` | A custom merge rule threw or returned a value of the wrong type. | `collection`, `key`, `field`, `rule`, `message` |
| `quarantine` | A move to a new schema version set aside changes made under another schema. | `version`, `transactions`, `own` |
| `attachmentDownloaded` | [Sync](../sync.md) downloaded the content of [attachments](../attachments.md). | `attachments`: for each, its `collection`, the record's `key` and the attachment's `id` |

In development mode, a `slowQuery` with no listener is printed with `console.warn`. The slow-query warnings of development mode can be turned on or off while the database is open, with `db.setQueryOptions` (see [Database](database.md#options)). Whether a failing migration function stops the database from opening is fixed when it opens.

## Options

The `log` option of `createDatabase`:

| Name | Type | Default | What it does |
|---|---|---|---|
| `callback` | function | (required) | Gets each entry. It must not throw. |
| `level` | `"error"`, `"warn"`, `"info"` or `"debug"` | `"info"` | The most detailed level wanted. `"debug"` adds every transaction. |
| `recordData` | boolean | `false` | Lets entries quote error messages, which can hold keys and values. |

## Limits

- In Node, opening a database blocks the thread, so `migrationProgress` events arrive once opening ends. In browsers they arrive while it opens.
- In browsers, the tab that holds the database decides which log entries are made: give every tab the same `level`.

## Learn more

- [Glossary](../getting-started/glossary.md): the terms these pages use.
- [Data model, section 13](../generated/spec/data-model.md#13-logging): logging.
