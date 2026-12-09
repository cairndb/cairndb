/**
 * Server rendering: there is no database on the server, so the hooks give `loading` and the
 * page shows its loading state. Hooks with Suspense on leave their boundary to the browser.
 */
import assert from "node:assert/strict";
import { test } from "node:test";
import { createElement, Suspense } from "react";
import { renderToReadableStream, renderToString } from "react-dom/server";
import {
  CairnDBProvider,
  type LiveResult,
  useConflicts,
  useCount,
  useDatabase,
  useQuery,
  useRecord,
} from "../src/index.ts";

function show(name: string, result: LiveResult<unknown>): string {
  return `${name}:${result.status}`;
}

function Page() {
  const parts = [
    show("query", useQuery("notes", { sort: [{ title: "asc" }] })),
    show("record", useRecord("notes", "a")),
    show("none", useRecord("notes", undefined)),
    show("count", useCount("notes")),
    show("conflicts", useConflicts("notes", "a")),
    `database:${useDatabase() === undefined ? "none" : "some"}`,
  ];
  return createElement("p", null, parts.join(" "));
}

test("on the server the hooks give loading", () => {
  const html = renderToString(
    createElement(CairnDBProvider, { database: undefined }, createElement(Page)),
  );
  assert.equal(
    html,
    "<p>query:loading record:loading none:ready count:loading conflicts:loading database:none</p>",
  );
});

test("without a provider the hooks give loading too", () => {
  const html = renderToString(createElement(Page));
  assert.match(html, /query:loading/);
});

function SuspenseList() {
  const notes = useQuery("notes", undefined, { suspense: true });
  return createElement("p", null, `${notes.data.length} notes`);
}

test("with Suspense the server renders the fallback and leaves the rest to the browser", async () => {
  const errors: unknown[] = [];
  const stream = await renderToReadableStream(
    createElement(
      CairnDBProvider,
      { database: undefined },
      createElement(
        Suspense,
        { fallback: createElement("p", null, "Loading notes") },
        createElement(SuspenseList),
      ),
    ),
    { onError: (error) => void errors.push(error) },
  );
  await stream.allReady;
  const html = await new Response(stream).text();
  assert.match(html, /Loading notes/);
  assert.doesNotMatch(html, /notes<\/p>$/);
  // React reports the error on the server and renders the boundary in the browser.
  assert.equal(errors.length, 1);
  assert.match(String(errors[0]), /no CairnDB database here/);
});
