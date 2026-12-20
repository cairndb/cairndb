/**
 * The README's quickstart and React example, as written (`generated/app.tsx`), in a real browser:
 * the page must run without an error, log the live query's result and the conflict before and
 * after it is resolved, and render the reorder list.
 */
import { expect, test } from "@playwright/test";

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

test("the README quickstart and React example run as written", async ({ page, browserName }) => {
  const problems: string[] = [];
  const logs: unknown[] = [];
  page.on("pageerror", (error) => problems.push(error.message));
  page.on("console", (message) => {
    const label = /^(reorder|in conflict|still in conflict):/.exec(message.text())?.[1];
    if (message.type() === "error") problems.push(message.text());
    else if (label) {
      message
        .args()[1]
        ?.jsonValue()
        .then((value) => logs.push([label, value]), problems.push.bind(problems));
    }
  });
  await page.goto("/");
  // Playwright's WebKit has no working OPFS sync access handles, and the database lives in
  // OPFS. Every other browser must run the test.
  const opfs = await hasOpfs(page);
  test.skip(browserName === "webkit" && !opfs, "no OPFS sync access handles in this WebKit");
  expect(opfs).toBe(true);
  await expect(page.getByRole("listitem")).toHaveText(["Matcha"], { timeout: 30_000 });
  // The live query logged its result: only the product low on stock.
  await expect.poll(() => logs).toContainEqual(["reorder", ["Matcha"]]);
  // The conflict arose, and the choice reached the other device.
  await expect.poll(() => logs).toContainEqual(["in conflict", ["tea"]]);
  await expect.poll(() => logs).toContainEqual(["still in conflict", []]);
  expect(problems).toEqual([]);
});
