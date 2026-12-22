/**
 * What every picture of the site shares: its colours, its shapes and its way of moving. The
 * pictures themselves are in `draw.ts`; the rules for them are in `../STYLE.md`, "Pictures".
 *
 * A picture is built up in steps. Without animation (for a reader who asked for less motion, or
 * in print) every part is shown at once, so the last frame has to make sense on its own.
 */

/** The width of every picture. Text of 17 and more stays readable on a phone. */
export const WIDTH = 640;

/** Which device wrote something: the laptop's work is green, the phone's is purple. */
export type Who = "laptop" | "phone";

/** On the site a picture is part of the page, which has its own theme switch; on its own, in an
 * `<img>`, it follows the reader's system. */
const dark =
  "--bg:#202a27;--card:#2b3733;--line:#6d857c;--ink:#e8f1ed;--soft:#b3c4bd;--laptop:#7fd0b6;--laptop-bg:#1f4a3e;--phone:#cdaaf0;--phone-bg:#46325c;--warn:#f3b672;--warn-bg:#573714";

/** Every rule starts with `.pic`, so that a picture inside a page styles nothing else there. */
const style = `
.pic{--bg:#f4f7f5;--card:#fff;--line:#8fa69e;--ink:#1b2a25;--soft:#4d6058;--laptop:#256352;--laptop-bg:#dcece6;--phone:#6d3fa0;--phone-bg:#ece2f6;--warn:#8f4a0c;--warn-bg:#fbe8d3}
@media (prefers-color-scheme:dark){:root:not([data-theme=light]) .pic,.pic:root{${dark}}}
[data-theme=dark] .pic{${dark}}
.pic text{font:17px system-ui,-apple-system,"Segoe UI",Roboto,sans-serif;fill:var(--ink)}
.pic .b{font-weight:600}.pic .s{fill:var(--soft);font-size:16px}.pic .m{font-family:ui-monospace,Consolas,Menlo,monospace;font-size:16px}
.pic .mid{text-anchor:middle}
.pic .card{fill:var(--card);stroke:var(--line);stroke-width:2}
.pic .wire{fill:none;stroke:var(--line);stroke-width:2}.pic .dash{stroke-dasharray:6 6}
.pic .laptop{fill:var(--laptop)}.pic .phone{fill:var(--phone)}.pic .warn{fill:var(--warn)}
.pic .laptop-bg{fill:var(--laptop-bg)}.pic .phone-bg{fill:var(--phone-bg)}.pic .warn-bg{fill:var(--warn-bg)}
.pic .laptop-line{stroke:var(--laptop)}.pic .phone-line{stroke:var(--phone)}.pic .on{fill:var(--card);font-weight:700}
`;

/** Collects the parts of one picture, and the moves they make. */
export class Picture {
  readonly #height: number;
  readonly #seconds: number;
  readonly #title: string;
  readonly #name: string;
  #body = "";
  #css = "";
  #moves = 0;

  /** `name` is its file's; `seconds` is how long one round of the animation takes. */
  constructor(name: string, title: string, height: number, seconds = 14) {
    this.#name = name;
    this.#title = title;
    this.#height = height;
    this.#seconds = seconds;
  }

  get name(): string {
    return this.#name;
  }

  add(...parts: string[]): void {
    this.#body += `${parts.join("\n")}\n`;
  }

  #move(keyframes: string, part: string): string {
    this.#moves += 1;
    const name = `${this.#name}-${this.#moves}`;
    this.#css += `@keyframes ${name}{${keyframes}}.${name}{animation:${name} ${this.#seconds}s ease-in-out infinite}\n`;
    return `<g class="${name}">${part}</g>`;
  }

  /** `part` fades in at `at` (percent of the round) and stays until the end of it. */
  appear(at: number, part: string): string {
    return this.#move(`0%,${at}%{opacity:0}${at + 4}%,96%{opacity:1}100%{opacity:0}`, part);
  }

  /** `part`, drawn where it ends, comes from `dx`, `dy` away between `from` and `to`. */
  travel(from: number, to: number, dx: number, dy: number, part: string): string {
    const start = `translate(${dx}px,${dy}px)`;
    return this.#move(
      `0%,${from}%{opacity:0;transform:${start}}${from + 3}%{opacity:1;transform:${start}}${to}%,96%{opacity:1;transform:none}100%{opacity:0;transform:none}`,
      part,
    );
  }

  /** `part`, drawn between its two ends, goes from one to the other once and is gone again. */
  pass(from: number, to: number, [dx, dy]: Point, [ex, ey]: Point, part: string): string {
    return this.#move(
      `0%,${from}%{opacity:0;transform:translate(${dx}px,${dy}px)}${from + 3}%{opacity:1;transform:translate(${dx}px,${dy}px)}${to}%{opacity:1;transform:translate(${ex}px,${ey}px)}${to + 3}%,100%{opacity:0;transform:translate(${ex}px,${ey}px)}`,
      part,
    );
  }

  toString(): string {
    const motion = this.#css
      ? `@media (prefers-reduced-motion:no-preference){\n${this.#css}}\n`
      : "";
    return `<svg xmlns="http://www.w3.org/2000/svg" class="pic" viewBox="0 0 ${WIDTH} ${this.#height}" width="${WIDTH}" height="${this.#height}" role="img" aria-label="${this.#title}">
<!-- Drawn by site/pictures/draw.ts: change it there. -->
<style>${style}${motion}</style>
<rect width="${WIDTH}" height="${this.#height}" rx="12" fill="var(--bg)"/>
${this.#body}</svg>
`;
  }
}

