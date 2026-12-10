# readme

Runs the quickstart of the [root README](../../README.md) as written, so that the README never shows code that does not work.

- `scripts/extract.ts` takes the TypeScript and React blocks of the README's "Quickstart" section into `generated/` (not committed), unchanged.
- `pnpm run build` type-checks them against the built packages and builds a page that runs them.
- `pnpm run test:node` runs the TypeScript blocks in Node and checks that the live query printed exactly the product low on stock.
- The "Resolve a conflict" block finds no conflict on one device, so its loop body is type-checked but does not run.
- `pnpm run test:browser` opens the page in headless Chromium, Firefox and WebKit and checks that it runs without an error, that the live query logged the product low on stock, and that the React list shows it. Playwright's WebKit on Windows skips it: its OPFS does not work, and the quickstart keeps its database there.

`scripts/check.sh` runs all three after building the packages.
