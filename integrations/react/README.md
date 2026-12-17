# @cairndb/react (npm package)

React hooks for CairnDB: live queries that re-render a component when, and only when, their result changes.

- **State:** alpha (`0.1.0-alpha.1`), **not published on npm yet**. Once it is, install it with `npm install @cairndb/react@alpha cairndb@alpha`; until then, build it from this repository (see "Build and test" below), run `npm pack` in its folder, and install the `.tgz` file in your app with `npm install <path to the .tgz>`.
- **Needs:** React 19 and the [`cairndb`](https://github.com/cairndb/cairndb/tree/main/bindings/js) package (both peer dependencies).
- **Runs in:** the browsers `cairndb` runs in. On the server there is no database: the hooks give `loading` (see "Server rendering" below).

## Use

The [quickstart](https://github.com/cairndb/cairndb#use-it-in-react) in the repository's README shows the hooks at work, and a test runs it as written in three browsers. A complete [to-do app](https://github.com/cairndb/cairndb/tree/main/examples/react-todo) has its own browser test. The examples of the documentation's React page are in [`site/samples/types/react.tsx`](https://github.com/cairndb/cairndb/blob/main/site/samples/types/react.tsx), which the site's build type-checks.

In short: `createHooks<typeof db>()`, where `db` is the opened database (for the promise `p` that `createDatabase` returns, `createHooks<Awaited<typeof p>>()`), makes a provider and hooks typed by your database; open the database once, outside any component, and give it (or the promise `createDatabase` returns) to the provider; then call the hooks in components below it.

`CollectionRecord<DB, N>` is the type of one record of collection `N` as the hooks give it, for example for the prop of a row component: `type Todo = CollectionRecord<typeof db, "todos">`.

The package also exports a provider and hooks made with no types (`CairnDBProvider`, `useQuery` and so on) for apps that do not need them. Each `createHooks()` call makes its own React context, so an app with several databases makes one set for each.

## The hooks

| Hook | Gives |
|---|---|
| `useQuery(collection, query?, options?)` | the records of a live `find` ([`spec/query.md`](https://github.com/cairndb/cairndb/blob/main/spec/query.md)) |
| `useRecord(collection, key, options?)` | one record by its key, or `undefined` |
| `useCount(collection, query?, options?)` | how many records match |
| `useConflicts(collection, key, options?)` | a record's open conflicts, with `resolve` and `resolveDelete`, or `undefined` |
| `useDatabase()` | the database for writes, or `undefined` while it opens and on the server |

- **Results.** Each live hook returns `{ status, data, error }`: `status` is `"loading"`, `"ready"` (with `data`) or `"error"` (with `error`, when the query is not valid or the database failed to open). A failed live query has ended; once no component uses it, the next one to mount starts it again (or `retry` starts it sooner). With Suspense, the query is stopped about a second after its error reaches the error boundary; a "Try again" sooner shows the same error.
- **Renders.** A component renders again only when its result changes. A record that did not change keeps its object from the result before, so rows wrapped in `memo` skip it. `useConflicts` ignores changes to the record that leave its conflicts as they were.
- **Sharing.** Components that ask for the same query of the same database, through hooks from the same `createHooks` call, share one live query. It starts when the first of them mounts and stops when the last one unmounts. A query is told apart by its contents, so an object literal written in the component is fine. `useRecord` and `useConflicts` on the same record share one too.
- **Opening.** `database` takes the database or the promise `createDatabase` returns; the hooks are `loading` until it opens. Make the promise once, outside rendering: a new promise is a new database.
- **Suspense.** With `{ suspense: true }` a hook suspends until its first result, and throws errors to the nearest error boundary; its `status` is then always `"ready"`. Use it the same way in every render of a component.
- **Server rendering.** Give the provider no database on the server (`database={undefined}`). The hooks give `loading`, except `useRecord` and `useConflicts` given no key (`undefined`), which give `ready` with `undefined` everywhere; `useDatabase` gives `undefined`. Hydration in the browser starts from the same, so it matches. A hook with Suspense throws on the server: React shows the Suspense fallback there and renders that part in the browser.
- **Options.** `createHooks({ keepUnused })` sets how long a live query no component has subscribed to yet is kept, in milliseconds (default `10000`, from `1000`): one started for a render React then dropped, or for Suspense (counted from its first result). A query still stops as soon as the last component using it unmounts. Each hook also takes `enabled` (`false` starts nothing and gives `loading`; not with Suspense) and `retry: { times, delay? }` (start a failed query again up to `times` more times, `delay` milliseconds apart, default `1000`, before giving the error; it helps only with failures that can pass). Values out of range throw `RangeError`. See the [React page](https://github.com/cairndb/cairndb/blob/main/site/docs/integrations/react.md#options).
- **Concurrent rendering.** The hooks read their results through `useSyncExternalStore`, so one render never shows two results of the same query.

## Build and test

- `pnpm --filter @cairndb/react build` writes `dist/`. Build `cairndb` first.
- `pnpm --filter @cairndb/react test` runs `test/**/*.test.ts` in Node: the live-query cache, server rendering, the options, and the types (checked by `pnpm run typecheck`).
- `pnpm --filter @cairndb/react run build:browser-test`, then `pnpm --filter @cairndb/react run test:browser`, runs the hooks with React Testing Library in headless Chromium, Firefox and WebKit ([`playwright.config.ts`](https://github.com/cairndb/cairndb/blob/main/integrations/react/playwright.config.ts)). It needs the wasm build of `cairndb`.
- An example app: [`examples/react-todo`](https://github.com/cairndb/cairndb/tree/main/examples/react-todo).
