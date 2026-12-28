/**
 * CairnDB's relay on Cloudflare. The relay runs in one Durable Object: its store is the object's
 * SQLite, and its rules are the relay's own code as WebAssembly (`pkg/`, built from `../src`).
 * This file moves the bytes, keeps the time and lets the object sleep; no rule of sync is here.
 */
import { DurableObject } from "cloudflare:workers";
import { accountRequest } from "./accounts.js";
import { blobRequest } from "./blobs.js";
import {
  empty,
  loadRules,
  preflight,
  RequestRates,
  RULES,
  refusalOf,
  refused,
  TooMany,
  withCors,
} from "./http.js";
import { RefusedUploads, Transfers, Unread } from "./memory.js";
import { moveAttachments } from "./moves.js";
import {
  code,
  initSync,
  pong,
  RelayObject,
  refusal,
  take_rows,
} from "./pkg/cairndb_relay_cloudflare.js";
import wasm from "./pkg/cairndb_relay_cloudflare_bg.wasm";

initSync({ module: wasm });
loadRules();

/** What a socket may keep while the object sleeps. */
const MAX_KEPT = 16_384;
/** Less than the day after which the relay takes its clock to be wrong. */
const LONGEST_SLEEP = 20 * 60 * 60_000;
/** A wait up to this long is a timer: an alarm costs more than staying awake for it. */
const SHORT_WAIT = 2_000;
/** The platform takes 32,768 sockets for an object, those that were closed and not gone too. */
const MOST_SOCKETS = 32_000;

export default {
  fetch(request, env) {
    return env.RELAY.get(env.RELAY.idFromName("relay")).fetch(request);
  },
};

export class Relay extends DurableObject {
  /** The relay's code, on this object's store. */
  relay;
  /** Each open connection: its socket and the label of its address. */
  #open = new Map();
  /**
   * The labels of the connections that the relay closed and whose sockets are not gone: a client
   * that does not answer keeps its socket, and what it did not read. They count as open ones do.
   */
  #closing = new Map();
  #nextId = 1;
  #rates = new RequestRates();
  /** When the alarm goes off, if one is set. */
  #alarm = null;
  /** The timer for a short wait or for staying awake, and when it ends. */
  #timer = null;
  #timerEnds = Number.POSITIVE_INFINITY;
  /** The memory that clients hold: blob transfers, and what WebSockets have not read. */
  transfers;
  refusedUploads = new RefusedUploads();
  #unread = new Unread();

