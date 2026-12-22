# @cairndb/react (npm package)

React hooks for CairnDB: live queries that re-render a component when, and only when, their result changes.

- **State:** alpha (`0.1.0-alpha.1`), **not published on npm yet**. Once it is, install it with `npm install @cairndb/react@alpha cairndb@alpha`; until then, build it from this repository (see "Build and test" below), run `npm pack` in its folder, and install the `.tgz` file in your app with `npm install <path to the .tgz>`.
- **Needs:** React 19 and the [`cairndb`](https://github.com/cairndb/cairndb/tree/main/bindings/js) package (both peer dependencies).
- **Runs in:** the browsers `cairndb` runs in. On the server there is no database: the hooks give `loading` (see "Server rendering" below).

## Use

The [quickstart](https://github.com/cairndb/cairndb#use-it-in-react) in the repository's README shows the hooks at work, and a test runs it as written in three browsers. A complete [to-do app](https://github.com/cairndb/cairndb/tree/main/examples/react-todo) has its own browser test. The examples of the documentation's React page are in [`site/samples/types/react.tsx`](https://github.com/cairndb/cairndb/blob/main/site/samples/types/react.tsx), which the site's build type-checks.

In short:

1. Open the database once, outside any component.
2. Call `createHooks<typeof db>()`, which makes a provider and hooks typed by your database. (For the promise `p` that `createDatabase` returns: `createHooks<Awaited<typeof p>>()`.)
3. Give the database, or the promise, to the provider, and call the hooks in components below it.

`CollectionRecord<typeof db, "todos">` is the type of one record as the hooks give it, for example for the prop of a row component. Apps that do not need types can import a ready-made provider and hooks (`CairnDBProvider`, `useQuery` and so on).

The [React page](https://github.com/cairndb/cairndb/blob/main/site/docs/integrations/react.md) of the documentation covers every hook and option.

## The hooks

| Hook | Gives |
|---|---|
| `useQuery(collection, query?, options?)` | the records of a live `find` ([`spec/query.md`](https://github.com/cairndb/cairndb/blob/main/spec/query.md)) |
| `useRecord(collection, key, options?)` | one record by its key, or `undefined` |
| `useCount(collection, query?, options?)` | how many records match |
| `useConflicts(collection, key, options?)` | a record's open conflicts, with `resolve` and `resolveDelete`, or `undefined` |
| `useDatabase()` | the database for writes, or `undefined` while it opens and on the server |

- **Results.** Each live hook returns `{ status, data, error }`, where `status` is `"loading"`, `"ready"` or `"error"`.
- **Renders.** A component renders again only when its result changes. A record that did not change keeps its object, so rows wrapped in `memo` skip it. One render never shows two results of the same query (`useSyncExternalStore`).
- **Sharing.** Components that ask for the same query share one live query, which stops when the last of them unmounts. An object literal written in the component is fine.
- **Suspense.** With `{ suspense: true }` a hook suspends until its first result, and throws errors to the nearest error boundary.
- **Server rendering.** Give the provider `database={undefined}` on the server: the hooks give `loading`, and hydration matches.
- **Options.** `keepUnused`, `enabled` and `retry` are on the [React page](https://github.com/cairndb/cairndb/blob/main/site/docs/integrations/react.md#options).

## Build and test

- `pnpm --filter @cairndb/react build` writes `dist/`. Build `cairndb` first.
- `pnpm --filter @cairndb/react test` runs `test/**/*.test.ts` in Node: the live-query cache, server rendering, the options, and the types (checked by `pnpm run typecheck`).
- `pnpm --filter @cairndb/react run build:browser-test`, then `pnpm --filter @cairndb/react run test:browser`, runs the hooks with React Testing Library in headless Chromium, Firefox and WebKit ([`playwright.config.ts`](https://github.com/cairndb/cairndb/blob/main/integrations/react/playwright.config.ts)). It needs the wasm build of `cairndb`.
- An example app: [`examples/react-todo`](https://github.com/cairndb/cairndb/tree/main/examples/react-todo).
