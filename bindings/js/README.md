# cairndb (npm package)

CairnDB for JavaScript and TypeScript: the npm package `cairndb`, a thin layer over the Rust core.

- **State:** placeholder. It exports only `VERSION` until the API arrives in phase 1. Not published.
- **Depends on:** nothing at run time. TypeScript and the Node types are for building only.
- **Build:** `pnpm --filter cairndb build` writes `dist/`.
- **Test:** `pnpm --filter cairndb test` runs `src/**/*.test.ts` with Node's own test runner (Node 22.18 or later runs TypeScript directly). Every check: `scripts/check.sh`.
