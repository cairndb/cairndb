/**
 * What only the relay on Cloudflare does: its own limits on connections, requests and messages,
 * its sleep, and attachments in R2. What it shares with the relay's program, the program's tests
 * check (`scripts/test.ts`).
 */
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { mkdtempSync, readdirSync, readFileSync, statSync } from "node:fs";
import { connect, createServer, type Socket } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, test } from "node:test";
import { fileURLToPath } from "node:url";
import { attachments } from "../../../../bindings/js/src/attachments-setup.ts";
import { createDatabase } from "../../../../bindings/js/src/node.ts";
import { sync } from "../../../../bindings/js/src/sync-setup.ts";

const HOST = fileURLToPath(new URL("host.js", import.meta.url));
const wait = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

async function until<T>(
  what: string,
  check: () => Promise<T | undefined | false>,
  limit = 30_000,
): Promise<T> {
  const end = Date.now() + limit;
  for (;;) {
    const value = await check();
    if (value !== undefined && value !== false) return value;
    if (Date.now() > end) throw new Error(`timed out waiting for ${what}`);
    await wait(50);
  }
}

function freePort(): Promise<number> {
  return new Promise((resolve) => {
    const server = createServer().listen(0, "127.0.0.1", () => {
      const { port } = server.address() as { port: number };
      server.close(() => resolve(port));
    });
  });
}

interface Line {
  what: string;
  kind?: string;
  written?: number;
  connections?: number;
}

/** A relay of its own for one test, with what it logged. */
async function startRelay(
  env: Record<string, string> = {},
  stores = mkdtempSync(join(tmpdir(), "cairndb-worker-")),
) {
  const port = await freePort();
  const origin = `http://127.0.0.1:${port}`;
  const child = spawn(process.execPath, [HOST], {
    stdio: ["ignore", "pipe", "ignore"],
    env: {
      ...process.env,
      CAIRNDB_RELAY_LISTEN: `127.0.0.1:${port}`,
      CAIRNDB_RELAY_ORIGIN: origin,
      CAIRNDB_RELAY_ADMISSION: "open",
      CAIRNDB_TEST_STORES: stores,
      CAIRNDB_TEST_LOG: "1",
      ...env,
    },
  });
  const stop = async () => {
    const ended = new Promise((resolve) => child.once("exit", resolve));
    if (child.exitCode === null && child.kill()) await ended;
  };
  after(stop);
  const log: Line[] = [];
  let rest = "";
  child.stdout.on("data", (data) => {
    const lines = (rest + data).split("\n");
    rest = lines.pop() ?? "";
    for (const line of lines) if (line.startsWith("{")) log.push(JSON.parse(line));
  });
  const health = await until("the relay", () =>
    fetch(`${origin}/v1/health`).then(
      (answer) => answer.status,
      () => undefined,
    ),
  );
  const files = () =>
    readdirSync(stores, { recursive: true, withFileTypes: true })
      .filter((file) => file.isFile())
      .map((file) => join(file.parentPath, file.name));
  return { origin, stores, log, health, files, stop };
}

/** Opens a WebSocket: the socket once the relay's challenge came, or nothing when refused. */
function open(origin: string): Promise<WebSocket | undefined> {
  const socket = new WebSocket(`${origin.replace("http", "ws")}/v1/sync`);
  socket.binaryType = "arraybuffer";
  return new Promise((resolve) => {
    socket.onmessage = () => resolve(socket);
    socket.onerror = () => resolve(undefined);
  });
}

function device(relay: { origin: string; stores: string }, name: string) {
  return createDatabase({
    name: "worker",
    path: join(relay.stores, `${name}.cairndb`),
    deviceFolder: join(relay.stores, `device-${name}`),
    collections: {
      notes: {
        schema: {
          primaryKey: "id",
          attachments: true,
          fields: { id: { type: "string" }, text: { type: "string" } },
        },
      },
    },
    encryption: false,
    attachments: attachments(),
    sync: sync({ relay: relay.origin, deviceKeysKey: false }),
  });
}

test("connections are limited overall and per address", async () => {
  const [perAddress, overall] = await Promise.all([
    startRelay({ CAIRNDB_RELAY_CONNECTIONS_PER_ADDRESS: "2" }),
    startRelay({ CAIRNDB_RELAY_MAX_CONNECTIONS: "2" }),
  ]);
  for (const { origin } of [perAddress, overall]) {
    const first = await open(origin);
    assert.ok(first && (await open(origin)));
    assert.equal(await open(origin), undefined, "the third is refused");
    first.close();
    assert.ok(await until("a free place", () => open(origin)));
  }
});

