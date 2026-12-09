/**
 * Browser tests: the package in Chromium, Firefox and WebKit, headless. Build first
 * (`pnpm run build:wasm`, `pnpm run build`, `pnpm run build:browser-test`), then
 * `pnpm run test:browser`.
 *
 * WebKit here is Playwright's build of WebKit, not Safari. On Windows it lacks OPFS sync access
 * handles, so its tests keep databases in memory.
 */
import { defineConfig, devices } from "@playwright/test";

export default defineConfig({
  testDir: "browser-test",
  timeout: 300_000,
  fullyParallel: false,
  workers: 1,
  reporter: [["list"]],
  use: { baseURL: "http://localhost:4173", headless: true },
  webServer: {
    command: "node browser-test/server.ts",
    url: "http://localhost:4173/bindings/js/browser-test/index.html",
    reuseExistingServer: false,
  },
  projects: [
    { name: "chromium", use: { ...devices["Desktop Chrome"] } },
    { name: "firefox", use: { ...devices["Desktop Firefox"] } },
    { name: "webkit", use: { ...devices["Desktop Safari"] } },
  ],
});
