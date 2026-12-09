/**
 * Copies the wasm file and its glue from `src/wasm/` into `dist/wasm/` after the TypeScript
 * build, and prints the package's size, raw and gzipped.
 *
 * Run: node scripts/copy-wasm.ts
 */
import { copyFileSync, existsSync, mkdirSync, readdirSync, readFileSync, statSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { gzipSync } from "node:zlib";

const from = fileURLToPath(new URL("../src/wasm/", import.meta.url));
const dist = fileURLToPath(new URL("../dist/", import.meta.url));
const files = ["cairndb_wasm.js", "cairndb_wasm_bg.wasm"];

if (!files.every((f) => existsSync(join(from, f)))) {
  if (process.env.REQUIRE_WASM) {
    console.error("no wasm build in src/wasm: run `pnpm run build:wasm` first");
    process.exit(1);
  }
  console.warn("skipped: no wasm build in src/wasm (run `pnpm run build:wasm`)");
  process.exit(0);
}
mkdirSync(join(dist, "wasm"), { recursive: true });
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
let wasmRaw = 0;
let wasmGzip = 0;
for (const path of walk(dist)) {
  if (path.endsWith(".map") || path.endsWith(".d.ts")) continue;
  const bytes = readFileSync(path);
  const zipped = gzipSync(bytes, { level: 9 }).length;
  raw += bytes.length;
  gzip += zipped;
  if (path.endsWith(".wasm")) {
    wasmRaw += bytes.length;
    wasmGzip += zipped;
  }
}
console.log(
  `package size (JavaScript and wasm, without types and source maps): ${raw} bytes raw, ${gzip} gzipped; of which wasm ${wasmRaw} raw, ${wasmGzip} gzipped`,
);