  constructor(ctx, env) {
    super(ctx, env);
    this.#wake();
    ctx.blockConcurrencyWhile(async () => {
      this.#alarm = await ctx.storage.getAlarm();
    });
    this.log("woke", { connections: this.#open.size });
  }

  /** Tells the tests what happens. A deployed relay does not log. */
  log(what, more) {
    if (this.env.CAIRNDB_TEST_LOG) console.log(JSON.stringify({ at: Date.now(), what, ...more }));
  }

  /** Builds the relay from the store, and its connections from what each socket keeps. */
  #wake() {
    this.relay = new RelayObject(
      this.ctx.storage,
      JSON.stringify(variables(this.env)),
      Boolean(this.env.CONTENT),
    );
    this.transfers = new Transfers(this.relay.transfers_per_address());
    for (const socket of this.ctx.getWebSockets()) {
      const kept = socket.deserializeAttachment();
      if (!kept) continue;
      this.#nextId = Math.max(this.#nextId, kept.id + 1);
      const isOpen = !kept.isClosing && socket.readyState === WebSocket.OPEN;
      this.#unread.restore(kept.id, kept.label, kept.held ?? 0, !isOpen);
      if (isOpen && kept.state && this.relay.restore(kept.id, kept.state)) {
        this.#open.set(kept.id, { socket, label: kept.label });
      } else {
        // An open one connects again.
        this.#close(kept.id, socket, kept.label, 1012);
      }
    }
    this.relay.woke(Date.now());
    take_rows();
  }

  /**
   * Runs one event of the relay, which keeps or undoes its writes itself. What it throws as a
   * number is a refusal. Anything else is a fault that leaves the relay's memory in no known
   * state: the object ends, and starts again from its store with the next request.
   */
  run(event, kind) {
    try {
      return event(this.relay);
    } catch (error) {
      if (typeof error !== "number") {
        console.error("cairndb-relay: a fault, so the relay starts again:", error);
        this.ctx.abort("a fault in the relay");
      }
      throw error;
    } finally {
      const [read, written] = take_rows();
      this.log("event", { kind, read, written });
    }
  }

  /** Sends what an event gave, and closes what it closed. */
  carryOut(outputs) {
    for (const [id, what] of outputs) {
      const open = this.#open.get(id);
      if (!open) continue;
      if (typeof what === "number") {
        this.#open.delete(id);
        this.#close(id, open.socket, open.label, what);
        continue;
      }
      const isLoggedIn = this.relay.logged_in(id);
      const messages = this.#unread.send(id, open.label, isLoggedIn, what, Date.now());
      if (!messages) {
        this.#end(id, 1013);
        continue;
      }
      try {
        for (const message of messages) open.socket.send(message);
      } catch {
        this.#end(id, 1011);
      }
    }
  }

  /** Keeps with its socket what the relay knows of a connection, for when the object sleeps. */
  #keep(id) {
    const open = this.#open.get(id);
    const state = open && this.relay.save(id);
    if (!state) return;
    const kept = { id, label: open.label, held: this.#unread.held(id) };
    // One too long to keep does not outlive a sleep.
    if (state.byteLength <= MAX_KEPT - 256) kept.state = state;
    open.socket.serializeAttachment(kept);
  }

  /**
   * Sees to it that the relay's next work is done: by a timer when it is due within seconds, else
   * by an alarm, which lets the object sleep. Stays awake while the relay would forget what still
   * counts for a limit, or a socket has much to read.
   */
  async plan() {
    const now = Date.now();
    const due = this.relay.wakes_at() ?? Number.POSITIVE_INFINITY;
    const awake = this.relay.awake_until(now);
    const short = due - now <= SHORT_WAIT ? due : undefined;
    const ends = Math.min(
      short ?? Number.POSITIVE_INFINITY,
      awake ?? Number.POSITIVE_INFINITY,
      this.#unread.until(),
    );
    if (ends !== this.#timerEnds) {
      clearTimeout(this.#timer);
      this.#timerEnds = ends;
      if (ends < Number.POSITIVE_INFINITY) {
        this.#timer = setTimeout(() => this.#timerEnded(), Math.max(0, ends - now));
      }
    }
    const next = Math.min(short === undefined ? due : due + SHORT_WAIT, now + LONGEST_SLEEP);
    // An alarm that is sooner stays, and looks again then: each new one is a row written.
    if (this.#alarm !== null && this.#alarm <= Math.max(next, now)) return;
    // The alarm of a short wait is not set: the timer is there, and the next message plans again.
    if (short !== undefined && this.#alarm !== null) return;
    this.#alarm = Math.max(next, now);
    this.log("alarm set", { in: this.#alarm - now });
    await this.ctx.storage.setAlarm(this.#alarm);
  }

  async #timerEnded() {
    this.#timer = null;
    this.#timerEnds = Number.POSITIVE_INFINITY;
    await this.#tick();
  }

  async #tick() {
    for (const id of this.#unread.late(Date.now())) {
      if (this.#open.has(id)) this.#end(id, 1013);
      else this.#forget(id);
    }
    this.carryOut(this.run((relay) => relay.tick(Date.now()), "tick"));
    const held = this.relay.held();
    if (held) {
      console.warn(
        `cairndb-relay: the clock is ${Math.round(held / 60_000)} minutes past the last deletion ` +
          "pass, so nothing is deleted now; if the clock is right, set CAIRNDB_RELAY_ACCEPT_CLOCK=1 " +
          "for one pass, then take it away",
      );
    }
    await this.plan();
  }

  async alarm() {
    this.#alarm = null;
    this.log("alarm");
    await this.#tick();
    await moveAttachments(this);
  }

  async fetch(request) {
    try {
      return await this.#answer(request);
    } catch (error) {
      console.error("cairndb-relay:", error);
      return refused(refusal(code("internal")));
    }
  }

  async #answer(request) {
    const url = new URL(request.url);
    const isAccount =
      url.pathname.startsWith(RULES.accountsPath) &&
      /^[^/]+$/.test(url.pathname.slice(RULES.accountsPath.length)) &&
      this.relay.serves_accounts();
    // The app's server asks for all its users from one address, so its requests do not count.
    const isKnown =
      isAccount && this.relay.has_account_key(request.headers.get("authorization") ?? "");
    const label = this.#label(request);
    if (label === undefined) return refused(refusal(code("malformed")));
    const origin = request.headers.get("origin");
    const let_in = origin === null ? 1 : this.relay.origin(origin);
    if (!isKnown) {
      const wait = this.#rates.count(label, Date.now());
      if (wait > 0) {
        const answer = refusalOf(new TooMany(wait));
        return let_in === 2 ? withCors(answer, origin) : answer;
      }
    }
    if (origin !== null && request.method === "OPTIONS") {
      return let_in === 2 ? preflight(origin) : empty(403);
    }
    if (let_in === 0) return empty(403);
    let answer;
    try {
      answer = await (isAccount
        ? accountRequest(this, request, url.pathname, isKnown)
        : this.#route(request, url, label));
    } catch (error) {
      answer = refusalOf(error, this.relay.max_blob());
    }
    return let_in === 2 && answer.status !== 101 ? withCors(answer, origin) : answer;
  }

  #route(request, url, label) {
    if (url.pathname === "/v1/health") return new Response("ok");
    if (url.pathname === "/v1/sync") {
      return request.method === "GET" ? this.#connect(request, label) : empty(501);
    }
    const blob = url.pathname.match(/^\/v1\/blobs\/([^/]*)\/([^/]*)$/);
    return blob ? blobRequest(this, request, url, label, blob[1], blob[2]) : empty(404);
  }

  /** The label of the client's address, which Cloudflare gives in a header of its own. */
  #label(request) {
    const test = this.relay.is_local() ? this.env.CAIRNDB_TEST_ADDRESS_HEADER : undefined;
    const name = test ?? "cf-connecting-ip";
    const address = request.headers.get(name)?.split(",").pop();
    return this.relay.label(address ?? "127.0.0.1");
  }

  async #connect(request, label) {
    if (request.headers.get("upgrade")?.toLowerCase() !== "websocket") return empty(426);
    const most = Math.min(this.relay.max_connections(), MOST_SOCKETS);
    if (this.#open.size + this.#closing.size >= most) return empty(503);
    let fromAddress = 0;
    for (const open of this.#open.values()) if (open.label === label) fromAddress += 1;
    for (const closing of this.#closing.values()) if (closing === label) fromAddress += 1;
    if (fromAddress >= this.relay.connections_per_address()) return empty(429);
    const id = this.#nextId++;
    const outputs = this.run((relay) => relay.connect(id, label, Date.now()), "connect");
    const { 0: client, 1: socket } = new WebSocketPair();
    this.ctx.acceptWebSocket(socket);
    this.#open.set(id, { socket, label });
    this.#keep(id);
    this.carryOut(outputs);
    await this.plan();
    return new Response(null, { status: 101, webSocket: client });
  }

  async webSocketMessage(socket, message) {
    const id = socket.deserializeAttachment()?.id;
    if (!this.#open.has(id)) return;
    const refuse = (name, closeCode, value) => {
      try {
        socket.send(refusal(code(name), value)[1]);
      } catch {}
      this.#end(id, closeCode);
    };
    if (typeof message === "string") return refuse("malformed", 1002);
    const most = this.relay.logged_in(id) ? RULES.maxMessage : RULES.maxBeforeLogin;
    if (message.byteLength > most) return refuse("tooLarge", 1009, most);
    const bytes = new Uint8Array(message);
    const pinged = pong(bytes);
    if (pinged !== undefined) this.#unread.read(id, pinged, Date.now());
    const outputs = this.run((relay) => relay.receive(id, bytes, Date.now()), "message");
    this.carryOut(outputs);
    this.#keep(id);
    await this.plan();
  }

  /** Ends an open connection, for the relay too. */
  #end(id, closeCode) {
    const open = this.#open.get(id);
    if (!open) return;
    this.#open.delete(id);
    this.#close(id, open.socket, open.label, closeCode);
    this.run((relay) => relay.close(id, Date.now()), "close");
  }

  /** Closes the socket of a connection, which counts until the socket is gone. */
  #close(id, socket, label, closeCode) {
    this.#closing.set(id, label);
    this.#unread.closing(id);
    try {
      const held = this.#unread.held(id);
      socket.serializeAttachment({ id, label, held, isClosing: true });
      socket.close(closeCode);
    } catch {}
  }

  #forget(id) {
    this.#closing.delete(id);
    this.#unread.forget(id);
  }

  /**
   * The client closed a connection, or it broke (`isBroken`). One closed with something unread
   * counts for a time: the client may keep the network's connection, and the bytes stay here.
   */
  async #gone(socket, isBroken) {
    const { id, label } = socket.deserializeAttachment() ?? {};
    if (id === undefined) return;
    if (!isBroken && this.#unread.lingers(id, Date.now())) this.#closing.set(id, label);
    else this.#forget(id);
    if (this.#open.delete(id)) this.run((relay) => relay.close(id, Date.now()), "close");
    try {
      socket.serializeAttachment(null);
    } catch {}
    await this.plan();
  }

  async webSocketClose(socket, closeCode) {
    try {
      socket.close(closeCode === 1005 || closeCode === 1006 ? 1000 : closeCode);
    } catch {}
    // Whatever the code says: a client can send 1006 too, which stands for a broken connection.
    await this.#gone(socket, false);
  }

  async webSocketError(socket) {
    await this.#gone(socket, true);
  }
}

/** The variables of the relay, each as a text: they may be numbers or booleans too. */
function variables(env) {
  const all = {};
  for (const [name, value] of Object.entries(env)) {
    if (!name.startsWith("CAIRNDB_RELAY_")) continue;
    if (!["string", "number", "boolean"].includes(typeof value)) {
      throw new Error(`${name}: a text or a number`);
    }
    all[name] = String(value);
  }
  return all;
}
