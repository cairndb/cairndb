/**
 * The wasm module (`crates/cairndb-wasm`, built by `scripts/build-wasm.ts` into `wasm/`). It is
 * loaded by URL at run time, so type checks and the TypeScript build do not need it.
 */

import type { Asked, EncryptionWire } from "./encryption-data.ts";
import type { WasmDb, WasmOpenConfig } from "./engine.ts";
import type { ChangeData, RecordData } from "./protocol.ts";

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
  /**
   * Checks a database name as the core does when it opens one.
   *
   * @throws an `invalidValue` error if `name` is not a database name.
   */
  checkDatabaseName(name: unknown): void;
  /**
   * Checks a database path as Windows reads it: a `:` after the drive names a data stream.
   *
   * @throws an `invalidValue` error if it does.
   */
  checkWindowsPath(path: string): void;
  /** Deletes a database file that is not open, and its write-number record. */
  deleteDatabaseFile(path: string, recordPath?: string): void;
  /**
   * The changes from one live result to the next, as the core computes them: none if they are
   * the same. Added and changed records are those of `after`.
   */
  liveChanges(before: RecordData[], after: RecordData[]): ChangeData[];
  /** Every error code of the core with its hint and docs anchor. */
  errorKinds(): { code: string; hint: string; docsAnchor: string }[];
  version(): string;
  /** Whether this is the encryption build. */
  hasEncryption(): boolean;
  /** The encryption build: the challenges to answer before the database at `path` opens. */
  encryptionChallenges?(path: string, identifier: Uint8Array): Asked;
  /** The encryption build: the challenge of a new key file, for the target of a copy. */
  newFileChallenge?(): Asked;
  /** The encryption build: the copies of `spec/encryption.md` section 5.8. */
  encryptDatabaseFile?(path: string, encryption: EncryptionWire): void;
  decryptDatabaseFile?(path: string, encryption: EncryptionWire): void;
  changeFileKey?(path: string, current: EncryptionWire, next: EncryptionWire): void;
}

/** The URL of the glue next to this file. */
export const wasmGlueUrl = new URL("./wasm/cairndb_wasm.js", import.meta.url);

/** The URL of the wasm file next to this file. */
export const wasmFileUrl = new URL("./wasm/cairndb_wasm_bg.wasm", import.meta.url);

/** Imports the glue: the default build's, or the one at `glue` (the encryption build). */
export async function importGlue(glue: string = wasmGlueUrl.href): Promise<WasmModule> {
  return (await import(glue)) as WasmModule;
}
