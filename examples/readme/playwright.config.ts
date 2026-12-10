/**
 * Browser test of the README's quickstart in Chromium, Firefox and WebKit, headless. Build first
 * (the `cairndb` and `@cairndb/react` packages, then `pnpm run build` here), then
 * `pnpm run test:browser`.
 */
import { defineConfig, devices } from "@playwright/test";

export default defineConfig({
  testDir: "browser-test",
  timeout: 60_000,
  workers: 1,
  reporter: [["list"]],
  use: { baseURL: "http://localhost:4176", headless: true },
  webServer: {
    command: "vite preview",
    url: "http://localhost:4176/",
    reuseExistingServer: false,
  },
  projects: [
    { name: "chromium", use: { ...devices["Desktop Chrome"] } },
    { name: "firefox", use: { ...devices["Desktop Firefox"] } },
    { name: "webkit", use: { ...devices["Desktop Safari"] } },
  ],
});
