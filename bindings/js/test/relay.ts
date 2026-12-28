/**
 * The relay program on localhost, for tests of sync: the workspace's `cairndb-relay` binary,
 * built by `cargo build -p cairndb-relay-server`. Without it those tests are skipped, unless
 * `REQUIRE_RELAY` is set. `CAIRNDB_TEST_RELAY` names a script that takes the program's place, run
 * by Node: the relay on Cloudflare (`relay/server/cloudflare/test/host.js`).
 */
import { spawn } from "node:child_process";
import { existsSync } from "node:fs";
import { createServer } from "node:net";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { tempDir } from "./temp-dir.ts";
import { wasmMissing } from "./wasm-available.ts";

const RELAY = fileURLToPath(
  new URL(
    `../../../target/debug/cairndb-relay${process.platform === "win32" ? ".exe" : ""}`,
    import.meta.url,
  ),
);
const SCRIPT = process.env.CAIRNDB_TEST_RELAY;

/** Why tests with a relay are skipped, if they are. */
export function relayMissing(): string | false {
  const wasm = wasmMissing();
  if (wasm) return wasm;
  if (SCRIPT || existsSync(RELAY)) return false;
  if (process.env.REQUIRE_RELAY) throw new Error(`no relay program at ${RELAY}`);
  return "no relay program (run `cargo build -p cairndb-relay-server`)";
}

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

/** Waits until `check` gives a value other than `undefined` or `false`. */
export async function until<T>(
  what: string,
  check: () => Promise<T | undefined | false>,
): Promise<T> {
  const end = Date.now() + 30_000;
  for (;;) {
    const value = await check();
    if (value !== undefined && value !== false) return value;
    if (Date.now() > end) throw new Error(`timed out waiting for ${what}`);
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
}

/** Starts the relay on a free port, with more settings in `env`; how to reach and stop it. */
export async function startRelay(
  env: Record<string, string> = {},
): Promise<{ origin: string; stop(): Promise<void> }> {
  const port = await freePort();
  const origin = `http://127.0.0.1:${port}`;
  const [command, args] = SCRIPT ? [process.execPath, [SCRIPT]] : [RELAY, []];
  const relay = spawn(command, args, {
    env: {
      ...process.env,
      CAIRNDB_RELAY_LISTEN: `127.0.0.1:${port}`,
      CAIRNDB_RELAY_ORIGIN: origin,
      CAIRNDB_RELAY_ADMISSION: "open",
      CAIRNDB_RELAY_STORE: join(tempDir(), "relay.sqlite3"),
      ...env,
    },
    stdio: "ignore",
  });
  await until("the relay to listen", async () => {
    try {
      return (await fetch(`${origin}/v1/health`)).ok;
    } catch {
      return false;
    }
  });
  return {
    origin,
    async stop() {
      if (relay.exitCode !== null) return;
      const exited = new Promise((resolve) => relay.once("exit", resolve));
      relay.kill();
      await exited;
    },
  };
}
