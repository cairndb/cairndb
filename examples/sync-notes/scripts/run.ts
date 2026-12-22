/**
 * Runs the example against the relay program on localhost (the workspace's `cairndb-relay`
 * binary, built by `cargo build -p cairndb-relay-server`) and checks that each device ends
 * with both notes. Then it runs `src/first-sync.ts`, the documentation's sync tutorial, too. Without the binary it is skipped, unless `REQUIRE_RELAY` is set (as CI does).
 *
 * Run: node scripts/run.ts
 */
import { type ChildProcess, spawn, spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, rmSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { twoDevices } from "../src/two-devices.ts";

const RELAY = fileURLToPath(
  new URL(
    `../../../target/debug/cairndb-relay${process.platform === "win32" ? ".exe" : ""}`,
    import.meta.url,
  ),
);

const TUTORIAL = fileURLToPath(new URL("../src/first-sync.ts", import.meta.url));

if (!existsSync(RELAY)) {
  if (process.env.REQUIRE_RELAY) throw new Error(`no relay program at ${RELAY}`);
  console.log("skipped: no relay program (run `cargo build -p cairndb-relay-server`)");
  process.exit(0);
}

const port = await new Promise<number>((resolve, reject) => {
  const server = createServer();
  server.once("error", reject);
  server.listen(0, "127.0.0.1", () => {
    const { port } = server.address() as { port: number };
    server.close(() => resolve(port));
  });
});
const origin = `http://127.0.0.1:${port}`;
const store = mkdtempSync(join(tmpdir(), "notes-relay-"));
const relay: ChildProcess = spawn(RELAY, [], {
  env: {
    ...process.env,
    CAIRNDB_RELAY_LISTEN: `127.0.0.1:${port}`,
    CAIRNDB_RELAY_ORIGIN: origin,
    CAIRNDB_RELAY_ADMISSION: "open",
    CAIRNDB_RELAY_STORE: join(store, "relay.sqlite3"),
  },
  stdio: "ignore",
});
try {
  const end = Date.now() + 30_000;
  for (;;) {
    const up = await fetch(`${origin}/v1/health`).then(
      (r) => r.ok,
      () => false,
    );
    if (up) break;
    if (Date.now() > end) throw new Error("the relay never answered");
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  const result = await twoDevices(origin);
  const both = ["written on the laptop", "written on the phone"];
  if (
    JSON.stringify(result.laptop) !== JSON.stringify(both) ||
    JSON.stringify(result.phone) !== JSON.stringify(both) ||
    result.devices !== 2
  ) {
    throw new Error(`unexpected result: ${JSON.stringify(result)}`);
  }
  console.log("two devices synced through the relay");

  // the tutorial makes its files in the current folder, so it runs in an empty one
  const tutorial = spawnSync(process.execPath, [TUTORIAL, origin], {
    cwd: mkdtempSync(join(store, "tutorial-")),
    encoding: "utf8",
    timeout: 60_000,
  });
  for (const device of ["laptop", "phone"]) {
    if (tutorial.status !== 0 || !tutorial.stdout.includes(`${device}: Green tea, 10 in stock`)) {
      throw new Error(`first-sync.ts failed:\n${tutorial.stdout}\n${tutorial.stderr}`);
    }
  }
  console.log("the tutorial's two devices synced too");
} finally {
  const exited = new Promise((resolve) => relay.once("exit", resolve));
  relay.kill();
  await exited;
  rmSync(store, { recursive: true, force: true });
}
