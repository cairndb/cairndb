/**
 * Builds the wasm file of the package: `crates/cairndb-wasm` for `wasm32-unknown-unknown`, then
 * its JavaScript glue with `wasm-bindgen`, into `src/wasm/` (not committed).
 *
 * Needs: the Rust target `wasm32-unknown-unknown`, LLVM clang with the wasm32 target (on PATH,
 * in `C:/Program Files/LLVM/bin`, or named by `CLANG_DIR`), and `wasm-bindgen-cli` at the
 * version the workspace pins (`cargo install wasm-bindgen-cli --version 0.2.129 --locked`).
 *
 * Binaryen's `wasm-opt` is not run. Measured on 2026-12-10 (`-Oz`, version 132): the file got 8 %
 * smaller raw but 5 % larger gzipped and brotli-compressed, and apps download it compressed. The
 * Rust profile `wasm` already optimises for size.
 *
 * Run: node scripts/build-wasm.ts
 */
import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync } from "node:fs";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../../../", import.meta.url));
const out = fileURLToPath(new URL("../src/wasm/", import.meta.url));

function findClang(): { clang: string; ar: string } {
  const dir = process.env.CLANG_DIR;
  if (dir) return { clang: `${dir}/clang`, ar: `${dir}/llvm-ar` };
  const windows = "C:/Program Files/LLVM/bin";
  try {
    execFileSync("clang", ["--version"], { stdio: "ignore" });
    return { clang: "clang", ar: "llvm-ar" };
  } catch {
    if (existsSync(`${windows}/clang.exe`)) {
      return { clang: `${windows}/clang.exe`, ar: `${windows}/llvm-ar.exe` };
    }
  }
  throw new Error("clang not found: install LLVM or set CLANG_DIR");
}

const { clang, ar } = findClang();
execFileSync(
  "cargo",
  ["build", "-p", "cairndb-wasm", "--target", "wasm32-unknown-unknown", "--profile", "wasm"],
  {
    cwd: root,
    stdio: "inherit",
    env: { ...process.env, CC_wasm32_unknown_unknown: clang, AR_wasm32_unknown_unknown: ar },
  },
);
mkdirSync(out, { recursive: true });
execFileSync(
  "wasm-bindgen",
  [
    "--target",
    "web",
    "--out-dir",
    out,
    `${root}target/wasm32-unknown-unknown/wasm/cairndb_wasm.wasm`,
  ],
  { stdio: "inherit" },
);
console.log(`wasm build written to ${out}`);
