/**
 * Checks what a browser downloads of the package against `size-limits.json`: each wasm build with
 * its glue, and the JavaScript of each entry point with everything it imports, all gzipped
 * (level 9) and brotli-compressed (level 11). Fails if one is over its limit, so that the size
 * grows only when someone decides it. The limits are about 4 % above the sizes when they were
 * set: room for another version of clang or zlib, and for small changes.
 *
 * The JavaScript is measured as the package ships it, before an app's bundler makes it smaller.
 *
 * Needs the package's build (`pnpm run build`) with its wasm files.
 *
 * Run: node scripts/check-size.ts [--set]
 * `--set` writes the limits again from today's sizes; say why in the commit.
 */
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { brotliCompressSync, constants, gzipSync } from "node:zlib";

/** Compressed sizes, in bytes. */
export interface Sizes {
  gzip: number;
  brotli: number;
}

/** The room `--set` leaves above today's size. */
const ROOM = 1.04;

const dist = fileURLToPath(new URL("../dist/", import.meta.url));
const limitsFile = fileURLToPath(new URL("../size-limits.json", import.meta.url));

/** Each part a browser downloads by itself: a file, or modules with all they import. */
const PARTS: Record<string, { file: string } | { modules: string[] }> = {
  "default wasm": { file: "wasm/cairndb_wasm_bg.wasm" },
  "default wasm glue": { file: "wasm/cairndb_wasm.js" },
  "encryption wasm": { file: "wasm/encryption/cairndb_wasm_bg.wasm" },
  "encryption wasm glue": { file: "wasm/encryption/cairndb_wasm.js" },
  cairndb: { modules: ["browser.js"] },
  "cairndb with encryption, sync and attachments": {
    modules: ["browser.js", "encryption-browser.js", "sync-setup.js", "attachments-setup.js"],
  },
  worker: { modules: ["worker.js"] },
};

/** The modules a module imports or re-exports by relative path, as `tsc` writes them. */
export function importsOf(source: string): string[] {
  const found = source.matchAll(
    /^(?:import\s*|(?:import|export)\b[^;"]*\bfrom\s*)"(\.{1,2}\/[^"]+)";/gm,
  );
  return [...found].map((match) => match[1] ?? "");
}

/** What is wrong with `sizes` under `limits`, in words; empty if nothing is. */
export function overLimits(
  sizes: Record<string, Sizes>,
  limits: Record<string, Sizes | undefined>,
): string[] {
  const problems: string[] = [];
  for (const [part, size] of Object.entries(sizes)) {
    const limit = limits[part];
    if (!limit) {
      problems.push(`${part}: no limit in size-limits.json`);
      continue;
    }
    for (const form of ["gzip", "brotli"] as const) {
      const over = size[form] - limit[form];
      if (over > 0) {
        problems.push(
          `${part}: ${size[form]} bytes with ${form}, ${over} over its limit of ${limit[form]}`,
        );
      }
    }
  }
  return problems;
}

function compressed(bytes: Buffer): Sizes {
  const params = {
    [constants.BROTLI_PARAM_QUALITY]: 11,
    [constants.BROTLI_PARAM_SIZE_HINT]: bytes.length,
  };
  return {
    gzip: gzipSync(bytes, { level: 9 }).length,
    brotli: brotliCompressSync(bytes, { params }).length,
  };
}

/** The bytes of `modules` and of every module they import, each once. */
function withImports(modules: string[]): Buffer {
  const seen = new Set<string>();
  const parts: Buffer[] = [];
  const visit = (path: string) => {
    if (seen.has(path)) return;
    seen.add(path);
    const bytes = readFileSync(path);
    for (const next of importsOf(bytes.toString("utf8"))) visit(join(dirname(path), next));
    parts.push(bytes);
  };
  for (const module of modules) visit(join(dist, module));
  return Buffer.concat(parts);
}

function main(): void {
  const missing = Object.values(PARTS)
    .flatMap((part) => ("file" in part ? [part.file] : part.modules))
    .filter((file) => !existsSync(join(dist, file)));
  if (missing.length > 0) {
    console.error(`not built: ${missing.join(", ")}; run \`pnpm run build:wasm\` and \`build\``);
    process.exit(1);
  }
  const sizes: Record<string, Sizes> = {};
  for (const [part, what] of Object.entries(PARTS)) {
    sizes[part] = compressed(
      "file" in what ? readFileSync(join(dist, what.file)) : withImports(what.modules),
    );
  }
  if (process.argv.includes("--set")) {
    const limits = Object.entries(sizes).map(([part, { gzip, brotli }]) => {
      const values = `"gzip": ${roomAbove(gzip)}, "brotli": ${roomAbove(brotli)}`;
      return `  ${JSON.stringify(part)}: { ${values} }`;
    });
    writeFileSync(limitsFile, `{\n${limits.join(",\n")}\n}\n`);
  }
  const limits = JSON.parse(readFileSync(limitsFile, "utf8")) as Record<string, Sizes>;
  for (const [part, { gzip, brotli }] of Object.entries(sizes)) {
    const limit = limits[part];
    console.log(
      `${part}: gzip ${gzip} (limit ${limit?.gzip}), brotli ${brotli} (limit ${limit?.brotli})`,
    );
  }
  const problems = overLimits(sizes, limits);
  if (problems.length > 0) {
    console.error(`\nThe package grew:\n${problems.map((problem) => `  ${problem}`).join("\n")}`);
    console.error(
      "Every user of an app downloads these bytes. Find what grew and make it smaller; if it is\n" +
        "worth its size, run `node scripts/check-size.ts --set` in bindings/js and say why in the\n" +
        "commit.",
    );
    process.exit(1);
  }
}

/** The limit for a size: with {@link ROOM}, rounded up to a hundred bytes. */
function roomAbove(size: number): number {
  return Math.ceil((size * ROOM) / 100) * 100;
}

if (process.argv[1] === fileURLToPath(import.meta.url)) main();
