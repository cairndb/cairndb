/**
 * Browser tests: the package in Chromium, Firefox and WebKit, headless. Build first
 * (`pnpm run build:wasm`, `pnpm run build`, `pnpm run build:browser-test`), then
 * `pnpm run test:browser`.
 *
 * WebKit here is Playwright's build of WebKit, not Safari. On Windows it lacks OPFS sync access
 * handles, so its tests keep databases in memory.
 */
import { defineConfig, devices } from "@playwright/test";
import { testPort } from "../../scripts/test-port.ts";

// A free port, or the one `CAIRNDB_JS_TEST_PORT` gives (scripts/test-port.ts).
const port = testPort("CAIRNDB_JS_TEST_PORT");

export default defineConfig({
  testDir: "browser-test",
  timeout: 300_000,
  fullyParallel: false,
  // Test files run side by side: each test has a browser profile, a database and a relay of its
  // own. One at a time in CI, whose machines have few processors.
  workers: process.env.CI ? 1 : 3,
  reporter: [["list"]],
  use: { baseURL: `http://localhost:${port}`, headless: true },
  webServer: {
    command: "node browser-test/server.ts",
    env: { PORT: String(port) },
    url: `http://localhost:${port}/bindings/js/browser-test/index.html`,
    reuseExistingServer: false,
  },
  projects: [
    { name: "chromium", use: { ...devices["Desktop Chrome"] } },
    { name: "firefox", use: { ...devices["Desktop Firefox"] } },
    { name: "webkit", use: { ...devices["Desktop Safari"] } },
  ],
});
