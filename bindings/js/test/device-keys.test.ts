/**
 * The key store of the sync device keys in the wasm build (`spec/storage.md` section 15.1): keys
 * a browser's own key sealed are sealed again under the app's `deviceKeysKey` once it gives one.
 * The browser's key is a wasm handle, so this drives the build's `Db` and `Sync` as a Worker does.
 */
import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { before, describe, test } from "node:test";
import { nodeFs } from "../src/node-fs.ts";
import type { WasmSync } from "../src/sync-driver.ts";
import { importGlue, type WasmModule } from "../src/wasm.ts";
import { tempDir } from "./temp-dir.ts";
import { wasmMissing } from "./wasm-available.ts";

const BROWSERS = new Uint8Array(32).fill(1);
const APPS = new Uint8Array(32).fill(2);
const WRONG = new Uint8Array(32).fill(3);

const schemas = JSON.stringify([
  { version: 1, collections: { notes: { primaryKey: "id", fields: { id: { type: "string" } } } } },
]);
const transport = { connect() {}, close() {}, send() {}, blob() {} };

describe("the device keys' key store", { skip: wasmMissing() }, () => {
  let wasm: WasmModule;

  before(async () => {
    const build = new URL("../src/wasm/encryption/", import.meta.url);
    wasm = await importGlue(new URL("cairndb_wasm.js", build).href);
    wasm.initSync({ module: readFileSync(new URL("cairndb_wasm_bg.wasm", build)) });
    (globalThis as Record<string, unknown>).__cairndbNodeFs = nodeFs;
    wasm.installNodefs();
  });

  /** Runs `run` on the database in `dir` with a `Sync` that has the browser's key, or the app's. */
  function open<T>(
    dir: string,
    keys: { browsers?: "seals" | "opens"; keyWrap?: Uint8Array },
    run: (sync: WasmSync, db: object, config: object) => T,
  ): T {
    const db = new wasm.Db({
      name: "notes",
      schemas,
      path: join(dir, "a.cairndb"),
      recordPath: join(dir, "record.sqlite"),
    }) as unknown as { close(): void };
    // biome-ignore lint/style/noNonNullAssertion: the encryption build has these
    const sync = new wasm.Sync!();
    // biome-ignore lint/style/noNonNullAssertion: the encryption build has these
    const wrap = new wasm.SyncKeyWrap!(BROWSERS);
    try {
      if (keys.browsers === "seals") sync.setKeyWrap(wrap);
      if (keys.browsers === "opens") sync.setFormerKeyWrap(wrap);
      const config = {
        origin: "https://relay.example.org",
        transport,
        plainOnDisk: true,
        keyWrap: keys.keyWrap,
      };
      return run(sync, db, config);
    } finally {
      sync.free();
      wrap.free();
      db.close();
    }
  }

  const resume = (sync: WasmSync, db: object, config: object) => {
    assert.equal(sync.resume(db, config), true);
    return sync.fingerprint();
  };
  const unavailable = (error: unknown) => (error as { code?: string }).code === "keyUnavailable";

  /** The sealed values of the key store. */
  function sealedKeys(dir: string): Uint8Array[] {
    const record = new DatabaseSync(join(dir, "record.sqlite"), { readOnly: true });
    try {
      return record
        .prepare("SELECT value FROM sync_keys")
        .all()
        .map((row) => row.value as Uint8Array);
    } finally {
      record.close();
    }
  }

  test("keys the browser's own key sealed are sealed again under the app's key", () => {
    const dir = tempDir();
    const fingerprint = open(dir, { browsers: "seals" }, (sync, db, config) => {
      sync.create(db, config);
      return sync.fingerprint();
    });
    const old = sealedKeys(dir);
    assert.ok(old.length > 0);

    const noOldCopy = () => {
      for (const name of readdirSync(dir)) {
        const bytes = readFileSync(join(dir, name));
        for (const value of old) assert.equal(bytes.indexOf(value), -1, `an old copy in ${name}`);
      }
    };
    open(dir, { browsers: "opens", keyWrap: APPS }, (sync, db, config) => {
      assert.equal(resume(sync, db, config), fingerprint);
      noOldCopy();
    });
    noOldCopy();
    // The app's key opens them alone, and the browser's no longer does.
    assert.equal(open(dir, { keyWrap: APPS }, resume), fingerprint);
    assert.throws(() => open(dir, { browsers: "seals" }, resume), unavailable);
  });

  test("the keys a database had before its own are sealed under the app's key too", () => {
    const dir = tempDir();
    open(dir, {}, (sync, db, config) => void sync.create(db, config));
    // As new keys after a copy or a restore leave it: the old keys in the key store, and their
    // fingerprint in the sync state (`earlierKeys`, key 11 of its CBOR map).
    const earlier = new Uint8Array(32).fill(0xab);
    const hex = Buffer.from(earlier).toString("hex");
    const record = new DatabaseSync(join(dir, "record.sqlite"));
    const parts = record.prepare("SELECT identifier FROM sync_keys").all();
    const seeds = parts.map((_, i) => new Uint8Array(32).fill(0xc0 + i));
    for (const [i, part] of parts.entries()) {
      const own = Buffer.from(part.identifier as Uint8Array).toString();
      const identifier = Buffer.from(own.replace(/\/[0-9a-f]{64}\//, `/${hex}/`));
      assert.notEqual(identifier.toString(), own);
      record
        .prepare("INSERT INTO sync_keys (identifier, value) VALUES (?, ?)")
        .run(identifier, Buffer.concat([Uint8Array.of(0), seeds[i] as Uint8Array]));
    }
    record.close();
    const database = new DatabaseSync(join(dir, "a.cairndb"));
    const row = database.prepare("SELECT value FROM cairn_meta WHERE name = 'syncState'").get();
    const state = Buffer.from((row?.value as Uint8Array | undefined) ?? [0xa0]);
    assert.equal(state.length, 1, "a new database's sync state is an empty map");
    const changed = Buffer.concat([
      Uint8Array.of(0xa1, 11, 0x81, 0x82, 0x58, 32),
      earlier,
      Uint8Array.of(1),
    ]);
    database
      .prepare("INSERT OR REPLACE INTO cairn_meta (name, value) VALUES ('syncState', ?)")
      .run(changed);
    database.close();

    const kept = () =>
      readdirSync(dir).flatMap((name) => {
        const bytes = readFileSync(join(dir, name));
        return seeds.filter((seed) => bytes.indexOf(seed) !== -1).map(() => name);
      });
    assert.equal(kept().length, seeds.length);
    open(dir, { keyWrap: APPS }, resume);
    assert.deepEqual(kept(), []);
    assert.equal(sealedKeys(dir).length, 2 * seeds.length, "none was removed");
  });

  test("a wrong app key still fails, and changes nothing", () => {
    const dir = tempDir();
    const fingerprint = open(dir, { keyWrap: APPS }, (sync, db, config) => {
      sync.create(db, config);
      return sync.fingerprint();
    });
    const kept = sealedKeys(dir);
    assert.throws(() => open(dir, { browsers: "opens", keyWrap: WRONG }, resume), unavailable);
    assert.deepEqual(sealedKeys(dir), kept);
    assert.equal(open(dir, { browsers: "opens", keyWrap: APPS }, resume), fingerprint);
  });
});
