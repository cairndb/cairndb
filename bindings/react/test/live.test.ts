/**
 * The live-query cache behind the hooks, with a fake live query and fake timers: sharing,
 * stopping, Suspense's first result, restarting after an error, and queries made from another
 * query's results. Also the cache key of a query, and `keepUnchanged` against the way
 * `spec/query.md` section 11 applies changes.
 */
import assert from "node:assert/strict";
import { mock, test } from "node:test";
import { keepUnchanged } from "../src/hooks.ts";
import {
  derivedStart,
  ERROR_KEPT_MS,
  liveEntry,
  queryKey,
  type Start,
  UNCLAIMED_MS,
} from "../src/live.ts";

/** A fake live query that counts its starts and stops, and lets the test send results. */
function fakeQuery() {
  const fake = {
    starts: 0,
    stops: 0,
    next: (_value: number) => {},
    fail: (_error: unknown) => {},
    start: ((next, fail) => {
      fake.starts++;
      fake.next = next;
      fake.fail = fail;
      return { unsubscribe: () => void fake.stops++ };
    }) as Start<number>,
  };
  return fake;
}

function status(promise: Promise<void>): unknown {
  return (promise as { status?: unknown }).status;
}

test("components with the same query share one live query, stopped after the last leaves", () => {
  mock.timers.enable({ apis: ["setTimeout"] });
  try {
    const db = {};
    const query = fakeQuery();
    const entry = liveEntry(db, "q", query.start);
    assert.equal(liveEntry(db, "q", query.start), entry);
    const leaveA = entry.subscribe(() => {});
    const leaveB = entry.subscribe(() => {});
    assert.equal(query.starts, 1);
    query.next(1);
    assert.deepEqual(entry.getSnapshot(), { status: "ready", data: 1, error: undefined });
    leaveA();
    mock.timers.tick(0);
    assert.equal(query.stops, 0, "one component still uses it");
    leaveB();
    // Strict Mode subscribes again at once: the query keeps running.
    const again = entry.subscribe(() => {});
    mock.timers.tick(0);
    assert.equal(query.stops, 0);
    again();
    mock.timers.tick(0);
    assert.equal(query.stops, 1);
    assert.notEqual(liveEntry(db, "q", query.start), entry, "a stopped query is made anew");
  } finally {
    mock.timers.reset();
  }
});

test("a query made in an abandoned render is dropped", () => {
  mock.timers.enable({ apis: ["setTimeout"] });
  try {
    const db = {};
    const query = fakeQuery();
    const entry = liveEntry(db, "q", query.start);
    mock.timers.tick(UNCLAIMED_MS);
    assert.equal(query.starts, 0);
    assert.notEqual(liveEntry(db, "q", query.start), entry);
  } finally {
    mock.timers.reset();
  }
});

test("Suspense's first result settles, and a waiting query is not stopped before it", () => {
  mock.timers.enable({ apis: ["setTimeout"] });
  try {
    const db = {};
    const query = fakeQuery();
    const entry = liveEntry(db, "q", query.start);
    const first = entry.firstResult();
    assert.equal(entry.firstResult(), first, "the same promise every time");
    assert.equal(status(first), undefined);
    // Another component with the same query mounts and leaves while the first result is slow.
    entry.subscribe(() => {})();
    mock.timers.tick(UNCLAIMED_MS * 3);
    assert.equal(query.stops, 0, "kept while the first result is awaited");
    query.next(7);
    assert.equal(status(first), "fulfilled");
    mock.timers.tick(UNCLAIMED_MS);
    assert.equal(query.stops, 1, "stopped once nobody claimed the result");
  } finally {
    mock.timers.reset();
  }
});

test("an error settles the first result, and the next component starts the query again", () => {
  mock.timers.enable({ apis: ["setTimeout"] });
  try {
    const db = {};
    const query = fakeQuery();
    const entry = liveEntry(db, "q", query.start);
    const first = entry.firstResult();
    query.fail(new Error("not valid"));
    assert.equal(status(first), "fulfilled");
    assert.equal(entry.getSnapshot().status, "error");
    const leave = entry.subscribe(() => {});
    assert.equal(query.starts, 2, "started again for the component that mounted");
    assert.equal(entry.getSnapshot().status, "loading");
    query.next(1);
    assert.equal(entry.getSnapshot().status, "ready");
    leave();
  } finally {
    mock.timers.reset();
  }
});

test("a start that throws gives the error state", () => {
  const entry = liveEntry({}, "q", () => {
    throw new Error("no such collection");
  });
  entry.subscribe(() => {})();
  const snapshot = entry.getSnapshot();
  assert.equal(snapshot.status, "error");
  assert.match(String(snapshot.error), /no such collection/);
});