/** A frame of a client, whose mask is zero. */
const frame = (opcode: number, ...bytes: number[]) =>
  Uint8Array.of(0x80 | opcode, 0x80 | bytes.length, 0, 0, 0, 0, ...bytes);

/** A client that sends `frames` and keeps its TCP connection open, whatever comes. */
function openAndLinger(
  origin: string,
  frames: Uint8Array[],
): Promise<{ socket: Socket; status: string }> {
  const { hostname, port } = new URL(origin);
  const socket = connect(Number(port), hostname);
  const key = Buffer.alloc(16, 1).toString("base64");
  socket.write(
    `GET /v1/sync HTTP/1.1\r\nHost: ${hostname}:${port}\r\nUpgrade: websocket\r\n` +
      `Connection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: ${key}\r\n\r\n`,
  );
  return new Promise((resolve, reject) => {
    socket.once("error", reject);
    socket.once("data", (data) => {
      socket.write(Buffer.concat(frames));
      resolve({ socket, status: data.toString("latin1").slice(9, 12) });
    });
  });
}

test("a connection that the relay closed counts until its socket is gone", async () => {
  const relay = await startRelay({ CAIRNDB_RELAY_CONNECTIONS_PER_ADDRESS: "3" });
  const clients = [];
  for (let n = 0; n < 8; n += 1) {
    // A text, for which the relay ends the connection.
    clients.push(await openAndLinger(relay.origin, [frame(1, 0x78)]));
    await wait(100);
  }
  assert.deepEqual(
    clients.map(({ status }) => status),
    ["101", "101", "101", "429", "429", "429", "429", "429"],
  );
  const woke = () => relay.log.filter((line) => line.what === "woke").length;
  const before = woke();
  await wait(12_000);
  assert.equal(await open(relay.origin), undefined, "after a sleep too");
  await until("a sleep", async () => woke() > before);
  clients[0]?.socket.destroy();
  const next = await until("a free place", () => open(relay.origin));
  // One that closes as it should is gone at once.
  next.send("x");
  const last = await until("its place", () => open(relay.origin));
  last.close();
  for (const { socket } of clients) socket.destroy();
});

test("a client that closes with something unread keeps its place for a time", async () => {
  const relay = await startRelay({ CAIRNDB_RELAY_CONNECTIONS_PER_ADDRESS: "2" });
  // `[60, 1]` is a ping: after enough answers the relay asks whether they were read.
  const pings = Array.from({ length: 64 }, () => frame(2, 0x82, 0x18, 0x3c, 1));
  const clients = [];
  // 1000, and 1006, which only a dishonest client sends.
  for (const code of [1000, 1006]) {
    const close = frame(8, code >> 8, code & 255);
    clients.push(await openAndLinger(relay.origin, [...pings, close]));
  }
  await wait(1_000);
  assert.equal(await open(relay.origin), undefined, "both places are taken");
  for (const { socket } of clients) socket.destroy();
});

test("requests are limited per address, and no address is stored", async () => {
  const relay = await startRelay({ CAIRNDB_RELAY_CLIENT_ADDRESS_HEADER: "x-forwarded-for" });
  const ask = async (address: string) =>
    (await fetch(`${relay.origin}/v1/health`, { headers: { "x-forwarded-for": address } })).status;
  // At once, so that a slow computer does not give the limit time to fill again.
  const served = async (address: (n: number) => string) => {
    const all = await Promise.all(Array.from({ length: 600 }, (_, n) => ask(address(n))));
    return all.filter((status) => status === 200).length;
  };
  const ofOne = await served(() => "203.0.113.77");
  assert.ok(ofOne >= 200 && ofOne < 600, `${ofOne}`);
  // Addresses of the same /64 count together.
  const ofBlock = await served((n) => `2001:db8::${(n + 1).toString(16)}`);
  assert.ok(ofBlock >= 200 && ofBlock < 600, `${ofBlock}`);
  assert.equal(await ask("192.0.2.2"), 200);
  assert.equal(await ask("no address"), 400);
  assert.ok(await open(relay.origin));
  for (const file of relay.files()) {
    const bytes = readFileSync(file);
    for (const address of ["203.0.113.77", "2001:db8", "127.0.0.1"]) {
      // The store keeps the relay's own origin, not where a client is.
      const found = bytes.toString("latin1").replaceAll(relay.origin, "").includes(address);
      assert.ok(!found, `${address} in ${file}`);
    }
  }
});

test("a message before a login may have 256 KiB", async () => {
  const { origin } = await startRelay();
  const socket = await open(origin);
  assert.ok(socket);
  const closed = new Promise<number>((resolve) => {
    socket.onclose = (event) => resolve(event.code);
  });
  socket.send(new Uint8Array((256 << 10) + 1));
  assert.equal(await closed, 1009);
});

