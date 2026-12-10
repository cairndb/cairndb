---
title: Test your app
---

# Test your app

`cairndb/testing` gives your tests databases with a clock the test sets, and a `sync` function that exchanges changes between databases in the same process. With them, a test can show what happens when two devices change the same data apart, with no network.

## Write a test

```ts file=samples/run/testing.ts region=test
```

- `createTestDatabase` opens a database in memory. `device` gives it a letter: devices sort by it, so which change counts as "later" is the same in every run.
- `setTime(db, ms)` sets a test database's clock. It moves only when the test says so.
- `sync(a, b, ...)` exchanges changes between the databases until none lacks any, as devices that sync would.

The example uses Node's own test runner; any runner works.

## Options

The options of `createTestDatabase`, besides those of `createDatabase` (`collections`, `schemas`, `rules`, `migrations`, `functionsBuild`, `development`, `log`, `on`):

| Name | Type | Default | What it does |
|---|---|---|---|
| `device` | string | `"A"` | The device's letter. |
| `time` | number | `0` | The clock, in milliseconds since 1970. |
| `name` | string | `"test"` | The database name. |
| `path` | string | none | Node: the database file, with `storage: "file"`. |
| `storage` | `"memory"`, `"opfs"` or `"file"` | `"memory"` | Where the database lives. Use `"opfs"` in browsers, or `"file"` with `path` in Node, to test the storage too. |

## Limits

- Test databases use a random source that is not secure. Never use them in your app.
- `sync` is a test tool: it is not the sync between devices, which is planned.

## Learn more

- [Glossary](../getting-started/glossary.md): the terms these pages use.
- [Conflicts](conflicts.md): examples with two devices.
