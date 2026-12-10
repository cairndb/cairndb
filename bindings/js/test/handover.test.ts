/** The results a tab's Worker gives its page after a change of leading tab (`handover.ts`). */
import assert from "node:assert/strict";
import { test } from "node:test";
import { Handover } from "../src/handover.ts";
import type { ChangeData, EngineEvent, RecordData } from "../src/protocol.ts";

const a: RecordData = { key: "a", values: { id: "a" }, inConflict: false };
const b: RecordData = { key: "b", values: { id: "b" }, inConflict: false };

function live(records: RecordData[]): EngineEvent {
  return { type: "live", subscription: 1, records, changes: [] };
}

test("after a restart, the first result carries the core's changes, or is not given", () => {
  const calls: [RecordData[], RecordData[]][] = [];
  const handover = new Handover((before, after) => {
    calls.push([before, after]);
    return after.length === before.length
      ? []
      : ([{ type: "added", record: b, index: 1 }] as ChangeData[]);
  });
  handover.started(1);
  const first = live([a]);
  assert.equal(handover.filter(first), first);
  handover.restarted(1);
  // The same result: not given again.
  assert.equal(handover.filter(live([a])), undefined);
  // Not restarted: given as the engine sent it, without asking the core.
  const second = live([a, b]);
  assert.equal(handover.filter(second), second);
  assert.equal(calls.length, 1);
  handover.restarted(1);
  handover.filter(live([a]));
  handover.restarted(1);
  const changed = handover.filter(live([a, b]));
  assert.deepEqual(changed?.type === "live" && changed.changes, [
    { type: "added", record: b, index: 1 },
  ]);
});

test("counts are compared as numbers, and an ended query is forgotten", () => {
  const handover = new Handover(() => assert.fail("not a list"));
  handover.started(1);
  const count = (n: number): EngineEvent => ({
    type: "live",
    subscription: 1,
    count: n,
    changes: [],
  });
  handover.filter(count(2));
  handover.restarted(1);
  assert.equal(handover.filter(count(2)), undefined);
  handover.restarted(1);
  assert.notEqual(handover.filter(count(3)), undefined);
  const ended: EngineEvent = {
    type: "ended",
    subscription: 1,
    error: { code: "storage", message: "x" },
  };
  assert.equal(handover.filter(ended), ended);
  handover.restarted(1);
  assert.notEqual(handover.filter(count(3)), undefined);
});

test("a result the core cannot compare throws, for the Worker to end the query", () => {
  const handover = new Handover(() => {
    throw new Error("unreadable");
  });
  handover.started(1);
  handover.filter(live([a]));
  handover.restarted(1);
  assert.throws(() => handover.filter(live([b])), /unreadable/);
});
