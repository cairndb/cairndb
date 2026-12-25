/** How a tab answers when sync asks for the relay's admission token. */
import assert from "node:assert/strict";
import { test } from "node:test";
import { AdmissionAnswers } from "../src/sync-admission.ts";

test("calls for one database share a call under way, but not one that hangs", (t) => {
  t.mock.timers.enable({ apis: ["Date"] });
  const calls: string[] = [];
  const answers = new AdmissionAnswers(
    (syncId) => {
      calls.push(syncId);
      return new Promise(() => {});
    },
    async () => {},
    () => {},
  );
  answers.asked("a");
  answers.asked("a");
  answers.asked("b");
  assert.deepEqual(calls, ["a", "b"]);
  // Sync gives up after 30 seconds, and may ask again at once when the app wants it.
  t.mock.timers.tick(30_000);
  answers.asked("a");
  assert.deepEqual(calls, ["a", "b", "a"]);
});

test("once a call ended, the next asks the app again", async () => {
  let calls = 0;
  const given: unknown[] = [];
  const answers = new AdmissionAnswers(
    () => new Uint8Array([++calls]),
    async (request) => given.push(request),
    () => {},
  );
  for (const times of [1, 2]) {
    answers.asked("a");
    await new Promise((resolve) => setImmediate(resolve));
    assert.equal(calls, times);
    assert.equal(given.length, times);
  }
});
