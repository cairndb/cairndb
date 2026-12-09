/**
 * Exits 0 if Playwright can start headless Chromium, Firefox and WebKit, 1 if not.
 *
 * Run: node scripts/browsers-installed.ts
 */
import { chromium, firefox, webkit } from "@playwright/test";

let ok = true;
for (const browser of [chromium, firefox, webkit]) {
  try {
    await (await browser.launch({ headless: true })).close();
  } catch {
    console.error(`${browser.name()} is not installed`);
    ok = false;
  }
}
process.exit(ok ? 0 : 1);
