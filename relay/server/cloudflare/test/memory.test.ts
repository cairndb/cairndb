/** The counts of memory that clients hold (`worker/memory.js`), without a relay. */
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { loadRules, TooMany } from "../worker/http.js";
import { Transfers, Unread } from "../worker/memory.js";
import { initSync, ping, pong, refusal } from "../worker/pkg/cairndb_relay_cloudflare.js";

const wasm = new URL("../worker/pkg/cairndb_relay_cloudflare_bg.wasm", import.meta.url);
initSync({ module: readFileSync(fileURLToPath(wasm)) });
loadRules();

const MIB = 1 << 20;
const MINUTE = 60_000;
/** A message of `length` bytes that answers the request `id`, as CBOR: `[1, id, bytes]`. */
function reply(id: number, length: number): Uint8Array {
  const bytes = new Uint8Array(length);
  bytes.set([0x83, 0x01, id, 0x5a]);
  new DataView(bytes.buffer).setUint32(4, length - 8);
  return bytes;
}
/** The id of the relay's ping among what is sent after a message. */
function pinged(sent: Uint8Array[] | undefined): number {
  assert.equal(sent?.length, 2);
  // `[type, id]`: a pong with the same id is what a device answers.
  for (let id = 1; id < 1000; id += 1) {
    if (Buffer.compare(ping(id), sent[1] as Uint8Array) === 0) return id;
  }
  throw new Error("no ping");
}

test("an address leaves two of the largest replies unread, and has room again once it reads", () => {
  const unread = new Unread();
  const first = pinged(unread.send(1, 7, reply(1, 6 * MIB), 0));
  assert.equal(unread.send(1, 7, reply(9, 6 * MIB), 0)?.length, 2);
  // Another connection of the same address counts with it.
  const refused = unread.send(2, 7, reply(2, 5 * MIB), 0);
  assert.equal(refused?.length, 1);
  assert.ok((refused?.[0]?.byteLength ?? 0) < 100, "a refusal");
  // Small replies are never refused, and another address has its own.
  assert.equal(unread.send(2, 7, reply(3, 100), 0)?.length, 1);
  assert.equal(unread.send(3, 8, reply(4, 5 * MIB), 0)?.length, 2);
  assert.equal(unread.until(), 5 * MINUTE);
  unread.read(1, first, 1);
  assert.equal(unread.send(2, 7, reply(5, 6 * MIB), 1)?.length, 2);
  unread.forget(2);
  assert.equal(unread.send(1, 7, reply(6, 6 * MIB), 1)?.length, 2);
});

test("a connection that does not read ends", () => {
  const unread = new Unread();
  unread.send(1, 7, reply(1, MIB), 0);
  assert.deepEqual(unread.late(5 * MINUTE - 1), []);
  assert.deepEqual(unread.late(5 * MINUTE), [1]);
  // Small messages, such as news of others' changes, fill it too.
  let sent = 0;
  while (unread.send(2, 8, reply(1, 4_000), 0)) sent += 4_000;
  assert.ok(sent > MIB / 2 && sent <= MIB, `${sent}`);
});

test("transfers are limited by address, by session and by memory", () => {
  const transfers = new Transfers(3);
  const back = transfers.take(1, "a");
  transfers.take(1, "a");
  assert.throws(() => transfers.take(2, "a"), TooMany);
  transfers.take(1, "b");
  assert.throws(() => transfers.take(1, "c"), TooMany);
  back();
  back();
  transfers.take(1, "c");
  assert.throws(() => transfers.take(1, "d"), TooMany, "given back once");
  assert.ok(transfers.grow(32 * MIB));
  assert.ok(!transfers.grow(1));
  transfers.shrink(MIB);
  assert.ok(transfers.grow(MIB));
});

test("only a pong is read as one", () => {
  assert.equal(pong(ping(5)), undefined);
  assert.equal(pong(refusal(1)[1]), undefined);
  assert.equal(pong(new Uint8Array(20)), undefined);
});
