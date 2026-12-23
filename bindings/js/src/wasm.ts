/**
 * The wasm module (`crates/cairndb-wasm`, built by `scripts/build-wasm.ts` into `wasm/`). It is
 * loaded by URL at run time, so type checks and the TypeScript build do not need it.
 */

import type { Asked, EncryptionBuild, EncryptionWire } from "./encryption-data.ts";
import type { KeyFileAtOpen } from "./encryption-unlock.ts";
import type { WasmDb, WasmOpenConfig } from "./engine.ts";
import { InvalidValueError } from "./errors.ts";
import type { ChangeData, EngineEvent, LogLevel, RecordData, SyncWire } from "./protocol.ts";
import type { WasmSync } from "./sync-driver.ts";

/** The exports of the wasm module's JavaScript glue. */
export interface WasmModule {
  Db: new (config: WasmOpenConfig) => WasmDb;
  /** The encryption build: one database's sync (`sync-driver.ts`). */
  Sync?: new () => WasmSync;
  /** A wrapping key for the device keys, held in wasm memory (the encryption build). */
  SyncKeyWrap?: new (
    bytes: Uint8Array,
  ) => { free(): void };
  /** Instantiates the module from its bytes (Node). */
  initSync(options: { module: BufferSource }): unknown;
  /** Instantiates the module from a URL (browsers). */
  default(options: { module_or_path: URL | string }): Promise<unknown>;
  installNodefs(): void;
  /** Installs OPFS on `directory`, tried `tries` times `delay` ms apart while another holds it. */
  installOpfs(directory: string, tries?: number, delay?: number): Promise<number>;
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
  deleteDatabaseFile(path: string, recordPath?: string, log?: CallLog): void;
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
  /** The key file beside the database file at `path`, as it is; `undefined` if none. */
  readKeyFile(path: string): Uint8Array | undefined;
  /** Removes the temporary files a stop can leave beside the database file at `path`. */
  removeTemporaryFiles(path: string): void;
  /**
   * The encryption build: what is at the location `path`, read as the open reads it: whether a
   * database is there, and its key file's bytes if there is one.
   */
  keyFileForOpen?(path: string): KeyFileAtOpen;
  /** The encryption build: the challenges of a key file's challenge slots with `identifier`. */
  keyFileChallenges?(keyFile: Uint8Array, identifier: Uint8Array): Uint8Array[];
  keyFileHasKeySlot?(keyFile: Uint8Array, identifier: Uint8Array): boolean;
  /**
   * The encryption build: makes the key file of a database not made yet; gives a number to open
   * with. One there whose database was made, or that no way opens, is kept aside and replaced,
   * logged to `log`.
   */
  createKeyFile?(
    path: string,
    name: string,
    encryption: EncryptionWire,
    pageSize: number,
    log?: CallLog,
  ): number;
  /** The encryption build: unlocks a key file ahead of the open; gives a number to open with. */
  unlockKeyFile?(keyFile: Uint8Array, encryption: EncryptionWire): number;
  /** The encryption build: forgets what `unlockKeyFile` gave. */
  forgetUnlocked?(unlocked: number): void;
  /** The encryption build: the challenge of a new key file, and the file it is for. */
  newFileChallenge?(): Asked;
  /** The encryption build: the copies of `spec/encryption.md` section 5.8. */
  encryptDatabaseFile?(path: string, name: string, encryption: EncryptionWire, log?: CallLog): void;
  decryptDatabaseFile?(path: string, encryption: EncryptionWire, log?: CallLog): void;
  changeFileKey?(path: string, current: EncryptionWire, next: EncryptionWire, log?: CallLog): void;
}

/** The log of a call with no database open: its entries go to `notify` as they happen. */
export interface CallLog {
  level: LogLevel;
  recordData: boolean;
  notify: (event: EngineEvent) => void;
}

/** The build `options` need: the encryption build, if any of them names it, or the default one. */
export function buildFor(options: {
  encryption?: { build: EncryptionBuild } | undefined;
  sync?: SyncWire | undefined;
  attachments?: { build: EncryptionBuild } | undefined;
}): EncryptionBuild | undefined {
  return options.encryption?.build ?? options.sync?.build ?? options.attachments?.build;
}

/** The URL of the glue next to this file. */
export const wasmGlueUrl = new URL("./wasm/cairndb_wasm.js", import.meta.url);

/** The URL of the wasm file next to this file. */
/**
 * @throws {InvalidValueError} if the WebAssembly file loaded from `file` for the encryption build
 * (its instance's `exports`) is not that build, such as the default build's file.
 */
export function checkEncryptionBuild(exports: unknown, file: string): void {
  if (typeof (exports as { keyFileForOpen?: unknown } | null)?.keyFileForOpen !== "function") {
    throw new InvalidValueError(
      "invalidValue",
      `${file} is not the encryption build's WebAssembly file: give \`encryption({ wasmUrl })\` the address of the encryption build's file, not the default build's`,
    );
  }
}

export const wasmFileUrl = new URL("./wasm/cairndb_wasm_bg.wasm", import.meta.url);

/** Imports the glue: the default build's, or the one at `glue` (the encryption build). */
export async function importGlue(glue: string = wasmGlueUrl.href): Promise<WasmModule> {
  return (await import(glue)) as WasmModule;
}