test("an equal value keeps the result as it was", () => {
  const query = fakeQuery();
  const entry = liveEntry({}, "q", query.start, (a, b) => a % 10 === b % 10);
  let renders = 0;
  const leave = entry.subscribe(() => renders++);
  query.next(1);
  const before = entry.getSnapshot();
  query.next(11);
  assert.equal(entry.getSnapshot(), before);
  assert.equal(renders, 1);
  leave();
});

test("after Suspense shows a query's error, a component that mounts later starts it again", () => {
  mock.timers.enable({ apis: ["setTimeout"] });
  try {
    const db = {};
    const query = fakeQuery();
    const entry = liveEntry(db, "q", query.start);
    entry.firstResult();
    query.fail(new Error("not valid"));
    // A render throws the error to an error boundary, and React's own retry of that render
    // right after gets the same error, not a new query.
    entry.errorThrown();
    assert.equal(liveEntry(db, "q", query.start), entry);
    assert.equal(entry.getSnapshot().status, "error");
    assert.equal(query.starts, 1);
    // The boundary's "Try again" a moment later mounts the component anew: the query starts again.
    mock.timers.tick(ERROR_KEPT_MS);
    const again = liveEntry(db, "q", query.start);
    assert.notEqual(again, entry);
    assert.equal(again.getSnapshot().status, "loading");
    again.firstResult();
    assert.equal(query.starts, 2);
  } finally {
    mock.timers.reset();
  }
});

test("renders that throw a query's error again do not put off its release", () => {
  mock.timers.enable({ apis: ["setTimeout"] });
  try {
    const db = {};
    const query = fakeQuery();
    const entry = liveEntry(db, "q", query.start);
    entry.firstResult();
    query.fail(new Error("not valid"));
    entry.errorThrown();
    // "Try again" clicked several times within the window: each render throws the error again.
    for (let i = 0; i < 3; i++) {
      mock.timers.tick(ERROR_KEPT_MS / 4);
      assert.equal(liveEntry(db, "q", query.start), entry);
      entry.errorThrown();
    }
    mock.timers.tick(ERROR_KEPT_MS / 4);
    const again = liveEntry(db, "q", query.start);
    assert.notEqual(again, entry, "released one window after the first throw");
    again.firstResult();
    assert.equal(query.starts, 2);
  } finally {
    mock.timers.reset();
  }
});

test("a component that subscribes to a query already released renders again, with no second copy", () => {
  mock.timers.enable({ apis: ["setTimeout"] });
  try {
    const db = {};
    const query = fakeQuery();
    const entry = liveEntry(db, "q", query.start);
    entry.subscribe(() => {})();
    query.next(1);
    // A component renders with this query, then it is released before the component subscribes.
    const rendered = entry.getSnapshot();
    mock.timers.tick(0);
    assert.equal(query.stops, 1);
    let renders = 0;
    const leave = entry.subscribe(() => renders++);
    assert.equal(query.starts, 1, "the released query is not started again");
    assert.notEqual(entry.getSnapshot(), rendered, "a new snapshot, so React renders again");
    assert.equal(entry.getSnapshot().status, "loading", "not the stopped query's last result");
    assert.equal(renders, 1);
    leave();
    // That render finds the cache's query, which runs once.
    const current = liveEntry(db, "q", query.start);
    assert.notEqual(current, entry);
    current.subscribe(() => {});
    assert.equal(query.starts - query.stops, 1, "one copy running");
  } finally {
    mock.timers.reset();
  }
});

test("queries that differ only in values JSON cannot tell apart or cannot write have different keys", () => {
  const keys = [
    { n: null },
    { n: Number.NaN },
    { n: Number.POSITIVE_INFINITY },
    { n: Number.NEGATIVE_INFINITY },
    { n: "NaN" },
    { n: 1n },
    { n: "1" },
    { n: new Date(1) },
    { n: new Uint8Array([1]) },
    { n: [1] },
    { n: { "\u0000date": 1 } },
    { n: { "\u0000\u0000date": 1 } },
  ].map((where) => queryKey({ where }));
  assert.equal(new Set(keys).size, keys.length, keys.join("\n"));
  assert.equal(queryKey({ where: { n: Number.NaN } }), queryKey({ where: { n: Number.NaN } }));
});

type Row = { key: string; v: number };
const row = (key: string, v = 0): Row => ({ key, v });

