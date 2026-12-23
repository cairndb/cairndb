/**
 * The spec's query and merge vectors through the package in a browser page: every database runs
 * in its Worker, stored in OPFS where the browser has it.
 */
import { readdirSync, readFileSync } from "node:fs";
import { expect, test } from "@playwright/test";
import { hasOpfs, PAGE } from "./page.ts";

const vectors = new URL("../../../spec/vectors/", import.meta.url);

function texts(dir: string): string[] {
  const url = new URL(dir, vectors);
  return readdirSync(url)
    .filter((f) => f.endsWith(".json"))
    .sort()
    .map((f) => readFileSync(new URL(f, `${url.href}/`), "utf8"));
}

// The two take the longest of all browser tests, so they run side by side.
test.describe.configure({ mode: "parallel" });

for (const kind of ["query", "merge"] as const) {
  test(`${kind} vectors`, async ({ page }, info) => {
    // About a hundred databases, each opened in OPFS: Firefox needs over 5 minutes on a busy PC.
    test.setTimeout(900_000);
    await page.goto(PAGE);
    const opfs = await hasOpfs(page);
    // Only Playwright's WebKit on Windows may lack OPFS; it runs the vectors in memory.
    if (info.project.name !== "webkit") expect(opfs).toBe(true);
    const files = texts(kind);
    const datasets = kind === "query" ? texts("query/datasets") : [];
    const summary = await page.evaluate(
      async ({ kind, files, datasets, opfs }) => {
        // Paths on the test server, so TypeScript must not resolve them.
        const load = (path: string) => import(path);
        const testing = await load("/bindings/js/dist/testing-browser.js");
        const runner = await load("/bindings/js/browser-test/build/runner.js");
        let next = 0;
        const api = {
          createTestDatabase: (options: Record<string, unknown>) =>
            testing.createTestDatabase({
              ...options,
              ...(opfs ? { storage: "opfs", name: `v${next++}` } : {}),
            }),
          sync: testing.sync,
          setTime: testing.setTime,
          checkDerivedTables: testing.checkDerivedTables,
          explain: testing.explain,
          rules: "/bindings/js/browser-test/rules.js",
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
        const vectors = files.map((t: string) => runner.parseJson(t));
        const sets = new Map(
          datasets.map((t: string) => {
            const d = runner.parseJson(t) as { name: string };
            return [d.name, d];
          }),
        );
        const s = await runner.runAll(api, kind, vectors, sets);
        return {
          files: s.files,
          passed: s.passed.length,
          live: s.live.length,
          migrate: s.passed.filter((id: string) => id.startsWith("migrate-")).length,
          text: s.text.length,
          failed: s.failed,
        };
      },
      { kind, files, datasets, opfs },
    );
    const line = `${info.project.name} (${opfs ? "OPFS" : "memory"}): ${kind} vectors: ${summary.files} files; passed ${summary.passed} (migrate ${summary.migrate}), live ${summary.live}, skipped text ${summary.text}; failed ${summary.failed.map((f: { id: string }) => f.id).join(", ") || "none"}`;
    console.log(line);
    info.annotations.push({ type: "result", description: line });
    expect(summary.failed).toEqual([]);
    expect(summary.passed + summary.live + summary.text).toBe(summary.files);
    if (kind === "merge") expect(summary.migrate).toBe(24);
  });
}
