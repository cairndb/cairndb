/**
 * The README's quickstart and React example, as written (`generated/app.tsx`), in a real browser:
 * the page must run without an error, log the live query's result and render the reorder list.
 */
import { expect, test } from "@playwright/test";

test("the README quickstart and React example run as written", async ({ page, browserName }) => {
  // Playwright's WebKit on Windows has OPFS sync access handles that fail when used, and the
  // database lives in OPFS. Every other browser must run the test.
  test.skip(
    browserName === "webkit" && process.platform === "win32",
    "Playwright's WebKit on Windows has no working OPFS",
  );

  const problems: string[] = [];
  const logs: unknown[] = [];
  page.on("pageerror", (error) => problems.push(error.message));
  page.on("console", (message) => {
    if (message.type() === "error") problems.push(message.text());
    else if (message.text().startsWith("reorder:")) {
      message
        .args()[1]
        ?.jsonValue()
        .then((value) => logs.push(value), problems.push.bind(problems));
    }
  });
  await page.goto("/");
  await expect(page.getByRole("listitem")).toHaveText(["Matcha"], { timeout: 30_000 });
  // The live query logged its result: only the product low on stock.
  await expect.poll(() => logs).toContainEqual(["Matcha"]);
  expect(problems).toEqual([]);
});
