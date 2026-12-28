/**
 * Tests the relay on Cloudflare in Cloudflare's own runtime on this computer: its own tests, then
 * the tests of the relay's program and of the npm package's sync, with the Worker in the program's
 * place. Needs `worker/pkg/` (`scripts/build.ts`) and the npm package's wasm build.
 *
 * Run: node scripts/test.ts
 */
import { spawn } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../../../../", import.meta.url));

/** The suites of the program's tests that are not about the program alone. */
const SUITES = [
  "access",
  "accounts",
  "admission",
  "blobs",
  "cors",
  "hostile_http",
  "lifecycle",
  "limits",
  "rules",
  "sync",
];
/** Tests in them of what the program does itself and the platform does here. */
const SKIPPED = [
  // The program counts bare TCP connections; the platform ends those. `worker.test.ts` has the
  // limits on WebSockets.
  "connections_are_limited_overall_and_per_address",
  "websockets_count_in_both_connection_limits",
  // The platform gives the client's address, so there are no proxies to trust.
  "requests_per_address_count_by_the_proxy_header_only_from_trusted_proxies",
  // The platform reads a message whole, of up to 32 MiB, before the relay sees it.
  "a_large_message_before_a_login_is_refused_before_it_is_all_read",
  // It asks for more than an address may leave unread, and expects the relay to wait: here the rest
  // is refused for a second, since the relay cannot make a device send less.
  "replies_not_read_do_not_hold_up_other_clients",
  // The relay sleeps instead of stopping, so there is no goodbye.
  "on_sigterm_the_relay_says_goodbye_and_exits",
  // The program's own memory budget for transfers.
  "downloads_are_shorter_and_addresses_limited_while_memory_is_short",
];

const stores = mkdtempSync(join(tmpdir(), "cairndb-cloudflare-"));
const env = {
  ...process.env,
  CAIRNDB_TEST_RELAY: fileURLToPath(new URL("../test/host.js", import.meta.url)),
  CAIRNDB_TEST_STORES: stores,
  REQUIRE_RELAY: "1",
};
let failed = false;
/** Runs one of them, and then shows what it said if it failed. */
async function run(what: string, command: string, args: string[]): Promise<void> {
  const started = Date.now();
  const child = spawn(command, args, { cwd: root, env, stdio: ["ignore", "pipe", "pipe"] });
  let said = "";
  for (const stream of [child.stdout, child.stderr]) {
    stream.on("data", (data) => {
      said += data;
    });
  }
  const status = await new Promise((resolve) => {
    child.once("error", (error) => resolve(String(error)));
    child.once("close", resolve);
  });
  if (status !== 0) {
    failed = true;
    console.log(said);
  }
  const seconds = Math.round((Date.now() - started) / 1000);
  console.log(`-- ${what}: ${status === 0 ? "ok" : "FAILED"} (${seconds} s)`);
}

// Its sleep test mostly waits, so the others run meanwhile, one after the other.
const own = run("the Worker's own tests", process.execPath, [
  "--test",
  ...["blobs", "memory", "setup", "worker"].map((name) =>
    fileURLToPath(new URL(`../test/${name}.test.ts`, import.meta.url)),
  ),
]);
const js = ["admission-token", "attachment-sync", "start-over", "sync"];
await run("the npm package's sync tests", process.execPath, [
  "--test",
  "--test-concurrency=2",
  ...js.map((name) => `bindings/js/test/${name}.test.ts`),
]);
await run("the program's tests", "cargo", [
  "test",
  "--locked",
  "--no-fail-fast",
  "-p",
  "cairndb-relay-server",
  ...SUITES.flatMap((name) => ["--test", name]),
  "--",
  // Each test starts a runtime of its own.
  "--test-threads=3",
  ...SKIPPED.flatMap((name) => ["--skip", name]),
]);
await own;
rmSync(stores, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
process.exit(failed ? 1 : 0);
