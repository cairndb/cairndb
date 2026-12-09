/**
 * Browser tests: the hooks in Chromium, Firefox and WebKit, headless. Build first (the `cairndb`
 * package with its wasm, then `pnpm run build:browser-test`), then `pnpm run test:browser`.
 *
 * WebKit here is Playwright's build of WebKit, not Safari. On Windows it lacks OPFS sync access
 * handles, so the case that stores a database there is skipped in it.
 */
import { defineConfig, devices } from "@playwright/test";

export default defineConfig({
  testDir: "browser-test",
  timeout: 60_000,
  fullyParallel: false,
  workers: 1,
  reporter: [["list"]],
  use: { baseURL: "http://localhost:4174", headless: true },
  webServer: {
    command: "vite preview --config browser-test/vite.config.ts",
    url: "http://localhost:4174/",
    reuseExistingServer: false,
  },
  projects: [
    { name: "chromium", use: { ...devices["Desktop Chrome"] } },
    { name: "firefox", use: { ...devices["Desktop Firefox"] } },
    { name: "webkit", use: { ...devices["Desktop Safari"] } },
  ],
});
