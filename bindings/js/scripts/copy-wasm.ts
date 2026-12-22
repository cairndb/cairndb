/**
 * Copies the wasm files and their glue from `src/wasm/` into `dist/wasm/` after the TypeScript
 * build (the default build, and the encryption build in `encryption/`), and prints the package's
 * size, raw and gzipped, and each wasm build's. Without a wasm build it only warns, unless
 * `REQUIRE_WASM` is set or `--require` is given (as `prepack` does, so a package is never packed
 * without its wasm file); a build that holds a path of the computer that made it is refused then,
 * for `build-wasm.ts` takes them out: such a build is an old one, and names a person.
 *
 * Run: node scripts/copy-wasm.ts [--require]
 */
import { copyFileSync, existsSync, mkdirSync, readdirSync, readFileSync, statSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { gzipSync } from "node:zlib";

const from = fileURLToPath(new URL("../src/wasm/", import.meta.url));
const dist = fileURLToPath(new URL("../dist/", import.meta.url));
const files = [
  "cairndb_wasm.js",
  "cairndb_wasm_bg.wasm",
  "encryption/cairndb_wasm.js",
  "encryption/cairndb_wasm_bg.wasm",
];

const required = Boolean(process.env.REQUIRE_WASM) || process.argv.includes("--require");
if (required && !existsSync(join(dist, "node.js"))) {
  console.error("no TypeScript build in dist: run `pnpm run build` first");
  process.exit(1);
}
if (!files.every((f) => existsSync(join(from, f)))) {
  if (required) {
    console.error("no wasm build in src/wasm: run `pnpm run build:wasm` first");
    process.exit(1);
  }
  console.warn("skipped: no wasm build in src/wasm (run `pnpm run build:wasm`)");
  process.exit(0);
}
const HOME = /(?:[A-Za-z]:[\\/]+Users|\/home|\/Users)[\\/]+[^\\/\s]+[\\/]/;
const withPaths = files.filter((f) => HOME.test(readFileSync(join(from, f), "latin1")));
if (required && withPaths.length > 0) {
  console.error(
    `an old wasm build in src/wasm holds paths of a home folder (${withPaths.join(", ")}): run \`pnpm run build:wasm\` first`,
  );
  process.exit(1);
}
mkdirSync(join(dist, "wasm", "encryption"), { recursive: true });
for (const file of files) copyFileSync(join(from, file), join(dist, "wasm", file));

/** Every file under `dir`, with its path relative to `dist`. */
function walk(dir: string): string[] {
  return readdirSync(dir).flatMap((name) => {
    const path = join(dir, name);
    return statSync(path).isDirectory() ? walk(path) : [path];
  });
}

let raw = 0;
let gzip = 0;
const builds: string[] = [];
for (const path of walk(dist)) {
  if (path.endsWith(".map") || path.endsWith(".d.ts")) continue;
  const bytes = readFileSync(path);
  const zipped = gzipSync(bytes, { level: 9 }).length;
  raw += bytes.length;
  gzip += zipped;
  if (path.endsWith(".wasm")) {
    const build = path.includes("encryption") ? "encryption" : "default";
    builds.push(`${build} wasm ${bytes.length} raw, ${zipped} gzipped`);
  }
}
console.log(
  `package size (JavaScript and wasm, without types and source maps): ${raw} bytes raw, ${gzip} gzipped; ${builds.join("; ")}. An app downloads one wasm build.`,
);