test("a query made from another shares its live query, and both stop after the last leaves", () => {
  mock.timers.enable({ apis: ["setTimeout"] });
  try {
    const db = {};
    const query = fakeQuery();
    const record = () => liveEntry(db, "record", query.start);
    const source = record();
    const leaveRecord = source.subscribe(() => {});
    query.next(4);
    const doubled = liveEntry(
      db,
      "doubled",
      derivedStart(record, (n) => n * 2),
    );
    const leaveDoubled = doubled.subscribe(() => {});
    assert.equal(query.starts, 1, "one live query for both");
    assert.deepEqual(doubled.getSnapshot(), { status: "ready", data: 8, error: undefined });
    query.next(5);
    assert.equal(doubled.getSnapshot().data, 10);
    leaveRecord();
    mock.timers.tick(0);
    assert.equal(query.stops, 0, "the derived query still uses it");
    leaveDoubled();
    mock.timers.tick(0);
    mock.timers.tick(0);
    assert.equal(query.stops, 1);
  } finally {
    mock.timers.reset();
  }
});

test("a query made from another ends with its error, and starts again with it", () => {
  mock.timers.enable({ apis: ["setTimeout"] });
  try {
    const db = {};
    const query = fakeQuery();
    const start = derivedStart(
      () => liveEntry(db, "record", query.start),
      (n: number) => n + 1,
    );
    const derived = liveEntry(db, "plus", start);
    const leave = derived.subscribe(() => {});
    query.fail(new Error("gone"));
    assert.equal(derived.getSnapshot().status, "error");
    assert.match(String(derived.getSnapshot().error), /gone/);
    leave();
    // A component that uses it again starts both again, after the failed one was released.
    mock.timers.tick(0);
    const again = liveEntry(db, "plus", start);
    assert.notEqual(again, derived, "the failed query was released");
    again.subscribe(() => {});
    assert.equal(query.starts, 2);
    query.next(1);
    assert.equal(again.getSnapshot().data, 2);
  } finally {
    mock.timers.reset();
  }
});

test("a query made from a failed one fails, and starts again once its source restarts", () => {
  mock.timers.enable({ apis: ["setTimeout"] });
  try {
    const db = {};
    const query = fakeQuery();
    const source = () => liveEntry(db, "record", query.start);
    // The source failed, and a component still shows its error.
    const leaveSource = source().subscribe(() => {});
    query.fail(new Error("gone"));
    const derived = liveEntry(
      db,
      "plus",
      derivedStart(source, (n: number) => n + 1),
    );
    // Strict Mode: subscribe, leave, subscribe again.
    derived.subscribe(() => {})();
    const leave = derived.subscribe(() => {});
    assert.equal(derived.getSnapshot().status, "error");
    leave();
    leaveSource();
    mock.timers.tick(0);
    // Used again later: the source starts again, and so does the derived query.
    const again = liveEntry(
      db,
      "plus",
      derivedStart(source, (n: number) => n + 1),
    );
    again.subscribe(() => {});
    query.next(1);
    assert.deepEqual(again.getSnapshot(), { status: "ready", data: 2, error: undefined });
  } finally {
    mock.timers.reset();
  }
});

test("keepUnchanged keeps the objects of records that did not change", () => {
  const [a, b, c, d] = [row("a"), row("b"), row("c"), row("d")];
  // a moved to the end and changed, c removed, e added at the front.
  const records = [row("e"), row("b"), row("d"), row("a", 1)];
  const result = keepUnchanged([a, b, c, d], records, [
    { type: "removed", index: 2, key: "c" },
    { type: "added", index: 0, record: records[0] as never },
    { type: "moved", key: "a", from: 0, to: 3 },
    { type: "changed", index: 3, record: records[3] as never },
  ]);
  assert.deepEqual(result, records);
  assert.equal(result[1], b);
  assert.equal(result[2], d);
  assert.equal(result[3], records[3]);
});

test("keepUnchanged handles several moves and a result with every record shifted", () => {
  const [a, b, c] = [row("a"), row("b"), row("c")];
  const reversed = [row("c"), row("b"), row("a")];
  const result = keepUnchanged([a, b, c], reversed, [
    { type: "moved", key: "c", from: 2, to: 0 },
    { type: "moved", key: "b", from: 1, to: 1 },
    { type: "moved", key: "a", from: 0, to: 2 },
  ]);
  assert.deepEqual(result, reversed);
  assert.equal(result[0], c);
  assert.equal(result[2], a);
  // A diff after a change of tab lists every record whose index changed as moved.
  const shifted = [row("z"), row("a"), row("b"), row("c")];
  const after = keepUnchanged([a, b, c], shifted, [
    { type: "added", index: 0, record: shifted[0] as never },
    { type: "moved", key: "a", from: 0, to: 1 },
    { type: "moved", key: "b", from: 1, to: 2 },
    { type: "moved", key: "c", from: 2, to: 3 },
  ]);
  assert.deepEqual(after, shifted);
  assert.equal(after[1], a);
});

test("keepUnchanged falls back to the new records when the changes do not fit", () => {
  const records = [row("a"), row("b")];
  assert.equal(keepUnchanged([row("a")], records, []), records);
  assert.equal(keepUnchanged(undefined, records, []), records);
});
