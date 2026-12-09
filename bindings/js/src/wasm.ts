/**
 * The wasm module (`crates/cairndb-wasm`, built by `scripts/build-wasm.ts` into `wasm/`). It is
 * loaded by URL at run time, so type checks and the TypeScript build do not need it.
 */

import type { WasmDb, WasmOpenConfig } from "./engine.ts";

/** The exports of the wasm module's JavaScript glue. */
export interface WasmModule {
  Db: new (config: WasmOpenConfig) => WasmDb;
  /** Instantiates the module from its bytes (Node). */
  initSync(options: { module: BufferSource }): unknown;
  /** Instantiates the module from a URL (browsers). */
  default(options: { module_or_path: URL | string }): Promise<unknown>;
  installNodefs(): void;
  installOpfs(directory: string): Promise<number>;
  opfsCapacity(): number;
  releaseOpfs(): void;
  /** Deletes a database file that is not open, and its write-number record. */
  deleteDatabaseFile(path: string, recordPath?: string): void;
  /** Every error code of the core with its hint and docs anchor. */
  errorKinds(): { code: string; hint: string; docsAnchor: string }[];
  version(): string;
}

/** The URL of the glue next to this file. */
export const wasmGlueUrl = new URL("./wasm/cairndb_wasm.js", import.meta.url);

/** The URL of the wasm file next to this file. */
export const wasmFileUrl = new URL("./wasm/cairndb_wasm_bg.wasm", import.meta.url);

/** Imports the glue. */
export async function importGlue(): Promise<WasmModule> {
  return (await import(wasmGlueUrl.href)) as WasmModule;
}
