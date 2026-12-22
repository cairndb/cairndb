/**
 * Sync's WebSocket in Node (`node-socket.ts`) against relays that send too much: a message over
 * 6 MiB ends the connection at its header, and a compressed one is never unpacked.
 */
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { once } from "node:events";
import { createServer, type IncomingMessage } from "node:http";
import { type AddressInfo, createServer as createTcpServer, type Socket } from "node:net";
import { afterEach, test } from "node:test";
import { deflateRawSync } from "node:zlib";
import { createDatabase } from "../src/node.ts";
import { openNodeSocket } from "../src/node-socket.ts";
import { sync } from "../src/sync-setup.ts";
import { wasmMissing } from "./wasm-available.ts";

const MIB = 1024 * 1024;
const LIMIT = 6 * MIB;

const FIN = 0x80;
const COMPRESSED = 0x40;
const BINARY = 2;
const CONTINUATION = 0;

/** What to undo after each test. */
const closing: (() => void)[] = [];
afterEach(() => {
  for (const close of closing.splice(0)) close();
});

/** The header of a frame that says it holds `length` bytes. */
function header(first: number, length: number): Buffer {
  const bytes = Buffer.alloc(10);
  bytes[0] = first;
  bytes[1] = 127;
  bytes.writeBigUInt64BE(BigInt(length), 2);
  return bytes;
}

/**
 * A relay that takes each WebSocket, says it compresses if `compresses` and the client offers
 * that, and calls `then`; its origin and the requests it got.
 */
async function hostileRelay(
  then: (socket: Socket) => void,
  compresses = false,
): Promise<{ origin: string; asked: IncomingMessage[] }> {
  const server = createServer((_, response) => response.writeHead(404).end());
  const asked: IncomingMessage[] = [];
  const sockets = new Set<Socket>();
  server.on("upgrade", (request, socket: Socket) => {
    asked.push(request);
    sockets.add(socket);
    socket.on("error", () => {});
    const accept = createHash("sha1")
      .update(`${request.headers["sec-websocket-key"]}258EAFA5-E914-47DA-95CA-C5AB0DC85B11`)
      .digest("base64");
    const offered = request.headers["sec-websocket-extensions"] !== undefined;
    socket.write(
      `HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n${
        compresses && offered ? "Sec-WebSocket-Extensions: permessage-deflate\r\n" : ""
      }\r\n`,
    );
    then(socket);
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  closing.push(() => {
    for (const socket of sockets) socket.destroy();
    server.close();
  });
  return { origin: `http://127.0.0.1:${(server.address() as AddressInfo).port}`, asked };
}

/** Connects to `origin` as the driver does: the sizes of the messages that came until the end. */
async function messagesUntilClosed(origin: string): Promise<number[]> {
  const socket = openNodeSocket(`${origin.replace("http", "ws")}/v1/sync`, undefined, LIMIT);
  socket.binaryType = "arraybuffer";
  const sizes: number[] = [];
  socket.onmessage = (event: MessageEvent) => {
    assert.ok(event.data instanceof ArrayBuffer);
    sizes.push(event.data.byteLength);
  };
  await new Promise<void>((resolve) => {
    socket.onclose = () => resolve();
  });
  return sizes;
}

const soon = { timeout: 20_000 };

test(
  "a message of the limit comes, and one over it ends the connection at its header",
  soon,
  async () => {
    // Only the header of the second is sent: a client that waits for the message would hang.
    const { origin } = await hostileRelay((socket) => {
      socket.write(header(FIN | BINARY, LIMIT));
      socket.write(Buffer.alloc(LIMIT));
      socket.write(header(FIN | BINARY, LIMIT + 1));
    });
    assert.deepEqual(await messagesUntilClosed(origin), [LIMIT]);
  },
);

test("the parts of a message count together", soon, async () => {
  const { origin } = await hostileRelay((socket) => {
    socket.write(header(BINARY, LIMIT));
    socket.write(Buffer.alloc(LIMIT));
    socket.write(header(CONTINUATION, 1));
  });
  assert.deepEqual(await messagesUntilClosed(origin), []);
});

test("a compressed message ends the connection, unread", soon, async () => {
  const bomb = deflateRawSync(Buffer.alloc(64 * MIB));
  const { origin, asked } = await hostileRelay((socket) => {
    socket.write(header(FIN | COMPRESSED | BINARY, bomb.length));
    socket.write(bomb);
  }, true);
  assert.deepEqual(await messagesUntilClosed(origin), []);
  assert.equal(asked[0]?.headers["sec-websocket-extensions"], undefined);
});

test("a socket dropped before it is open ends without an uncaught error", soon, async () => {
  const { origin, asked } = await hostileRelay(() => {});
  const socket = openNodeSocket(`${origin.replace("http", "ws")}/v1/sync`, "a token", LIMIT);
  // As the driver drops one.
  socket.onclose = socket.onerror = null;
  socket.close();
  await new Promise((resolve) => setTimeout(resolve, 50));
  assert.equal(socket.readyState, 3);
  assert.ok(asked.length <= 1);
});

test("a relay that never answers the upgrade is given up, and tried again", {
  timeout: 60_000,
  skip: wasmMissing(),
}, async () => {
  const sockets: Socket[] = [];
  const ends: Promise<number>[] = [];
  const server = createTcpServer((socket) => {
    const opened = Date.now();
    sockets.push(socket);
    socket.on("error", () => {});
    socket.resume();
    ends.push(once(socket, "close").then(() => Date.now() - opened));
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  closing.push(() => {
    for (const socket of sockets) socket.destroy();
    server.close();
  });
  const db = await createDatabase({
    name: "notes",
    storage: "memory",
    collections: { notes: { schema: { primaryKey: "id", fields: { id: { type: "string" } } } } },
    sync: sync({
      relay: `http://127.0.0.1:${(server.address() as AddressInfo).port}`,
      // Less than a connection gets to open at least: 30 seconds.
      replyTimeout: 10_000,
    }),
  });
  try {
    const again = new Promise<void>((resolve) => {
      server.on("connection", () => {
        if (sockets.length === 2) resolve();
      });
    });
    await db.sync.create();
    await again;
    const lasted = await (ends[0] as Promise<number>);
    assert.ok(lasted > 29_000 && lasted < 45_000, `${lasted} ms`);
  } finally {
    await db.close();
  }
});

test("a database in Node syncs over that socket", { ...soon, skip: wasmMissing() }, async () => {
  let ended: () => void = () => {};
  const end = new Promise<void>((resolve) => {
    ended = resolve;
  });
  const { origin, asked } = await hostileRelay((socket) => {
    socket.once("end", ended);
    socket.resume();
    socket.write(header(FIN | BINARY, 300 * MIB));
  });
  const db = await createDatabase({
    name: "notes",
    storage: "memory",
    collections: { notes: { schema: { primaryKey: "id", fields: { id: { type: "string" } } } } },
    sync: sync({ relay: origin, appToken: "a token" }),
  });
  try {
    await db.sync.create();
    // The database ends the connection at the header, while it goes on running.
    await end;
    assert.equal(asked[0]?.headers["cairndb-app-token"], "a token");
    assert.equal(asked[0]?.headers["sec-websocket-extensions"], undefined);
  } finally {
    await db.close();
  }
});
