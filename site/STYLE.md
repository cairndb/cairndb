# How the documentation is written

Rules for every page of the site, so that the pages read as one guide. Follow them when you add or change a page.

## Voice

- Write for a developer who has never used CairnDB. Explain every term the first time a page uses it, in one plain sentence ("A collection is a group of records of the same kind, like a table."). Every term is in the [glossary](docs/getting-started/glossary.md), which each feature page links under "Learn more". A new term goes into the glossary first.
- Short sentences. Active voice. Speak to the reader as "you".
- Use only the glossary's words, in its senses: **record**, **field**, **change** (what is stored), **write** (the method call that stores it), **collection**, **device**, **merge rule**, **conflict**. Internal words (write id, transaction log, CBOR, hybrid clock, derive, quarantine) belong on reference pages only; if another page needs one, explain it where it is used.
- Headings are tasks or plain nouns: "Query records", "Listen to changes", "Options", "Limits". Not "Advanced usage".
- Be plain about limits. Say what is not supported yet, and what fails and how.
- Features that are not built (sync, encryption, attachments, shared spaces, other platforms) appear only as **planned**, with a link to the [roadmap](../ROADMAP.md). Never describe them as available. Never name other products.
- CairnDB is a library: describe its API, its options and their defaults. Do not tell apps what screens to show.

## One example app

Every page uses the same small **shop** app, so readers meet the same names everywhere:

- `products`: `id`, `name`, `price` (number), `stock` (counter), `tags` (set of strings), `category`.
- `orders`: `id`, `product`, `amount`.
- `customers`, for schema changes: `id`, `name`, later `first` and `last`.
- Two devices are called `laptop` and `phone` (or `till1` and `till2` in tests).

## Page template

Every feature page has these parts, in this order. Leave out a part that has nothing to say; do not change the order.

1. **Title**: the feature, as a plain noun ("Live queries").
2. **What and why**: one to three sentences: what it is, and why you would use it.
3. **The common task first**: a heading that names it ("Run a live query"), a short complete example, then the explanation. Code first, words after.
4. **More tasks**: one heading per task, each with its example.
5. **Options**: a table with the columns *Name*, *Type*, *Default*, *What it does*. Say when to change an option from its default.
6. **Limits**: what is not supported yet, and what can go wrong (errors by name, linked to the errors page).
7. **Learn more**: the spec sections and the related pages.

## Code samples

Every sample is a file that a test compiles or runs, so a sample cannot rot. Pages never hold code written by hand; the one exception is a one-line shell command, such as `npm install cairndb@alpha`.

- Samples live in [`samples/`](samples/). `samples/run/` files run in Node (`pnpm --filter cairndb-site run test:samples`), each in a new empty folder; they check their own results with `assert` on lines that end in `// hide`, which pages leave out. `samples/types/` files are only type-checked (by the build), for code that needs a browser or React.
- A page takes a sample with an empty code block: ` ```ts file=samples/run/queries.ts region=find ` and a closing fence. `region` names the lines between `// #region find` and `// #endregion find`. The quickstart takes its blocks from the root README with `readme="<heading>"`. See [`src/remark/include-code.ts`](src/remark/include-code.ts).
- Keep each region small and complete enough to copy: imports and the database it uses, unless the page showed them just above.
- Comments in samples say what a line does or prints (`// 7n: both sales count`), in lower case, without a full stop.
- Same code style as the repository (Biome formats it).
- Configuration for other programs (a proxy, Docker Compose) cannot run in the site's tests. It lives as files beside the code it serves (the relay's are in `relay/server/program/deploy/`), is included the same way, and the page says how it was checked.

## Pages from elsewhere

The errors page and the specification are copied in at build time from `site/errors.md` and `spec/` by [`scripts/generate.ts`](scripts/generate.ts). Edit those files, not the copies.