export type Point = [x: number, y: number];

export function text(x: number, y: number, words: string, classes = ""): string {
  const safe = words.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/ {2}/g, "\u00a0\u00a0");
  return `<text x="${x}" y="${y}"${classes ? ` class="${classes}"` : ""}>${safe}</text>`;
}

/** A plain box, such as a record or a note. */
export function card(x: number, y: number, w: number, h: number, classes = "card"): string {
  return `<rect x="${x}" y="${y}" width="${w}" height="${h}" rx="8" class="${classes}"/>`;
}

export function laptop(x: number, y: number, w: number, h: number): string {
  return `<rect x="${x}" y="${y}" width="${w}" height="${h}" rx="10" class="card"/><path d="M${x - 14} ${y + h + 4}h${w + 28}l-10 12h-${w + 8}z" class="card"/>`;
}

export function phone(x: number, y: number, w: number, h: number): string {
  return `<rect x="${x}" y="${y}" width="${w}" height="${h}" rx="20" class="card"/><path d="M${x + w / 2 - 18} ${y + h - 10}h36" class="wire"/>`;
}

/** A browser tab or a program's window. */
export function windowFrame(x: number, y: number, w: number, h: number, title: string): string {
  return `${card(x, y, w, h)}<path d="M${x} ${y + 32}h${w}" class="wire"/>${text(x + 14, y + 22, title, "s b")}`;
}

/** A database: a cylinder. */
export function database(x: number, y: number, w: number, h: number): string {
  const r = 10;
  return `<path d="M${x} ${y + r}v${h - 2 * r}a${w / 2} ${r} 0 0 0 ${w} 0v-${h - 2 * r}a${w / 2} ${r} 0 0 0 -${w} 0a${w / 2} ${r} 0 0 0 ${w} 0" class="card"/>`;
}

/** The relay: a server with two lights. */
export function relay(x: number, y: number, w: number, h: number): string {
  return `${card(x, y, w, h)}<path d="M${x} ${y + h / 2}h${w}" class="wire"/><circle cx="${x + w - 18}" cy="${y + h / 4}" r="4" class="laptop"/><circle cx="${x + w - 18}" cy="${y + (3 * h) / 4}" r="4" class="laptop"/>`;
}

/** A sealed box: what the relay carries. Its colour says which device sealed it. */
export function sealed(x: number, y: number, who: Who): string {
  return `<rect x="${x}" y="${y}" width="44" height="34" rx="6" class="${who}"/><rect x="${x + 14}" y="${y + 15}" width="16" height="12" rx="2" fill="var(--card)"/><path d="M${x + 17.5} ${y + 15}v-3a4.5 4.5 0 0 1 9 0v3" fill="none" stroke="var(--card)" stroke-width="2.5"/>`;
}

/** Words on a coloured ground, for a value a device wrote. `w` is the ground's width. */
export function value(x: number, y: number, w: number, words: string, who: Who | "warn"): string {
  return `<rect x="${x}" y="${y - 19}" width="${w}" height="27" rx="5" class="${who}-bg"/>${text(x + 8, y, words, `${who} b`)}`;
}

/** A numbered step, which the page explains under the same number. */
export function step(x: number, y: number, number: number, words: string): string {
  return `<circle cx="${x + 13}" cy="${y - 6}" r="13" fill="var(--soft)"/>${text(x + 13, y, String(number), "on mid")}${text(x + 34, y, words, "b")}`;
}

/** An arrow from one point to another; `classes` may add `dash`. */
export function arrow([x1, y1]: Point, [x2, y2]: Point, classes = ""): string {
  const a = Math.atan2(y2 - y1, x2 - x1);
  const end = (turn: number) =>
    `${(x2 - 11 * Math.cos(a + turn)).toFixed(1)} ${(y2 - 11 * Math.sin(a + turn)).toFixed(1)}`;
  return `<path d="M${x1} ${y1}L${x2} ${y2}" class="wire ${classes}"/><path d="M${end(0.5)}L${x2} ${y2}L${end(-0.5)}" class="wire"/>`;
}
