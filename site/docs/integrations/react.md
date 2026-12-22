---
title: React
description: React hooks for live queries, with components that render again only when their result changes.
---

# React

`@cairndb/react` gives you React hooks for [live queries](../core/live-queries.md). You say what a component shows, and it renders again when, and only when, that changes: from this component, another tab, or another device. There is no loading code to write, and no cache to keep in step.

```sh
npm install @cairndb/react@alpha cairndb@alpha
```

It needs React 19. The packages are not on npm yet: see the [quickstart](../getting-started/quickstart.md#1-install).

## Set up the hooks

```tsx file=samples/types/react.tsx region=setup
```

`createHooks` makes a provider and hooks typed by your database: collection names are checked, and records have their fields. Open the database **once, outside any component**, because a component that renders again must not open it again.

Then put the provider around your app:

```tsx file=samples/types/react.tsx region=provider
```

`database` takes the database, or the promise `createDatabase` returns. The hooks report `loading` until it opens. An app with several databases calls `createHooks()` once for each.

## Show a live query

```tsx file=samples/types/react.tsx region=query
```

Each live hook returns `{ status, data, error }`: `status` is `"loading"`, `"ready"` (with `data`) or `"error"` (with `error`). To write, take the database from `useDatabase()`, which is `undefined` while it opens.

- **Renders.** A component renders again only when its result changes. A record that did not change keeps its object from the result before, so rows wrapped in `memo` skip it.
- **Sharing.** Components that ask for the same query of the same database, through hooks from the same `createHooks` call, share one live query. It stops as soon as the last of them unmounts. A query is told apart by its contents, so writing it as an object literal in the component is fine.
- **Errors.** A failed live query has ended. Once no component uses it, the next component to mount starts it again; the `retry` [option](#options) starts it sooner. When the database closes, a live hook shows `status: "error"` with a `DatabaseClosedError`.

To type one record, for example the prop of a row component, use `CollectionRecord<Database, "collection">`, where `Database` is the type you gave `createHooks`:

```tsx file=samples/types/react.tsx region=row
```

## Show one record or a count

```tsx file=samples/types/react.tsx region=record
```

`useRecord` gives `undefined` when there is no record with that key. Given no key (`undefined`), `useRecord` and `useConflicts` give `ready` with `undefined` at once, so a component can call them before it knows which record to show.

## Show and resolve a conflict

```tsx file=samples/types/react.tsx region=conflicts
```

`useConflicts` gives a record's open conflicts with `resolve` and `resolveDelete`. It renders again only when the conflicts change, not on every change to the record.

## Use Suspense

```tsx file=samples/types/react.tsx region=suspense
```

With `{ suspense: true }`, a hook suspends until its first result and throws errors to the nearest error boundary, so `status` is always `"ready"`. Use the same setting in every render of a component. After the boundary shows an error, rendering the component again (for example from a "Try again" button) starts the query again, from about one second after the error; sooner, it shows the same error.

## Render on the server

On the server there is no database: give the provider `database={undefined}`. The hooks report `loading` (except `useRecord` and `useConflicts` given no key, which report `ready`), and `useDatabase` gives `undefined`. The browser's first render starts from the same, so hydration matches. A hook with Suspense throws on the server, so React shows the Suspense fallback there and renders that part in the browser.

## The hooks

| Hook | Gives |
|---|---|
| `useQuery(collection, query?, options?)` | The records of a live `find`. |
| `useRecord(collection, key, options?)` | One record by its key, or `undefined`. |
| `useCount(collection, query?, options?)` | How many records match. |
| `useConflicts(collection, key, options?)` | A record's open conflicts, with `resolve` and `resolveDelete`, or `undefined`. |
| `useDatabase()` | The database, for writes; `undefined` while it opens and on the server. |

## Options

| Name | Type | Default | What it does |
|---|---|---|---|
| `database` (provider prop) | database, promise of one, or `undefined` | (required) | The database the hooks below read. `undefined` on the server. |
| `keepUnused` (`createHooks` option) | number (ms), `1000` to `2147483647` | `10000` | How long a live query that no component has subscribed to yet is kept: one started for a render that React then dropped, or for a component that suspended (kept until its first result, then this long). Raise it if a suspended component can take longer than that to show after its result came. A query stops at once when the last component using it unmounts, whatever this says. |
| `suspense` (hook option) | boolean | `false` | Suspend until the first result, and throw errors to the nearest error boundary. |
| `enabled` (hook option) | boolean | `true` | `false` starts no live query: the hook gives `loading`. Use it while the component lacks what the query needs. Not with `suspense: true`: TypeScript refuses the pair, and the hook throws if it gets it. |
| `retry` (hook option) | `{ times, delay? }` | none | Start a failed live query again, up to `times` more times (`0` to `1000`), `delay` milliseconds (default `1000`) after each failure. |

An option out of its range throws `RangeError`.

**About `retry`.** Use it for failures that can pass, such as a storage error. An invalid query or a closed database fails every time, so a retry only shows the error later. Until a retry gives a result, or none is left, the hook keeps showing what it showed. A result counts the retries from zero again. Components that share a query share its retries: the first one's `retry` applies.

## Limits

- The hooks run where `cairndb` runs: see [Web](../platforms/web.md).
- React Native is planned (see the [roadmap](https://github.com/cairndb/cairndb/blob/main/ROADMAP.md)).

## Learn more

- [Glossary](../getting-started/glossary.md): the terms these pages use.
- [Live queries](../core/live-queries.md)
- [A complete to-do app](https://github.com/cairndb/cairndb/tree/main/examples/react-todo) with a browser test.