test("the relay refuses to run with what it cannot keep to", async () => {
  const away = {
    CAIRNDB_RELAY_ORIGIN: "https://relay.example.org",
    CAIRNDB_RELAY_ADMISSION: "closed",
  };
  const refused: Record<string, string>[] = [
    // Open admission, and databases counted by address, are only for this computer.
    { ...away, CAIRNDB_RELAY_ADMISSION: "open" },
    { ...away, CAIRNDB_RELAY_DATABASES_PER_ADDRESS: "5" },
    { CAIRNDB_RELAY_ADMISSION_KEYS_FILE: "/keys" },
    { CAIRNDB_TEST_VARIABLES: '{"CAIRNDB_RELAY_MAX_CONNECTIONS": {"most": 2}}' },
    { CAIRNDB_TEST_VARIABLES: '{"CAIRNDB_RELAY_MAX_CONNECTIONS": 1.5}' },
  ];
  const good = await startRelay(away);
  assert.equal(good.health, 200);
  for (const env of refused) {
    const { health, stop } = await startRelay(env);
    assert.equal(health, 500, JSON.stringify(env));
    await stop();
  }
});

test("a variable may be a number", async () => {
  const { origin } = await startRelay({
    CAIRNDB_TEST_VARIABLES: '{"CAIRNDB_RELAY_MAX_CONNECTIONS": 1}',
  });
  assert.ok(await open(origin));
  assert.equal(await open(origin), undefined);
});

test("a socket closed before a sleep does not come back", async () => {
  const relay = await startRelay({ CAIRNDB_RELAY_CONNECTIONS_PER_ADDRESS: "1" });
  const first = await open(relay.origin);
  assert.ok(first);
  first.close();
  const second = await until("a free place", () => open(relay.origin));
  const sleeps = () => relay.log.filter((line) => line.what === "woke").length;
  const before = sleeps();
  await wait(12_000);
  await fetch(`${relay.origin}/v1/health`);
  await until("a sleep", async () => sleeps() > before);
  assert.equal(relay.log.filter((line) => line.what === "woke").at(-1)?.connections, 1);
  assert.equal(await open(relay.origin), undefined, "the second still has the place");
  second.close();
  assert.ok(await until("a free place", () => open(relay.origin)));
});

test("devices go on after the relay slept, and attachments go to R2", async () => {
  const relay = await startRelay();
  const [a, b] = [await device(relay, "a"), await device(relay, "b")];
  try {
    await a.sync.create();
    a.on("pairing", (event) => {
      if (event.kind === "asksToJoin") a.sync.confirmPairing(event.pairing).catch(() => {});
    });
    const { code } = await a.sync.pairingCode("scanned");
    await b.sync.pairWithCode(code);
    await a.collections.notes.insert({ id: "first", text: "x" });
    await until("the first note", () => b.collections.notes.get("first"));

    const bytes = new Uint8Array(9 << 20).map((_, i) => (i * 31 + (i >> 12)) & 255);
    await a.collections.notes.putAttachment("first", "film", new Blob([bytes]));
    // R2 on this computer keeps each part of an upload in a file of its own.
    const isInR2 = async () => {
      const files = relay.files().filter((file) => /[\\/]files[\\/].*[\\/]blobs[\\/]/.test(file));
      return files.reduce((sum, file) => sum + statSync(file).size, 0) >= bytes.byteLength;
    };
    await until("the attachment in R2", isInR2);
    const blob = await until("the attachment", () =>
      b.collections.notes.readAttachment("first", "film", { as: "blob" }).catch(() => undefined),
    );
    assert.equal(Buffer.compare(new Uint8Array(await blob.arrayBuffer()), bytes), 0);

    // Both devices logged in from one address, which counts for a minute: until then the relay
    // stays awake. After that the runtime drops its memory after 10 seconds without an event, and
    // the next ping wakes it.
    const woke = () => relay.log.filter((line) => line.what === "woke").length;
    const connected = () => relay.log.filter((line) => line.kind === "connect").length;
    const [wokeBefore, connectedBefore] = [woke(), connected()];
    await until("a sleep", async () => woke() > wokeBefore, 120_000);
    await b.collections.notes.insert({ id: "second", text: "after a sleep" });
    await until("the second note", () => a.collections.notes.get("second"));
    assert.equal(connected(), connectedBefore, "on the same connections");
  } finally {
    await Promise.all([a.close(), b.close()]);
  }

  // Without its bucket it must not say that attachments are gone.
  await relay.stop();
  const without = await startRelay({ CAIRNDB_TEST_NO_BUCKET: "1" }, relay.stores);
  assert.equal(without.health, 500);
});
