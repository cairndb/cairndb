/**
 * Fills code blocks from files that tests compile or run, so that no sample on the site is
 * written by hand. A code block in a page names its source in its info string, and its body is
 * left empty:
 *
 *     ```ts file=samples/run/records.ts region=insert
 *     ```
 *
 * - `file=<path>`: a file, relative to the site folder. Without `region`, the whole file, less
 *   its region markers and the lines marked `// hide`.
 * - `region=<name>`: only the lines between `// #region <name>` and `// #endregion <name>`,
 *   with their common indentation removed.
 * - `readme="<heading>"`: the first code block in the block's language under that heading, in
 *   the "Quickstart" section of the root README.md, which `examples/readme` runs as a test.
 *
 * A file, region or heading that is not found fails the build.
 */
import { readFileSync } from "node:fs";

const siteDir = new URL("../../", import.meta.url);

/** The parts of a markdown tree this plugin reads. */
interface Node {
  type: string;
  lang?: string | null;
  meta?: string | null;
  value?: string;
  children?: Node[];
}

/** Reads `key=value` and `key="value with spaces"` pairs from a code block's info string. */
function parseMeta(meta: string): { options: Map<string, string>; rest: string } {
  const options = new Map<string, string>();
  const rest = meta
    .replace(/\b(file|region|readme)=(?:"([^"]*)"|(\S+))/g, (_, key: string, quoted, plain) => {
      options.set(key, (quoted ?? plain) as string);
      return "";
    })
    .trim();
  return { options, rest };
}

const regionMarker = /^\s*\/\/ #(?:end)?region\b/;
const hidden = /\/\/ hide\s*$/;

/** Removes the indentation that every non-blank line shares. */
function dedent(lines: string[]): string {
  const indents = lines.filter((l) => l.trim() !== "").map((l) => /^ */.exec(l)?.[0].length ?? 0);
  const cut = Math.min(...indents);
  return lines.map((l) => l.slice(cut)).join("\n");
}

/** The text of `file`, or of one region of it, as a page shows it. */
export function sampleText(file: string, region: string | undefined): string {
  const lines = readFileSync(new URL(file, siteDir), "utf8").replace(/\r\n/g, "\n").split("\n");
  let chosen = lines;
  if (region !== undefined) {
    const start = lines.findIndex((l) => l.trim() === `// #region ${region}`);
    const end = lines.findIndex((l) => l.trim() === `// #endregion ${region}`);
    if (start < 0 || end < start) throw new Error(`${file} has no region \`${region}\``);
    chosen = lines.slice(start + 1, end);
  }
  const shown = chosen.filter((l) => !regionMarker.test(l) && !hidden.test(l));
  while (shown.length > 0 && shown[0]?.trim() === "") shown.shift();
  while (shown.length > 0 && shown.at(-1)?.trim() === "") shown.pop();
  if (shown.length === 0) throw new Error(`${file} ${region ?? ""}: nothing to show`);
  return dedent(shown);
}

/** The first `lang` code block under `heading` in the README's "Quickstart" section. */
export function readmeBlock(heading: string, lang: string): string {
  const readme = readFileSync(new URL("../README.md", siteDir), "utf8").replace(/\r\n/g, "\n");
  const start = readme.indexOf("\n## Quickstart\n");
  if (start < 0) throw new Error('README.md has no "## Quickstart" section');
  const end = readme.indexOf("\n## ", start + 1);
  const section = readme.slice(start, end < 0 ? undefined : end);
  const at = section.search(
    new RegExp(`^#+ ${heading.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}$`, "m"),
  );
  if (at < 0) throw new Error(`the README's Quickstart has no heading "${heading}"`);
  const block = new RegExp(`^\`\`\`${lang}\n([\\s\\S]*?)^\`\`\`$`, "m").exec(section.slice(at));
  if (!block) throw new Error(`the README's Quickstart has no ${lang} block under "${heading}"`);
  return (block[1] ?? "").replace(/\n$/, "");
}

function visit(node: Node): void {
  if (node.type === "code" && node.meta) {
    const { options, rest } = parseMeta(node.meta);
    const file = options.get("file");
    const readme = options.get("readme");
    if (file !== undefined) node.value = sampleText(file, options.get("region"));
    else if (readme !== undefined) node.value = readmeBlock(readme, node.lang ?? "");
    if (file !== undefined || readme !== undefined) node.meta = rest === "" ? null : rest;
  }
  for (const child of node.children ?? []) visit(child);
}

/** The remark plugin. */
export function includeCode() {
  return (tree: Node) => visit(tree);
}
