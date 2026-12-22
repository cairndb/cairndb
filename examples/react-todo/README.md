# react-todo

A to-do list in React that keeps its items in CairnDB, in the browser. It shows the `@cairndb/react` hooks: `useQuery` for the list, `useCount` for the items left, and `useDatabase` for writes.

- The items are stored in the browser's origin private file system, so they survive a reload.
- Open the page in two tabs: a change in one shows at once in the other.
- Only what changed renders again: ticking one item re-renders that item and the count, not the rest of the list.

## Run it

From the repository root, build the packages first (the wasm build needs the Rust toolchain; see [`bindings/js/README.md`](../../bindings/js/README.md)):

```sh
pnpm --filter cairndb run build:wasm
pnpm --filter cairndb --filter @cairndb/react build
pnpm --filter cairndb-example-react-todo dev
```

Then open the address Vite prints. `pnpm --filter cairndb-example-react-todo build` writes the app to `dist/`, and `pnpm --filter cairndb-example-react-todo test:browser` then uses it as a person would (add, tick, delete, reload) in headless Chromium, Firefox and WebKit.

`scripts/record.ts` records the built app in two tabs, for the documentation's page [Web](../../site/docs/platforms/web.md).
