/**
 * Two devices and a relay for the browser tests: the workspace's `cairndb-relay` program
 * (`cargo build -p cairndb-relay-server`) on localhost, and pages in contexts of their own.
 * Without the program those tests are skipped, unless `REQUIRE_RELAY` is set.
 */
import { spawn } from "node:child_process";
import { existsSync, mkdtempSync, rmSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import type { Browser, Page } from "@playwright/test";
import { PAGE } from "./page.ts";

const RELAY = fileURLToPath(
  new URL(
    `../../../target/debug/cairndb-relay${process.platform === "win32" ? ".exe" : ""}`,
    import.meta.url,
  ),
);

/** Whether tests with a relay are skipped. */
export function relayMissing(): boolean {
  return !existsSync(RELAY) && !process.env.REQUIRE_RELAY;
}

export const NO_RELAY = "no relay program (run `cargo build -p cairndb-relay-server`)";

/** A free port on localhost. */
function freePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const server = createServer();
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const port = (server.address() as { port: number }).port;
      server.close(() => resolve(port));
    });
  });
}

/** The relay program on a free port, letting pages of `allowed` in, with more settings in `env`. */
export async function startRelay(
  allowed: string,
  env: Record<string, string> = {},
): Promise<{ origin: string; stop(): Promise<void> }> {
  const store = mkdtempSync(join(tmpdir(), "cairndb-browser-relay-"));
  const port = await freePort();
  const origin = `http://127.0.0.1:${port}`;
  const relay = spawn(RELAY, [], {
    env: {
      ...process.env,
      CAIRNDB_RELAY_LISTEN: `127.0.0.1:${port}`,
      CAIRNDB_RELAY_ORIGIN: origin,
      CAIRNDB_RELAY_ADMISSION: "open",
      CAIRNDB_RELAY_STORE: join(store, "relay.sqlite3"),
      CAIRNDB_RELAY_ALLOWED_ORIGINS: allowed,
      ...env,
    },
    stdio: "ignore",
  });
  const stop = async () => {
    if (relay.exitCode === null) {
      const exited = new Promise((resolve) => relay.once("exit", resolve));
      relay.kill();
      await exited;
    }
    rmSync(store, { recursive: true, force: true });
  };
  const end = Date.now() + 30_000;
  for (;;) {
    try {
      if ((await fetch(`${origin}/v1/health`)).ok) return { origin, stop };
    } catch {
      // Not listening yet.
    }
    if (Date.now() > end) {
      await stop();
      throw new Error("the relay never answered");
    }
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
}

/** A page in a context of its own (its own OPFS and IndexedDB): one device. */
export async function device(browser: Browser, baseURL: string): Promise<Page> {
  const context = await browser.newContext({ baseURL });
  const page = await context.newPage();
  await page.goto(PAGE);
  return page;
}
