# readme

Runs the quickstart of the [root README](../../README.md) as written, so that the README never shows code that does not work.

- `scripts/extract.ts` takes the TypeScript and React blocks of the README's "Quickstart" section into `generated/` (not committed), unchanged.
- `pnpm run build` type-checks them against the built packages and builds a page that runs them.
- `pnpm run test:node` runs the TypeScript blocks in Node and checks that the live query printed exactly the product low on stock, and that the "Resolve a conflict" block found its conflict and left none on the other device.
- `pnpm run test:browser` opens the page in headless Chromium, Firefox and WebKit and checks that it runs without an error, that the live query logged the product low on stock, that the conflict was found and resolved, and that the React list shows the product. Playwright's WebKit on Windows skips it: its OPFS does not work, and the quickstart keeps its database there.

`scripts/check.sh` runs all three after building the packages.
