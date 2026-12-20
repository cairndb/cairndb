/**
 * The to-do app as a person uses it: add items, tick one, delete one, and find the list again
 * after a reload, since it is kept in the browser's origin private file system.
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

test("add, tick, delete, and keep the list after a reload", async ({ page, browserName }) => {
  const problems: string[] = [];
  page.on("pageerror", (error) => problems.push(error.message));
  page.on("console", (message) => {
    if (message.type() === "error") problems.push(message.text());
  });
  await page.goto("/");
  // Playwright's WebKit has no working OPFS sync access handles, and the list lives in OPFS.
  // Every other browser must run the test.
  const opfs = await hasOpfs(page);
  test.skip(browserName === "webkit" && !opfs, "no OPFS sync access handles in this WebKit");
  expect(opfs).toBe(true);

  const input = page.getByLabel("New item");
  await expect(page.getByText("Nothing to do.")).toBeVisible({ timeout: 30_000 });
  for (const title of ["Buy tea", "Water the plants"]) {
    await input.fill(title);
    await page.getByRole("button", { name: "Add" }).click();
    await expect(page.getByText(title)).toBeVisible();
  }
  await expect(page.getByText("2 items left")).toBeVisible();

  // The box shows the stored state, so it is ticked once the write comes back through the query.
  const tea = page.getByRole("checkbox", { name: "Buy tea" });
  await tea.click();
  await expect(tea).toBeChecked();
  await expect(page.getByText("1 item left")).toBeVisible();

  await page
    .getByRole("listitem")
    .filter({ hasText: "Water the plants" })
    .getByRole("button", { name: "Delete" })
    .click();
  await expect(page.getByText("Water the plants")).toHaveCount(0);
  await expect(page.getByText("0 items left")).toBeVisible();

  await page.reload();
  await expect(page.getByRole("checkbox", { name: "Buy tea" })).toBeChecked({ timeout: 30_000 });
  await expect(page.getByRole("listitem")).toHaveCount(1);
  expect(problems).toEqual([]);
});
