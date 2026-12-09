/** Whether the wasm build is missing, so tests that need it can be skipped with a reason. */
import { existsSync } from "node:fs";

export function wasmMissing(): string | false {
  if (existsSync(new URL("../src/wasm/cairndb_wasm_bg.wasm", import.meta.url))) return false;
  if (process.env.REQUIRE_WASM) throw new Error("no wasm build: run `pnpm run build:wasm`");
  return "no wasm build (run `pnpm run build:wasm`)";
}
