/**
 * The hooks' options, rendered on the server: `enabled: false` gives `loading`, and options out
 * of range are refused. How the options act on live queries is tested in `live.test.ts` and in
 * the browser.
 */
import assert from "node:assert/strict";
import { test } from "node:test";
import { createElement } from "react";
import { renderToString } from "react-dom/server";
import { CairnDBProvider, createHooks, type LiveOptions, useRecord } from "../src/index.ts";

/** The hook `Show` calls: the one `renderHook` was given. */
let shown: () => { status: string } = () => ({ status: "none" });

function Show() {
  return createElement("p", null, shown().status);
}

/** Renders a component that calls `hook` and shows its status. */
function renderHook(hook: () => { status: string }): string {
  shown = hook;
  return renderToString(
    createElement(CairnDBProvider, { database: undefined }, createElement(Show)),
  );
}

test("enabled: false gives loading, even with no key", () => {
  assert.equal(
    renderHook(() => useRecord("notes", undefined)),
    "<p>ready</p>",
  );
  assert.equal(
    renderHook(() => useRecord("notes", undefined, { enabled: false })),
    "<p>loading</p>",
  );
  assert.equal(
    renderHook(() => useRecord("notes", "a", { enabled: true })),
    "<p>loading</p>",
  );
});

test("enabled: false with suspense: true is refused", () => {
  // The types refuse this pair; a plain JavaScript caller can still pass it.
  const options = { suspense: true, enabled: false } as unknown as LiveOptions;
  assert.throws(() => renderHook(() => useRecord("notes", "a", options)), /enabled: false/);
});

test("retry out of range is refused", () => {
  for (const retry of [
    { times: -1 },
    { times: 1.5 },
    { times: 1, delay: -1 },
    { times: 1, delay: Number.NaN },
  ]) {
    assert.throws(() => renderHook(() => useRecord("notes", "a", { retry })), RangeError);
  }
  assert.equal(
    renderHook(() => useRecord("notes", "a", { retry: { times: 0 } })),
    "<p>loading</p>",
  );
});

test("keepUnused under a second, or not a number of milliseconds, is refused", () => {
  for (const keepUnused of [0, 999, Number.NaN, Number.POSITIVE_INFINITY]) {
    assert.throws(() => createHooks({ keepUnused }), RangeError);
  }
  assert.equal(typeof createHooks({ keepUnused: 1_000 }).useQuery, "function");
  assert.equal(typeof createHooks({ keepUnused: 60_000 }).useQuery, "function");
});
