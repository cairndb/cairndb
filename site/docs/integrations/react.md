---
title: React
---

# React

`@cairndb/react` gives you React hooks for live queries: a component that uses one renders again when, and only when, its result changes, whether the change was made in this tab or another.

```sh
npm install @cairndb/react@alpha cairndb@alpha
```

It needs React 19. The packages are not on npm yet: see the [quickstart](../getting-started/quickstart.md#install).

## Set up the hooks

```tsx file=samples/types/react.tsx region=setup
```

`createHooks` makes a provider and hooks typed by your database: collection names are checked, and records have their fields. Open the database **once, outside any component**: a component that renders again must not open it again.

```tsx file=samples/types/react.tsx region=provider
```

`database` takes the database, or the promise `createDatabase` returns; the hooks report `loading` until it opens.

## Show a live query

```tsx file=samples/types/react.tsx region=query
```

Each live hook returns `{ status, data, error }`: `status` is `"loading"`, `"ready"` (with `data`) or `"error"` (with `error`). Write with the database from `useDatabase()`, which is `undefined` while it opens.

## Show one record or a count

```tsx file=samples/types/react.tsx region=record
```

## Show and resolve a conflict

```tsx file=samples/types/react.tsx region=conflicts
```

`useConflicts` gives a record's open conflicts with `resolve` and `resolveDelete`. It renders again only when the conflicts change, not on every change to the record.

## Use Suspense

```tsx file=samples/types/react.tsx region=suspense
```

With `{ suspense: true }`, a hook suspends until its first result and throws errors to the nearest error boundary, so `status` is always `"ready"`. Use the same setting in every render of a component.

## Options

| Name | Type | Default | What it does |
|---|---|---|---|
| `database` (provider prop) | database, promise of one, or `undefined` | (required) | The database the hooks below read. `undefined` on the server. |
| `suspense` (hook option) | boolean | `false` | Suspend until the first result, and throw errors to the nearest error boundary. |

## The hooks

| Hook | Gives |
|---|---|
| `useQuery(collection, query?, options?)` | The records of a live `find`. |
| `useRecord(collection, key, options?)` | One record by its key, or `undefined`. |
| `useCount(collection, query?, options?)` | How many records match. |
| `useConflicts(collection, key, options?)` | A record's open conflicts, with `resolve` and `resolveDelete`, or `undefined`. |
| `useDatabase()` | The database, for writes; `undefined` while it opens and on the server. |

- **Renders.** A record that did not change keeps its object from the result before, so rows wrapped in `memo` skip it.
- **Sharing.** Components that ask for the same query of the same database share one live query. A query is told apart by its contents, so writing it as an object literal in the component is fine.
- **Several databases.** Each `createHooks()` call makes its own React context: make one set per database.

## Server rendering

On the server there is no database: give the provider `database={undefined}`. The hooks report `loading` and `useDatabase` gives `undefined`, and the browser's first render starts from the same, so hydration matches. A hook with Suspense throws on the server, so React shows the Suspense fallback there and renders that part in the browser.

## Limits

- The hooks run where `cairndb` runs: see [Web](../platforms/web.md).
- React Native is planned (see the [roadmap](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md)).

## Learn more

- [Glossary](../getting-started/glossary.md): the terms these pages use.
- [Live queries](../core/live-queries.md)
- [A complete to-do app](https://github.com/cairndb/cairndb/tree/main/examples/react-todo) with a browser test.
