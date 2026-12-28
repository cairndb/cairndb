/** The counts of memory that clients hold (`worker/memory.js`), without a relay. */
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { loadRules, TooMany } from "../worker/http.js";
import { RefusedUploads, Transfers, Unread } from "../worker/memory.js";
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
/** The id of the relay's ping, `[60, id]` in CBOR, sent after a message. */
function pinged(sent: Uint8Array[] | undefined): number {
  assert.equal(sent?.length, 2);
  const bytes = Buffer.from(sent[1] as Uint8Array);
  for (const [head, length] of [
    [0x1a, 4],
    [0x19, 2],
    [0x18, 1],
  ] as const) {
    if (bytes[3] === head) return bytes.readUIntBE(4, length);
  }
  return bytes[3] as number;
}

test("an address leaves two of the largest replies unread, and has room again once it reads", () => {
  const unread = new Unread();
  const first = pinged(unread.send(1, 7, true, reply(1, 6 * MIB), 0));
  assert.equal(unread.send(1, 7, true, reply(9, 6 * MIB), 0)?.length, 2);
  // Another connection of the same address counts with it.
  const refused = unread.send(2, 7, true, reply(2, 5 * MIB), 0);
  assert.equal(refused?.length, 1);
  assert.ok((refused?.[0]?.byteLength ?? 0) < 100, "a refusal");
  // Small replies are never refused, and another address has its own.
  assert.equal(unread.send(2, 7, true, reply(3, 100), 0)?.length, 1);
  assert.equal(unread.send(3, 8, true, reply(4, 5 * MIB), 0)?.length, 2);
  assert.equal(unread.until(), 5 * MINUTE);
  unread.read(1, first, 1);
  assert.equal(unread.send(2, 7, true, reply(5, 6 * MIB), 1)?.length, 2);
  unread.forget(2);
  assert.equal(unread.send(1, 7, true, reply(6, 6 * MIB), 1)?.length, 2);
});

test("a connection that does not read ends", () => {
  const unread = new Unread();
  const pings = [1, 2, 3].map((id) => pinged(unread.send(1, 7, true, reply(id, MIB), 0)));
  assert.deepEqual(unread.late(5 * MINUTE - 1), []);
  assert.deepEqual(unread.late(5 * MINUTE), [1]);
  // One that reads has longer, but not for ever.
  unread.read(1, pings[0] as number, 4 * MINUTE);
  assert.deepEqual(unread.late(9 * MINUTE - 1), []);
  unread.read(1, pings[1] as number, 14 * MINUTE);
  assert.deepEqual(unread.late(15 * MINUTE), [1]);
  // Small messages, such as news of others' changes, fill it too, on all connections together.
  let sent = 0;
  for (let id = 100; id < 132; id += 1) {
    while (unread.send(id, 9, true, reply(1, 8), 0)) sent += 256;
  }
  assert.ok(sent > MIB && sent < 3 * MIB, `${sent}`);
});

test("addresses that read nothing leave room for the others", () => {
  for (const [isLoggedIn, length, others] of [
    // Mailboxes and pings, without a login.
    [false, 16_000, 40],
    [false, 8, 40],
    [true, 8, 8],
    [true, 200_000, 12],
    [true, 6 * MIB, 12],
  ] as const) {
    const unread = new Unread();
    for (let label = 1; label <= others; label += 1) {
      for (let id = label * 100; id < label * 100 + 32; id += 1) {
        for (let n = 0; n < 2_000; n += 1) {
          const sent = unread.send(id, label, isLoggedIn, reply(1, length), 0);
          if (!sent || (length > 8192 && sent.length === 1)) break;
        }
      }
    }
    // One that reads gets everything, whether it has logged in or not: news, a mailbox, a batch.
    const lengthOf = (known: boolean, n: number) => (n % 10 > 0 ? 100 : known ? 256 << 10 : 16_000);
    for (const known of [true, false]) {
      for (let n = 0; n < 2_000; n += 1) {
        const sent = unread.send(1, 999, known, reply(1, lengthOf(known, n)), 0);
        assert.ok(sent, `${isLoggedIn} ${length} ${known}: closed after ${n}`);
        if (n % 10 === 0) assert.equal(sent.length, 2, "not refused");
        if (sent.length === 2) unread.read(1, pinged(sent), 0);
      }
    }
  }
});

