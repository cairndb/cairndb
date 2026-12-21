/** The spec's attachment vectors through the package in a browser page. */
import { readdirSync, readFileSync } from "node:fs";
import { expect, test } from "@playwright/test";
import { ATTACHMENTS, storage, TESTING } from "./page.ts";

const folder = new URL("../../../spec/vectors/attachments/", import.meta.url);

test("attachment vectors", async ({ page }, info) => {
  const kept = await storage(page);
  // Only Playwright's WebKit on Windows may lack OPFS; it runs the vectors in memory.
  if (info.project.name !== "webkit") expect(kept).toBe("opfs");
  const files = readdirSync(folder)
    .filter((f) => f.endsWith(".json"))
    .sort()
    .map((f) => readFileSync(new URL(f, folder), "utf8"));
  const summary = await page.evaluate(
    async ({ TESTING, ATTACHMENTS, files, kept }) => {
      const testing = await import(TESTING);
      const { attachments } = await import(ATTACHMENTS);
      // A path on the test server, so TypeScript must not resolve it.
      const runner = "/bindings/js/browser-test/build/attachments.js";
      const { runAttachments } = await import(runner);
      let next = 0;
      return runAttachments(
        {
          createTestDatabase: (options: Record<string, unknown>) =>
            testing.createTestDatabase({
              ...options,
              storage: kept,
              name: `v${next++}`,
              attachments: attachments(),
            }),
          sync: testing.sync,
          setTime: testing.setTime,
          checkDerivedTables: testing.checkDerivedTables,
          entries: testing.entries,
          applyEntries: testing.applyEntries,
        },
        files.map((t: string) => JSON.parse(t)),
      );
    },
    { TESTING, ATTACHMENTS, files, kept },
  );
  const line = `${info.project.name} (${kept}): attachment vectors: ${files.length} files; passed ${summary.passed.length}`;
  console.log(line);
  info.annotations.push({ type: "result", description: line });
  expect(summary.failed).toEqual([]);
  expect(summary.passed.length).toBe(files.length);
});
