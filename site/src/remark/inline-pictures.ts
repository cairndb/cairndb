/**
 * Puts the site's own pictures (`docs/img/*.svg`, drawn by `pictures/draw.ts`) into the page
 * itself instead of an `<img>`, so that they follow the site's light and dark switch and stand
 * still for a reader who asked for less motion. In the Markdown they stay ordinary images,
 * `![what it shows](img/merge.svg)`, which GitHub shows too. The words in the brackets become
 * the picture's text for screen readers.
 *
 * A recording, `img/two-tabs.webp`, stays an image. A reader who asked for less motion gets its
 * still, `img/two-tabs-still.webp`, instead (`src/css/custom.css` picks one).
 */
import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";

/** The parts of a markdown tree this plugin reads. */
interface Node {
  type: string;
  url?: string;
  alt?: string | null;
  value?: string;
  children?: Node[];
  data?: { hName: string; hProperties: { className: string[] } };
}

/** An image in a `<span>` of a class. */
const inSpan = (className: string, image: Node): Node => ({
  type: "emphasis",
  data: { hName: "span", hProperties: { className: [className] } },
  children: [image],
});

function visit(node: Node, folder: string): void {
  for (const child of node.children ?? []) {
    if (child.type === "image" && child.url && /(^|\/)img\/[\w-]+\.webp$/.test(child.url)) {
      const still = { ...child, url: child.url.replace(/\.webp$/, "-still.webp") };
      Object.assign(child, inSpan("recording", { ...child }), { url: undefined });
      node.children = (node.children ?? []).flatMap((c) =>
        c === child ? [c, inSpan("still", still)] : [c],
      );
      continue;
    }
    if (child.type === "image" && child.url && /(^|\/)img\/[\w-]+\.svg$/.test(child.url)) {
      const svg = readFileSync(resolve(folder, child.url), "utf8");
      if (!child.alt) throw new Error(`${child.url}: say in the brackets what the picture shows`);
      const alt = child.alt.replace(/&/g, "&amp;").replace(/"/g, "&quot;");
      child.type = "html";
      // One line: a blank line would end the HTML.
      child.value = svg
        .replace(/aria-label="[^"]*"/, () => `aria-label="${alt}"`)
        .replace(/<!--.*?-->/s, "")
        .replace(/\s*\n\s*/g, "");
    }
    visit(child, folder);
  }
}

/** The remark plugin. */
export function inlinePictures() {
  return (tree: Node, file: { path: string }) => visit(tree, dirname(file.path));
}
