/**
 * The hooks in a real browser: each case in `cases/` renders components with React Testing
 * Library against databases running in their Worker, and throws if a check fails.
 */
import { expect, test } from "@playwright/test";
import { caseNames } from "./case-names.ts";

/**
 * Whether the browser can keep databases in OPFS: Playwright's WebKit on Linux and Windows cannot.
 */
async function hasOpfs(page: import("@playwright/test").Page): Promise<boolean> {
  return page.evaluate(async () => {
    const source = `(async () => {
      try {
        const root = await navigator.storage.getDirectory();
        const file = await root.getFileHandle("opfs-probe", { create: true });
        const handle = await file.createSyncAccessHandle();
        handle.close();
        await root.removeEntry("opfs-probe");
        postMessage(true);
      } catch {
        postMessage(false);
      }
    })();`;
    const worker = new Worker(URL.createObjectURL(new Blob([source], { type: "text/javascript" })));
    return new Promise<boolean>((resolve) => {
      worker.onmessage = (event) => {
        worker.terminate();
        resolve(event.data === true);
      };
      // A worker that cannot start has no OPFS to offer either.
      worker.onerror = () => {
        worker.terminate();
        resolve(false);
      };
    });
  });
}

for (const name of caseNames) {
  test(name, async ({ page, browserName }) => {
    const problems: string[] = [];
    page.on("pageerror", (error) => problems.push(error.message));
    // React reports misuse of its APIs (such as `use`) as console errors in development.
    page.on("console", (message) => {
      if (message.type() === "error") problems.push(message.text());
    });
    await page.goto("/");
    await expect(page.locator("body[data-ready]")).toBeAttached();
    if (name.startsWith("a stored database")) {
      const opfs = await hasOpfs(page);
      // Only Playwright's WebKit may lack OPFS; every other browser must have it.
      test.skip(browserName === "webkit" && !opfs, "no OPFS sync access handles in this WebKit");
      expect(opfs).toBe(true);
    }
    await page.evaluate(
      (name) => (globalThis as unknown as { runCase: (n: string) => Promise<void> }).runCase(name),
      name,
    );
    expect(problems).toEqual([]);
  });
}
