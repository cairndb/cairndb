/** The test page the browser tests load, the package's paths on the test server, and OPFS. */
import type { Page } from "@playwright/test";

/** The page every test loads the package from. */
export const PAGE = "/bindings/js/browser-test/index.html";

/** The package on the test server: a path, so TypeScript must not resolve it. */
export const PACKAGE = "/bindings/js/dist/browser.js";

/** `cairndb/testing` on the test server. */
export const TESTING = "/bindings/js/dist/testing-browser.js";

/** `cairndb/sync` on the test server. */
export const SYNC = "/bindings/js/dist/sync-setup.js";

/** `cairndb/attachments` on the test server. */
export const ATTACHMENTS = "/bindings/js/dist/attachments-setup.js";

/** Loads the test page; gives the storage databases there can use: OPFS if it works. */
export async function storage(page: Page): Promise<"opfs" | "memory"> {
  await page.goto(PAGE);
  return (await hasOpfs(page)) ? "opfs" : "memory";
}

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
