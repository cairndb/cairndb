/**
 * The spec's storage vectors through the package in a browser page: each database runs in its
 * Worker, stored in OPFS where the browser has it.
 */
import { readdirSync, readFileSync } from "node:fs";
import { expect, test } from "@playwright/test";
import { hasOpfs, PAGE } from "./support.ts";

const folder = new URL("../../../spec/vectors/storage/", import.meta.url);

test("storage vectors", async ({ page }, info) => {
  await page.goto(PAGE);
  const opfs = await hasOpfs(page);
  // Only Playwright's WebKit on Windows may lack OPFS; it runs the vectors in memory.
  if (info.project.name !== "webkit") expect(opfs).toBe(true);
  const files = readdirSync(folder)
    .filter((f) => f.endsWith(".json"))
    .sort()
    .map((f) => readFileSync(new URL(f, folder), "utf8"));
  const summary = await page.evaluate(
    async ({ files, opfs }) => {
      // Paths on the test server, so TypeScript must not resolve them.
      const load = (path: string) => import(path);
      const testing = await load("/bindings/js/dist/testing-browser.js");
      const runner = await load("/bindings/js/browser-test/build/runner.js");
      const storage = await load("/bindings/js/browser-test/build/storage.js");
      const api = {
        createTestDatabase: (options: Record<string, unknown>) =>
          testing.createTestDatabase({ ...options, ...(opfs ? { storage: "opfs" } : {}) }),
        setTime: testing.setTime,
        checkDerivedTables: testing.checkDerivedTables,
        deviceId: testing.deviceId,
        entries: testing.entries,
        applyEntries: testing.applyEntries,
        async cleanup() {
          if (!opfs) return;
          const root = await navigator.storage.getDirectory();
          for (let attempt = 0; ; attempt++) {
            try {
              await root.removeEntry("cairndb", { recursive: true });
              return;
            } catch (error) {
              if ((error as DOMException).name === "NotFoundError") return;
              // A closed database's Worker may still be releasing its files.
              if (attempt >= 20) throw error;
              await new Promise((r) => setTimeout(r, 100));
            }
          }
        },
      };
      const s = await storage.runStorage(
        api,
        files.map((t: string) => runner.parseJson(t)),
      );
      return {
        files: s.files,
        passed: s.passed.length,
        fileChecks: s.fileChecks,
        failed: s.failed,
      };
    },
    { files, opfs },
  );
  const line = `${info.project.name} (${opfs ? "OPFS" : "memory"}): storage vectors: ${summary.files} files; passed ${summary.passed}; failed ${summary.failed.map((f: { id: string }) => f.id).join(", ") || "none"}; ${summary.fileChecks} file checks left to the Rust runner`;
  console.log(line);
  info.annotations.push({ type: "result", description: line });
  expect(summary.failed).toEqual([]);
  expect(summary.passed).toBe(summary.files);
});
