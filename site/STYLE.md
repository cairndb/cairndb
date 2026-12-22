# How the documentation is written

Rules for every page of the site, so that the pages read as one guide. Follow them when you add or change a page.

## Voice

- Write for a developer who has never used CairnDB. Explain every term the first time a page uses it, in one plain sentence ("A collection is a group of records of the same kind, like a table."). Every term is in the [glossary](docs/getting-started/glossary.md), which each feature page links under "Learn more". A new term goes into the glossary first.
- Short sentences. Active voice. Speak to the reader as "you".
- Use only the glossary's words, in its senses: **record**, **field**, **change** (what is stored), **write** (the method call that stores it), **collection**, **device**, **merge rule**, **conflict**. Internal words (write id, transaction log, CBOR, hybrid clock, derive, quarantine) belong on reference pages only; if another page needs one, explain it where it is used.
- Headings are tasks or plain nouns: "Query records", "Listen to changes", "Options", "Limits". Not "Advanced usage".
- Be plain about limits. Say what is not supported yet, and what fails and how.
- Features that are not built (shared spaces, other platforms) appear only as **planned**, with a link to the [roadmap](../ROADMAP.md). Never describe them as available. Never name other products.
- One fact per sentence, and at most four lines per paragraph. Three facts of the same kind are a list; facts with the same parts are a table. Start a list item with its point in bold when the item is longer than a line.
- Say what to do before why it is so. Say how it works inside only when the reader needs it to choose, and otherwise link the specification.
- CairnDB is a library: describe its API, its options and their defaults. Do not tell apps what screens to show, except where people's data or keys depend on it (the recovery words, the comparison when a device is added, the device list).

## One example app

Every page uses the same small **shop** app, so readers meet the same names everywhere:

- `products`: `id`, `name`, `price` (number), `stock` (counter), `tags` (set of strings), `category`.
- `orders`: `id`, `product`, `amount`.
- `customers`, for schema changes: `id`, `name`, later `first` and `last`.
- Two devices are called `laptop` and `phone` (or `till1` and `till2` in tests).

## Page template

Every feature page has these parts, in this order. Leave out a part that has nothing to say; do not change the order.

1. **Title**: the feature, as a plain noun ("Live queries").
2. **What and why**: one to three sentences: what it is, and why you would use it. A picture may follow, if the idea has moving parts.
3. **The common task first**: a heading that names it ("Run a live query"), a short complete example, then the explanation. Code first, words after.
4. **More tasks**: one heading per task, each with its example.
5. **Options**: a table with the columns *Name*, *Type*, *Default*, *What it does*. Say when to change an option from its default. A cell holds one or two sentences; a longer story gets its own heading, linked from the table.
6. **Limits**: what is not supported yet, and what can go wrong (errors by name, linked to the errors page).
7. **Learn more**: the related pages, the glossary, and the spec sections, each with a few words on what is there.

Two kinds of pages differ. A **tutorial** ([Sync two devices](docs/sync/first-sync.md)) has numbered steps, each with its code and what the reader should see, and ends with where to go next. The **landing page** says what CairnDB is, shows it, and points on.

Every page has a `description` in its front matter: one sentence that says what the reader can do with the page. Search engines and link previews show it.

## Split a long page

A page answers one reader. When it starts to serve two, split it:

- the **guide** keeps the page's address: the common tasks, in the order a reader meets them, and the limits they must know;
- an **options** page holds the full tables ([Database options](docs/core/database-options.md), [Sync options and status](docs/sync/options.md), [Relay options](docs/relay/options.md));
- tasks for someone else, such as the person who runs the server, get a page of their own ([Operate a relay](docs/relay/operate.md)).

The guide links the others where the reader needs them. A new page goes in `sidebars.ts`, near the guide it belongs to.

Security claims are the exception to brevity. [Security](docs/security.md) is the short version; [Claims and limits](docs/security/claims.md) has every claim in full, in step with the [threat model](../spec/threat-model.md). The short version never promises more than the full one.

## Page elements

- **Notes and warnings** (`:::tip`, `:::warning`, `:::danger`): at most two on a page. `danger` is for losing data for good, `warning` for a risk the reader must act on, `tip` for a shortcut, and `info` or `note` only for the state of the alpha. Give each a title that says the point. Everything else is plain text.
- **Tabs**, where the reader picks one of several ways to do the same thing, such as a package manager. Leave a blank line around the content:

  ```html
  <tabs>
  <tab label="npm">

  (any Markdown)

  </tab>
  </tabs>
  ```

- **Cards** (`<div class="cards">`, one `<div>` per card), on the landing page only.
- Pages are plain Markdown, not MDX, so that they also read well in the repository.

## Pictures

A picture earns its place when something **moves or splits**: a change that travels, two devices that merge, a key that opens another. Do not draw what a sentence or a table says as well.

- The words beside it say the same, so that a reader who cannot see it misses nothing. The words in the brackets (`![...]`) tell the story in one to three sentences, without "picture of".
- It shows only what CairnDB does today, with the shop's records.
- [`pictures/draw.ts`](pictures/draw.ts) draws every picture from the shapes in [`pictures/kit.ts`](pictures/kit.ts), and writes it to `docs/img/`. Change the script, not the SVG, and commit both.
- One look: thin grey-green outlines on a pale ground, and a filled colour only for data. **The colour says who wrote it**: green for the laptop, purple for the phone. Orange marks a conflict. A small box with a lock is sealed data. Never let colour alone carry the meaning: label it too.
- As few words as tell the story: labels and values, no sentences longer than a line, at 16 px or more, 640 px wide.
- Motion is calm: one thing moves at a time, one round takes 8 to 14 seconds, and it ends on a pause that shows the whole story. That last state is also the still, for readers who asked their system for less motion.
- An SVG stays under 60 KB. It has a light and a dark version in one file.

A **recording** is only for something real, such as the example app in two tabs. It is an animated WebP under 1 MB, with a still beside it (`<name>-still.webp`) that the site shows for less motion. The script that makes it is in the repository: `node scripts/record.ts <folder>` in [`examples/react-todo`](../examples/react-todo/), then [`pictures/encode.py`](pictures/encode.py).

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
