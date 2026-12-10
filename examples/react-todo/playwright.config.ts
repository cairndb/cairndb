/**
 * Browser test of the to-do app as built (`pnpm run build`), in Chromium, Firefox and WebKit,
 * headless: `pnpm run test:browser`.
 */
import { defineConfig, devices } from "@playwright/test";
import { testPort } from "../../scripts/test-port.ts";

// A free port, or the one `CAIRNDB_TODO_TEST_PORT` gives (scripts/test-port.ts).
const port = testPort("CAIRNDB_TODO_TEST_PORT");

export default defineConfig({
  testDir: "browser-test",
  timeout: 60_000,
  workers: 1,
  reporter: [["list"]],
  use: { baseURL: `http://localhost:${port}`, headless: true },
  webServer: {
    command: `vite preview --port ${port} --strictPort`,
    url: `http://localhost:${port}/`,
    reuseExistingServer: false,
  },
  projects: [
    { name: "chromium", use: { ...devices["Desktop Chrome"] } },
    { name: "firefox", use: { ...devices["Desktop Firefox"] } },
    { name: "webkit", use: { ...devices["Desktop Safari"] } },
  ],
});
