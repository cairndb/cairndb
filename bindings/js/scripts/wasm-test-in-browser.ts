/**
 * Runs one wasm-bindgen test binary in headless Chromium, as the cargo runner of
 * `cargo test --target wasm32-unknown-unknown` (`scripts/check.sh`: the encryption vectors in a
 * real browser). `wasm-bindgen-test-runner` serves the tests on a local page (its interactive
 * mode, which needs no WebDriver); Playwright's Chromium opens the page, and this script prints
 * what the page prints and exits with the tests' result.
 *
 * Usage: `node wasm-test-in-browser.ts <test.wasm> [arguments for the test binary]`.
 */
import { spawn } from "node:child_process";
import { chromium } from "@playwright/test";
import { testPort } from "../../../scripts/test-port.ts";

const [wasm, ...rest] = process.argv.slice(2);
if (!wasm) {
  console.error("usage: node wasm-test-in-browser.ts <test.wasm> [arguments]");
  process.exit(2);
}
const port = testPort("CAIRNDB_WASM_TEST_PORT");
const runner = spawn("wasm-bindgen-test-runner", [wasm, ...rest], {
  env: {
    ...process.env,
    WASM_BINDGEN_USE_BROWSER: "1",
    NO_HEADLESS: "1",
    WASM_BINDGEN_TEST_ADDRESS: `127.0.0.1:${port}`,
  },
  stdio: ["ignore", "pipe", "inherit"],
});
try {
  await new Promise<void>((resolve, reject) => {
    let seen = "";
    runner.stdout.on("data", (chunk: Buffer) => {
      seen += chunk.toString();
      if (seen.includes("available at")) resolve();
    });
    runner.on("exit", (code) => reject(new Error(`the test runner stopped (${code}): ${seen}`)));
  });
  const browser = await chromium.launch();
  try {
    const page = await browser.newPage();
    await page.goto(`http://127.0.0.1:${port}`);
    const output = await page
      .waitForFunction(
        () => {
          const text = document.body.textContent ?? "";
          return /test result: (ok|FAILED)/.test(text) ? text : false;
        },
        undefined,
        { timeout: 600_000, polling: 250 },
      )
      .then((handle) => handle.jsonValue() as Promise<string>);
    console.log(output);
    process.exitCode = /test result: ok/.test(output) ? 0 : 1;
  } finally {
    await browser.close();
  }
} finally {
  runner.kill();
}
