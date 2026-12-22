/**
 * A snapshot's download that breaks off (`spec/sync.md` section 8.4): it goes on from the bytes
 * held, a bounded number of times, and says whether bytes came when it fails.
 */
import assert from "node:assert/strict";
import { afterEach, test } from "node:test";
import { type BlobAnswer, BlobClient } from "../src/sync-blobs.ts";

const realFetch = globalThis.fetch;
afterEach(() => {
  globalThis.fetch = realFetch;
});

/** A body of `bytes` that then breaks off. */
function cutAfter(bytes: Uint8Array): ReadableStream<Uint8Array> {
  let sent = false;
  return new ReadableStream({
    pull(controller) {
      if (sent || bytes.length === 0) return controller.error(new TypeError("terminated"));
      sent = true;
      controller.enqueue(bytes);
    },
  });
}

/**
 * Downloads `blob` from a relay that answers the requests in turn: with that many bytes and a
 * break, with a status, never, or whole once `turns` are over. Gives the answer and what was
 * asked.
 */
async function download(
  blob: Uint8Array,
  turns: ({ bytes: number } | { status: number } | "hangs")[],
  transferTimeout = 300_000,
  sessionToken: () => string | undefined = () => undefined,
): Promise<{ answer: BlobAnswer; asked: string[]; tokens: string[] }> {
  const asked: string[] = [];
  const tokens: string[] = [];
  globalThis.fetch = (async (_url: URL, init: RequestInit) => {
    const { range, authorization } = init.headers as { range: string; authorization: string };
    tokens.push(authorization);
    const turn = turns[asked.length];
    asked.push(range);
    if (turn === "hangs") {
      return new Promise((_, reject) => {
        init.signal?.addEventListener("abort", () => reject(new Error("aborted")));
      });
    }
    if (turn && "status" in turn) return new Response(null, { status: turn.status });
    const [first, last] = range.slice("bytes=".length).split("-").map(Number) as [number, number];
    const body = blob.slice(first, last + 1);
    return new Response(turn ? cutAfter(body.slice(0, turn.bytes)) : body, {
      status: 206,
      headers: { "content-range": `bytes ${first}-${last}/${blob.length}` },
    });
  }) as typeof fetch;
  const client = new BlobClient({
    relay: "https://relay.example.org",
    appToken: () => undefined,
    sessionToken,
    signal: new AbortController().signal,
    transferTimeout,
    resumeWait: 0,
  });
  const request = { id: 1, token: "t", syncId: "aa", address: "bb", kind: "get" } as const;
  // The client's own timers do not keep Node running.
  const running = setInterval(() => {}, 1000);
  const answer = await client.run({ ...request, size: blob.length });
  clearInterval(running);
  return { answer, asked, tokens };
}

const TEN = Uint8Array.from({ length: 10 }, (_, i) => i);

test("a download that breaks off goes on from the bytes held", async () => {
  const turns = [{ bytes: 3 }, { status: 503 }, { bytes: 0 }, { bytes: 5 }];
  const { answer, asked } = await download(TEN, turns);
  assert.deepEqual(answer, { ok: true, bytes: TEN });
  const ranges = ["bytes=0-9", "bytes=3-9", "bytes=3-9", "bytes=3-9", "bytes=8-9"];
  assert.deepEqual(asked, ranges);
});

test("a download that keeps breaking off ends, unless enough comes each time", async () => {
  const none = Array.from({ length: 20 }, () => ({ bytes: 0 }));
  const { answer, asked } = await download(TEN, [{ bytes: 3 }, ...none]);
  assert.deepEqual(answer, { ok: false, brokenOff: true });
  assert.equal(asked.length, 7);

  const part = 64 * 1024;
  const large = new Uint8Array(12 * part).fill(7);
  const parts = Array.from({ length: 11 }, () => ({ bytes: part }));
  const whole = await download(large, parts);
  assert.deepEqual(whole.answer, { ok: true, bytes: large });
  assert.equal(whole.asked.length, 12);
});

test("a download the relay stops answering does not go on for long", async () => {
  const hangs = Array.from({ length: 20 }, () => "hangs" as const);
  const { answer, asked } = await download(TEN, [{ bytes: 3 }, ...hangs], 20);
  assert.deepEqual(answer, { ok: false, brokenOff: true });
  assert.ok(asked.length <= 3, `${asked.length} requests`);
});

test("a download whose session token ended goes on with the next login's", async () => {
  // No login, asked three times, then one: the token of the first request ended meanwhile.
  let asks = 0;
  const login = () => (++asks > 3 ? "new" : undefined);
  const turns = [{ bytes: 3 }, { status: 401 }];
  const { answer, asked, tokens } = await download(TEN, turns, 60_000, login);
  assert.deepEqual(answer, { ok: true, bytes: TEN });
  assert.deepEqual(asked, ["bytes=0-9", "bytes=3-9", "bytes=3-9"]);
  assert.deepEqual(tokens, ["Bearer t", "Bearer t", "Bearer new"]);

  // Each request takes the token of its time, with no refusal first.
  const next = await download(TEN, [{ bytes: 3 }], 60_000, () => "new");
  assert.deepEqual(next.tokens, ["Bearer t", "Bearer new"]);

  // No login comes: it ends after `transferTimeout`.
  const never = await download(TEN, turns, 20);
  assert.deepEqual(never.answer, { ok: false, brokenOff: true });
  assert.equal(never.asked.length, 2);
});

test("a download that breaks after its last byte is whole", async () => {
  const { answer, asked } = await download(TEN, [{ bytes: 10 }]);
  assert.deepEqual(answer, { ok: true, bytes: TEN });
  assert.equal(asked.length, 1);
});

test("a download whose requests run out on a bad link broke off", async () => {
  // 32 requests for 1 MiB; two of three bring nothing.
  const turns = Array.from({ length: 60 }, (_, i) => ({ bytes: i % 3 ? 0 : 64 * 1024 }));
  const { answer, asked } = await download(new Uint8Array(1024 * 1024), turns);
  assert.deepEqual(answer, { ok: false, brokenOff: true });
  assert.equal(asked.length, 32);
});

test("a 200 to a request for the rest is a failure, not wrong bytes", async () => {
  const { answer } = await download(TEN, [{ bytes: 3 }, { status: 200 }]);
  assert.deepEqual(answer, { ok: false, brokenOff: true });
});

test("a download that fails says whether bytes came before", async () => {
  const refused = await download(TEN, [{ bytes: 3 }, { status: 404 }]);
  assert.deepEqual(refused.answer, { ok: false, brokenOff: true });
  assert.equal(refused.asked.length, 2, "a refusal is not asked again");
  for (const turn of [{ bytes: 0 }, { status: 503 }, { status: 404 }]) {
    const { answer, asked } = await download(TEN, [turn]);
    assert.deepEqual(answer, { ok: false });
    assert.equal(asked.length, 1, "nothing came: the host asks again");
  }
});