test("what a closed connection did not read counts until its socket is gone", () => {
  const unread = new Unread();
  for (const id of [1, 2]) {
    assert.equal(unread.send(id, 7, true, reply(1, 6 * MIB), 0)?.length, 2);
    unread.closing(id);
  }
  assert.equal(unread.send(3, 7, true, reply(1, 6 * MIB), 0)?.length, 1, "refused");
  // It is not waited for, and a sleep does not forget it.
  assert.equal(unread.until(), Number.POSITIVE_INFINITY);
  const woken = new Unread();
  for (const id of [1, 2]) woken.restore(id, 7, unread.held(id), true);
  assert.equal(woken.send(3, 7, true, reply(1, 6 * MIB), 0)?.length, 1, "refused");
  woken.forget(1);
  assert.equal(woken.send(3, 7, true, reply(1, 6 * MIB), 0)?.length, 2);
});

test("what a client did not read counts for a time after it closed the connection", () => {
  const unread = new Unread();
  assert.equal(unread.lingers(1, 0), false);
  unread.send(1, 7, true, reply(1, 100), 0);
  assert.equal(unread.lingers(1, 0), false, "nothing was asked");
  unread.send(1, 7, true, reply(1, 6 * MIB), 0);
  unread.send(1, 7, true, reply(1, 6 * MIB), 0);
  assert.equal(unread.lingers(1, 1000), true);
  assert.equal(unread.send(2, 7, true, reply(1, 6 * MIB), 1000)?.length, 1, "refused");
  // 12 MiB at 16 KiB a second.
  assert.deepEqual(unread.late(12 * MINUTE), []);
  assert.deepEqual(unread.late(13 * MINUTE), [1]);
  assert.ok(unread.until() < 13 * MINUTE);
  unread.forget(1);
  assert.equal(unread.send(2, 7, true, reply(1, 6 * MIB), 0)?.length, 2);
});

test("a client cannot answer pings that it did not read", () => {
  const unread = new Unread();
  let sent = 0;
  for (let id = 1; id <= 100; id += 1) {
    const [first] = unread.send(1, 7, true, reply(1, 5 * MIB), 0) ?? [];
    if ((first?.byteLength ?? 0) > MIB) sent += 1;
    for (let guess = 0; guess < 200; guess += 1) unread.read(1, guess, 0);
  }
  assert.equal(sent, 2);
});

test("few refused uploads are read on", () => {
  const refused = new RefusedUploads();
  const places = [1, 2, 3, 4].map(() => refused.take(1));
  assert.equal(refused.take(1), undefined);
  places[0]?.();
  assert.ok(refused.take(1));
  for (let label = 2; label < 9; label += 1) for (let n = 0; n < 4; n += 1) refused.take(label);
  assert.equal(refused.take(20), undefined);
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
  assert.ok(!transfers.isShort(1));
  assert.ok(transfers.grow(1, 8 * MIB));
  assert.ok(transfers.isShort(1) && !transfers.grow(1, 1), "its share");
  transfers.shrink(1, MIB);
  assert.ok(transfers.grow(1, MIB));
  for (let label = 2; label < 9; label += 1) {
    for (const bytes of [4 * MIB, MIB]) while (transfers.grow(label, bytes));
  }
  assert.ok(transfers.grow(9, MIB), "others leave some free");
});

test("only a pong is read as one", () => {
  assert.equal(pong(ping(5)), undefined);
  assert.equal(pong(refusal(1)[1]), undefined);
  assert.equal(pong(new Uint8Array(20)), undefined);
});
