# site

The documentation site, built with [Docusaurus](https://docusaurus.io/). The workflow [`site.yml`](../.github/workflows/site.yml) puts it online at <https://cairndb.github.io/cairndb/> after each push to `main`.

```sh
pnpm --filter cairndb-site run build         # writes build/; a broken link or anchor fails it
pnpm --filter cairndb-site run start         # a local preview at http://localhost:4180
pnpm --filter cairndb-site run test:samples  # runs the code samples in Node
pnpm --filter cairndb-site run pictures      # draws the pictures again (the build does too)
```

Build `cairndb` and `@cairndb/react` first (`pnpm -r run build` does it in order); running the samples also needs the npm package's wasm build. `scripts/check.sh` runs both steps.

| Path | What it holds |
|---|---|
| [`STYLE.md`](STYLE.md) | How pages are written: the page template, the words, the example app, the samples. Read it before writing a page. |
| [`docs/`](docs/) | The pages, in Markdown. The sidebar is [`sidebars.ts`](sidebars.ts). |
| [`samples/`](samples/) | Every code sample on the site: `run/` runs in Node, `types/` is type-checked. |
| [`pictures/`](pictures/) | The program that draws the pictures in `docs/img/` (`draw.ts`, with the shapes in `kit.ts`), and the encoder of the recordings (`encode.py`, needs Python with Pillow). |
| [`errors.md`](errors.md) | The errors page: every error, what causes it and how to fix it. Errors link to its sections (`errors#invalid-value`); a test of the npm package checks that it has a section, the name and the hint of every error. The site shows it at `/errors`. |
| [`scripts/generate.ts`](scripts/generate.ts) | Copies `errors.md`, the phase 1 specification and the benchmark results into `docs/generated/` (not committed) before each build. |
| [`scripts/run-samples.ts`](scripts/run-samples.ts) | Runs the samples in `samples/run/`. |
| [`src/remark/include-code.ts`](src/remark/include-code.ts) | Fills the pages' code blocks from the samples and from the README's quickstart. |
| [`src/remark/inline-pictures.ts`](src/remark/inline-pictures.ts) | Puts the pictures into the pages themselves, so that they follow the light and dark switch. |
| [`src/theme/MDXComponents.tsx`](src/theme/MDXComponents.tsx) | Turns `<tabs>` and `<tab>` in a page into tabs. |
