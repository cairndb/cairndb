/**
 * Copies the pages that live elsewhere in the repository into `docs/generated/` (not
 * committed), so the site shows them as they are:
 *
 * - `site/errors.md`, the errors page, at `/errors` (errors link to `errors#<name>`);
 * - the phase 1 specification documents of `spec/`, at `/reference/spec/<name>`;
 * - the benchmark results, `crates/cairndb/benches/README.md`, at `/performance/benchmarks`.
 *
 * Their links are made to work on the site: a link to another copied document points to its
 * copy, and a link to any other file of the repository points to that file on GitHub.
 *
 * Run: node scripts/generate.ts
 */
import { existsSync, mkdirSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { dirname, posix, relative } from "node:path";
import { fileURLToPath } from "node:url";

const repoUrl = "https://github.com/cairndb/cairndb";
const root = fileURLToPath(new URL("../../", import.meta.url));
const out = fileURLToPath(new URL("../docs/generated/", import.meta.url));

/** Each copied document: its path in the repository, its path under `docs/generated/`, its page. */
const copies = [
  { from: "site/errors.md", to: "errors.md", slug: "/errors", label: "Errors" },
  ...["data-model", "merge-rules", "query", "storage", "migrations"].map((name) => ({
    from: `spec/${name}.md`,
    to: `spec/${name}.md`,
    slug: `/reference/spec/${name}`,
    label: undefined,
  })),
  {
    from: "crates/cairndb/benches/README.md",
    to: "benchmarks.md",
    slug: "/performance/benchmarks",
    label: "Benchmark results",
  },
];
const copied = new Map(copies.map((c) => [c.from, c.to]));

/** A link of `from` (a repository path) as it must read in its copy. */
function rewrite(from: string, target: string): string {
  if (/^[a-z]+:|^#|^\//i.test(target)) return target;
  const [path = "", anchor] = target.split("#", 2);
  const hash = anchor === undefined ? "" : `#${anchor}`;
  const resolved = posix.normalize(posix.join(posix.dirname(from), path)).replace(/\/$/, "");
  const copy = copied.get(resolved);
  if (copy !== undefined) {
    const own = copied.get(from) ?? "";
    return posix.relative(posix.dirname(own), copy) + hash;
  }
  const absolute = `${root}${resolved}`;
  const kind = existsSync(absolute) && statSync(absolute).isDirectory() ? "tree" : "blob";
  if (!existsSync(absolute)) throw new Error(`${from}: the link \`${target}\` names no file`);
  return `${repoUrl}/${kind}/main/${resolved}${hash}`;
}

rmSync(out, { recursive: true, force: true });
for (const { from, to, slug, label } of copies) {
  const text = readFileSync(`${root}${from}`, "utf8").replace(/\r\n/g, "\n");
  // Inline links `](target)`, outside code blocks.
  const parts = text.split(/(^```[\s\S]*?^```$)/m);
  const body = parts
    .map((part, i) =>
      i % 2 === 1
        ? part
        : part.replace(/\]\(([^)\s]+)\)/g, (_, t: string) => `](${rewrite(from, t)})`),
    )
    .join("");
  const front = [
    "---",
    `slug: ${slug}`,
    ...(label ? [`sidebar_label: ${label}`] : []),
    `custom_edit_url: ${repoUrl}/edit/main/${from}`,
    "---",
    "",
    `<!-- Copied from ${from} by site/scripts/generate.ts. Edit that file, not this one. -->`,
    "",
  ].join("\n");
  const target = `${out}${to}`;
  mkdirSync(dirname(target), { recursive: true });
  writeFileSync(target, front + body);
}
console.log(`site: copied ${copies.length} pages into ${relative(root, out)}`);
