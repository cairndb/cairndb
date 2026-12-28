/**
 * CairnDB's relay on Cloudflare. The relay runs in one Durable Object: its store is the object's
 * SQLite, and its rules are the relay's own code as WebAssembly (`pkg/`, built from `../src`).
 * This file moves the bytes, keeps the time and lets the object sleep; no rule of sync is here.
 */
import { DurableObject } from "cloudflare:workers";
import { accountRequest } from "./accounts.js";
import { blobRequest, moveAttachments } from "./blobs.js";
import { empty, preflight, RequestRates, refused, withCors } from "./http.js";
import {
  code,
  initSync,
  RelayObject,
  refusal,
  take_rolled_back,
  take_rows,
} from "./pkg/cairndb_relay_cloudflare.js";
import wasm from "./pkg/cairndb_relay_cloudflare_bg.wasm";

initSync({ module: wasm });

/** The longest message (spec/sync.md section 14), and the longest before a login. */
const MAX_MESSAGE = 6 << 20;
const MAX_BEFORE_LOGIN = 256 << 10;
/** What a socket may keep while the object sleeps. */
const MAX_KEPT = 16_384;
/** Less than the day after which the relay takes its clock to be wrong. */
const LONGEST_SLEEP = 20 * 60 * 60_000;
/** A wait up to this long is a timer: an alarm costs more than staying awake for it. */
const SHORT_WAIT = 2_000;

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
  #nextId = 1;
  #rates = new RequestRates();
  /** When the alarm goes off, if one is set. */
  #alarm = null;
  /** The timer for a short wait or for staying awake, and when it ends. */
  #timer = null;
  #timerEnds = Number.POSITIVE_INFINITY;
  #maxConnections;
  #perAddress;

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
    const variables = Object.fromEntries(
      Object.entries(this.env).filter(
        ([name, value]) => name.startsWith("CAIRNDB_RELAY_") && typeof value === "string",
      ),
    );
    this.#maxConnections = wholeNumber(variables, "CAIRNDB_RELAY_MAX_CONNECTIONS", 10_000);
    this.#perAddress = wholeNumber(variables, "CAIRNDB_RELAY_CONNECTIONS_PER_ADDRESS", 32);
    this.#open.clear();
    const lost = [];
    this.ctx.storage.transactionSync(() => {
      this.relay = new RelayObject(this.ctx.storage.sql, JSON.stringify(variables));
      for (const socket of this.ctx.getWebSockets()) {
        const kept = socket.deserializeAttachment();
        if (kept?.state && this.relay.restore(kept.id, kept.state)) {
          this.#open.set(kept.id, { socket, label: kept.label });
          this.#nextId = Math.max(this.#nextId, kept.id + 1);
        } else {
          lost.push(socket);
        }
      }
      this.relay.woke(Date.now());
    });
    take_rolled_back();
    take_rows();
    // The device connects again.
    for (const socket of lost) close(socket, 1012);
  }

  /**
   * Runs one event of the relay in one transaction. When the store asks to undo it, every write
   * of the event is undone, and the relay is built again, since its memory may be ahead of the
   * store. So it is after a fault in the relay's code, which leaves its memory in no known state.
   */
  run(event, kind) {
    let result;
    let refusedWith;
    let undone = false;
    try {
      this.ctx.storage.transactionSync(() => {
        try {
          result = event(this.relay);
        } catch (error) {
          if (typeof error !== "number") throw error;
          refusedWith = error;
        }
        undone = take_rolled_back();
        if (undone) throw new Undone();
      });
    } catch (error) {
      if (!(error instanceof Undone)) {
        this.#wake();
        throw error;
      }
    }
    const [read, written] = take_rows();
    this.log("event", { kind, read, written });
    if (undone) {
      for (const id of this.#open.keys()) this.#keep(id);
      this.#wake();
    }
    if (refusedWith !== undefined) throw refusedWith;
    return result;
  }

  /** Sends what an event gave, and closes what it closed. */
  carryOut(outputs) {
    for (const [id, what] of outputs) {
      const socket = this.#open.get(id)?.socket;
      if (!socket) continue;
      if (typeof what === "number") {
        this.#open.delete(id);
        close(socket, what);
        continue;
      }
      try {
        socket.send(what);
      } catch {
        this.#gone(id);
      }
    }
  }

  /** Keeps with its socket what the relay knows of a connection, for when the object sleeps. */
  #keep(id) {
    const open = this.#open.get(id);
    const state = open && this.relay.save(id);
    if (!state) return;
    if (state.byteLength > MAX_KEPT - 256) {
      // Too long to keep: this connection does not outlive a sleep.
      open.socket.serializeAttachment({ id });
    } else {
      open.socket.serializeAttachment({ id, label: open.label, state });
    }
  }

  /**
   * Sees to it that the relay's next work is done: by a timer when it is due within seconds, else
   * by an alarm, which lets the object sleep. Stays awake while the relay would forget what still
   * counts for a limit.
   */
  async plan() {
    const now = Date.now();
    const due = this.relay.wakes_at() ?? Number.POSITIVE_INFINITY;
    const awake = this.relay.awake_until(now);
    const short = due - now <= SHORT_WAIT ? due : undefined;
    const ends = Math.min(short ?? Number.POSITIVE_INFINITY, awake ?? Number.POSITIVE_INFINITY);
    if (ends < this.#timerEnds) {
      clearTimeout(this.#timer);
      this.#timerEnds = ends;
      this.#timer = setTimeout(() => this.#timerEnded(), Math.max(0, ends - now));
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
    this.carryOut(this.run((relay) => relay.tick(Date.now()), "tick"));
    const held = this.relay.held();
    if (held) {
      console.warn(
        `cairndb-relay: the clock is ${Math.round(held / 60_000)} minutes past the last deletion ` +
          "pass, so nothing is deleted now; if the clock is right, set CAIRNDB_RELAY_ACCEPT_CLOCK=1 once",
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
      if (typeof error === "number") {
        const value = error === code("tooLarge") ? this.relay.max_blob() : undefined;
        return refused(refusal(error, value));
      }
      console.error("cairndb-relay:", error);
      return refused(refusal(code("internal")));
    }
  }

  async #answer(request) {
    const url = new URL(request.url);
    const isAccount = url.pathname.startsWith("/v1/accounts/") && this.relay.serves_accounts();
    const label = this.#label(request);
    if (label === undefined) return refused(refusal(code("malformed")));
    if (!isAccount) {
      const wait = this.#rates.count(label, Date.now());
      if (wait > 0) return refused(refusal(code("rateLimited"), wait));
    }
    const origin = request.headers.get("origin");
    const let_in = origin === null ? 1 : this.relay.origin(origin);
    if (origin !== null && request.method === "OPTIONS") {
      return let_in === 2 ? preflight(origin) : empty(403);
    }
    if (let_in === 0) return empty(403);
    const answer = await this.#route(request, url, label, isAccount);
    return let_in === 2 && answer.status !== 101 ? withCors(answer, origin) : answer;
  }

  #route(request, url, label, isAccount) {
    if (url.pathname === "/v1/health") return new Response("ok");
    if (url.pathname === "/v1/sync") {
      return request.method === "GET" ? this.#connect(request, label) : empty(501);
    }
    if (isAccount) return accountRequest(this, request, url.pathname.slice("/v1/accounts/".length));
    const blob = url.pathname.match(/^\/v1\/blobs\/([^/]*)\/([^/]*)$/);
    return blob ? blobRequest(this, request, url, blob[1], blob[2]) : empty(404);
  }

  /** The label of the client's address, which Cloudflare gives in a header of its own. */
  #label(request) {
    const name = this.env.CAIRNDB_TEST_ADDRESS_HEADER ?? "cf-connecting-ip";
    const address = request.headers.get(name)?.split(",").pop();
    return this.relay.label(address ?? "127.0.0.1");
  }

  async #connect(request, label) {
    if (request.headers.get("upgrade")?.toLowerCase() !== "websocket") return empty(426);
    if (this.#open.size >= this.#maxConnections) return empty(503);
    let fromAddress = 0;
    for (const open of this.#open.values()) if (open.label === label) fromAddress += 1;
    if (fromAddress >= this.#perAddress) return empty(429);
    const id = this.#nextId++;
    const token = request.headers.get("cairndb-app-token");
    const outputs = this.run(
      (relay) =>
        relay.connect(
          id,
          label,
          token === null ? undefined : new TextEncoder().encode(token),
          Date.now(),
        ),
      "connect",
    );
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
      this.#gone(id);
      try {
        socket.send(refusal(code(name), value)[1]);
      } catch {}
      close(socket, closeCode);
    };
    if (typeof message === "string") return refuse("malformed", 1002);
    const most = this.relay.logged_in(id) ? MAX_MESSAGE : MAX_BEFORE_LOGIN;
    if (message.byteLength > most) return refuse("tooLarge", 1009, most);
    const outputs = this.run(
      (relay) => relay.receive(id, new Uint8Array(message), Date.now()),
      "message",
    );
    this.carryOut(outputs);
    this.#keep(id);
    await this.plan();
  }

  #gone(id) {
    if (this.#open.delete(id)) this.run((relay) => relay.close(id, Date.now()), "close");
  }

  webSocketClose(socket, closeCode) {
    this.#gone(socket.deserializeAttachment()?.id);
    close(socket, closeCode === 1005 || closeCode === 1006 ? 1000 : closeCode);
  }

  webSocketError(socket) {
    this.#gone(socket.deserializeAttachment()?.id);
  }
}

/** Thrown to undo a transaction. */
class Undone extends Error {}

/** Closes a socket that may be closed already. */
function close(socket, closeCode) {
  try {
    socket.close(closeCode);
  } catch {}
}

/** The whole number from 1 in the variable `name`, or `usual`. */
function wholeNumber(variables, name, usual) {
  const text = variables[name];
  if (text === undefined) return usual;
  if (!/^[1-9][0-9]{0,14}$/.test(text)) {
    throw new Error(`${name}: a whole number of at least 1, not ${text}`);
  }
  return Number(text);
}
