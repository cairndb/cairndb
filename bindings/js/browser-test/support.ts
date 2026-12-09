/** Helpers shared by the browser tests. */
import type { Page } from "@playwright/test";

/** The page every test loads the package from. */
export const PAGE = "/bindings/js/browser-test/index.html";

/**
 * Whether the browser can keep databases in OPFS: a Worker opens a file there with a sync
 * access handle. Playwright's WebKit on Windows has the method but fails when it is called.
 */
export async function hasOpfs(page: Page): Promise<boolean> {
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
    });
  });
}
