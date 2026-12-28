/**
 * Runs the Worker on this computer, in Cloudflare's own runtime (workerd), in the place of the
 * relay's program: it reads the program's variables, so that the program's tests can start it.
 * They do when `CAIRNDB_TEST_RELAY` names this file. It makes no request to Cloudflare.
 */
import { createHash } from "node:crypto";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { Miniflare } from "miniflare";

const { env } = process;
const [host, port] = (env.CAIRNDB_RELAY_LISTEN ?? "127.0.0.1:8080").split(/:(?=\d+$)/);

// `cairndb-relay health`: whether the relay answers.
if (process.argv[2] === "health") {
  const at = `http://${host === "0.0.0.0" ? "127.0.0.1" : host}:${port}/v1/health`;
  const well = await fetch(at).then(
    (answer) => answer.ok,
    () => false,
  );
  process.exit(well ? 0 : 1);
}

// Variables of the Worker that are no texts, and one started without a bucket.
const given = JSON.parse(env.CAIRNDB_TEST_VARIABLES ?? "{}");
const relay = Object.fromEntries(
  Object.entries(env).filter(([name]) => /^CAIRNDB_(RELAY_|TEST_LOG$)/.test(name)),
);
// As Cloudflare does, the runtime gives the client's address in a header of its own. The tests
// give many clients an address each in the header they name for the program.
if (relay.CAIRNDB_RELAY_CLIENT_ADDRESS_HEADER) {
  relay.CAIRNDB_TEST_ADDRESS_HEADER = relay.CAIRNDB_RELAY_CLIENT_ADDRESS_HEADER;
}
// One folder for each store, beside no test's own: a test deletes its folder as soon as it has
// stopped the relay, and Windows lets go of the files later.
const store = resolve(env.CAIRNDB_RELAY_STORE ?? "cairndb-relay.sqlite3");
const name = createHash("sha256").update(store).digest("hex").slice(0, 16);
const folder = join(env.CAIRNDB_TEST_STORES ?? join(tmpdir(), "cairndb-relay-cloudflare"), name);
const worker = fileURLToPath(new URL("../worker/", import.meta.url));
const file = (type, path) => ({ type, path: worker + path });

const server = new Miniflare({
  host,
  port: Number(port),
  // Without this it asks Cloudflare where this computer is.
  cf: false,
  modulesRoot: worker,
  modules: [
    file("ESModule", "index.js"),
    file("ESModule", "accounts.js"),
    file("ESModule", "blobs.js"),
    file("ESModule", "http.js"),
    file("ESModule", "memory.js"),
    file("ESModule", "moves.js"),
    file("ESModule", "pkg/cairndb_relay_cloudflare.js"),
    file("CompiledWasm", "pkg/cairndb_relay_cloudflare_bg.wasm"),
  ],
  compatibilityDate: "2026-08-01",
  durableObjects: { RELAY: { className: "Relay", useSQLite: true } },
  r2Buckets: env.CAIRNDB_TEST_NO_BUCKET ? [] : ["CONTENT"],
  bindings: { ...relay, ...given },
  durableObjectsPersist: join(folder, "objects"),
  r2Persist: join(folder, "files"),
});
for (const signal of ["SIGTERM", "SIGINT"]) {
  process.on(signal, () => server.dispose().finally(() => process.exit(0)));
}
await server.ready;
