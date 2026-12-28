/**
 * Builds the relay's WebAssembly for the Worker into `worker/pkg/` (not committed): the crate
 * `cairndb-relay-cloudflare`, then its JavaScript glue with `wasm-bindgen`.
 *
 * Needs the same tools as the npm package's build (`bindings/js/scripts/build-wasm.ts`).
 *
 * With `--require`, builds nothing and fails if the files are not there: for `prepack`.
 *
 * Run: node scripts/build.ts [--require]
 */
import { execFileSync } from "node:child_process";
import { existsSync, statSync } from "node:fs";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../../../../", import.meta.url));
const out = fileURLToPath(new URL("../worker/pkg/", import.meta.url));
const target = "wasm32-unknown-unknown";

if (process.argv.includes("--require")) {
  const isBuilt = existsSync(`${out}cairndb_relay_cloudflare_bg.wasm`);
  if (!isBuilt) console.error("worker/pkg/ is not built: run `node scripts/build.ts` first");
  process.exit(isBuilt ? 0 : 1);
}

function tool(name: string): string {
  if (process.env.CLANG_DIR) return `${process.env.CLANG_DIR}/${name}`;
  const windows = `C:/Program Files/LLVM/bin/${name}.exe`;
  return existsSync(windows) ? windows : name;
}

const run = (command: string, args: string[], env = {}) =>
  execFileSync(command, args, { cwd: root, stdio: "inherit", env: { ...process.env, ...env } });

run(
  "cargo",
  ["build", "--locked", "--profile", "wasm", "--target", target, "-p", "cairndb-relay-cloudflare"],
  { CC_wasm32_unknown_unknown: tool("clang"), AR_wasm32_unknown_unknown: tool("llvm-ar") },
);
const built = `${root}target/${target}/wasm/cairndb_relay_cloudflare.wasm`;
run("wasm-bindgen", ["--target", "web", "--no-typescript", "--out-dir", out, built]);
const { size } = statSync(`${out}cairndb_relay_cloudflare_bg.wasm`);
console.log(`worker/pkg: ${Math.round(size / 1024)} KiB`);
