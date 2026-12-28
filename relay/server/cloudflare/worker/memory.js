/**
 * The memory for bytes on their way. A Durable Object has 128 MB for everything, so what clients
 * send slowly or do not read is counted: blob transfers here in `Transfers`, and what WebSockets
 * have not read in `Unread`.
 */
import { RULES, TooMany } from "./http.js";
import { ping, refuse_reply } from "./pkg/cairndb_relay_cloudflare.js";

/** The memory for the parts of uploads and the answers of downloads. */
const TRANSFER_BYTES = { all: 24 << 20, address: 8 << 20, first: 1 << 20, reserve: 8 << 20 };
/** Transfers at once in all: each has buffers of the platform's too. */
const TRANSFERS = 100;
/** How long a client waits that has as many transfers as it may, or finds no memory. */
const WAIT = 1_000;

/** Memory in pools, each shared by the addresses. */
class Shares {
  #pools;
  /** The bytes taken, by pool, and by pool and address. */
  #taken = new Map();

  constructor(pools) {
    this.#pools = pools;
  }

  /**
   * Whether an address may take `bytes` more: up to its share, and never more in all than it leaves
   * free. So a few addresses cannot take a whole pool, however long they hold what they have. Some
   * pools have a reserve beside, for addresses that hold no more than `first`.
   */
  fits(label, pool, bytes) {
    const { all, address, first = 0, reserve = 0 } = this.#pools[pool];
    const left = all - (this.#taken.get(pool) ?? 0) - bytes;
    const taken = (this.#taken.get(`${pool} ${label}`) ?? 0) + bytes;
    return taken <= Math.min(address, left) || (taken <= first && left + reserve >= 0);
  }

  add(label, pool, bytes) {
    for (const key of [pool, `${pool} ${label}`]) {
      const taken = (this.#taken.get(key) ?? 0) + bytes;
      if (taken === 0) this.#taken.delete(key);
      else this.#taken.set(key, taken);
    }
  }
}

/** The blob transfers under way, by address and by session token, and the bytes they hold. */
export class Transfers {
  #byKey = new Map();
  #count = 0;
  #bytes = new Shares({ transfers: TRANSFER_BYTES });
  #perAddress;

  constructor(perAddress) {
    this.#perAddress = perAddress;
  }

  /** A place for one more: what gives it back. Throws when there is none. */
  take(label, token) {
    const counts = (key) => this.#byKey.get(key) ?? 0;
    if (
      this.#count >= TRANSFERS ||
      counts(label) >= this.#perAddress ||
      counts(token) >= RULES.transfersPerToken
    ) {
      throw new TooMany(WAIT);
    }
    const add = (key, more) => {
      if (counts(key) + more === 0) this.#byKey.delete(key);
      else this.#byKey.set(key, counts(key) + more);
    };
    this.#count += 1;
    for (const key of [label, token]) add(key, 1);
    let held = true;
    return () => {
      if (!held) return;
      held = false;
      this.#count -= 1;
      for (const key of [label, token]) add(key, -1);
    };
  }

  /** Takes `bytes` of the memory for an address, if it may have them. */
  grow(label, bytes) {
    if (!this.#bytes.fits(label, "transfers", bytes)) return false;
    this.#bytes.add(label, "transfers", bytes);
    return true;
  }

  /** Whether half of the memory, or of what the address may have, is taken: downloads are shorter. */
  isShort(label) {
    return !this.#bytes.fits(label, "transfers", TRANSFER_BYTES.address / 2 + 1);
  }

  /** Gives `bytes` back. */
  shrink(label, bytes) {
    this.#bytes.add(label, "transfers", -bytes);
  }
}

/** The uploads that were refused and are still read, so that the client gets the answer. */
const REFUSED_UPLOADS = 32;
const REFUSED_PER_ADDRESS = 4;

export class RefusedUploads {
  #byLabel = new Map();
  #count = 0;

  /** A place for one: what gives it back, or nothing when there is none. */
  take(label) {
    const ofLabel = this.#byLabel.get(label) ?? 0;
    if (this.#count >= REFUSED_UPLOADS || ofLabel >= REFUSED_PER_ADDRESS) return undefined;
    this.#count += 1;
    this.#byLabel.set(label, ofLabel + 1);
    return () => {
      this.#count -= 1;
      const left = this.#byLabel.get(label) - 1;
      if (left === 0) this.#byLabel.delete(label);
      else this.#byLabel.set(label, left);
    };
  }
}

/** A message up to this size is small: never refused, but a socket with too many is closed. */
const SMALL = 8 << 10;
/** What a message takes beside its bytes, about. */
const EACH = 256;
/** After this much in small messages the relay asks whether they were read. */
const ASK_AFTER = 8 << 10;
/** What a connection may always leave unread, however much others hold: a login, or one mailbox. */
const ALWAYS = 20 << 10;
/**
 * What may be unread in all and by one address: of large replies, of small messages, and of
 * everything sent to connections without a login, which anyone can open. An address may have two of
 * the largest replies: a device asks for the next as soon as it has one, before its `pong`.
 */
const MOST = {
  large: { all: 36 << 20, address: 13 << 20, first: 320 << 10, reserve: 4 << 20 },
  small: { all: 8 << 20, address: 2 << 20 },
  noLogin: { all: 4 << 20, address: 256 << 10 },
};
/** How long a socket may take to read what it was sent, and at most while it reads the rest. */
const READ_TIME = 5 * 60_000;
const LONGEST_READ = 15 * 60_000;
/**
 * How long what a client did not read counts after the client closed the connection: at least, and
 * in bytes a millisecond. The platform tells of the close at once, and goes on sending.
 */
const LINGERS = 60_000;
const LEAST_RATE = (16 << 10) / 1000;

/**
 * What each WebSocket was sent and has not read. The platform does not say how much waits in its
 * buffers, so the relay asks the device: after a large message, or some small ones, it sends a
 * `ping`, whose `pong` comes back only once everything before it was read (spec/sync.md section
 * 4.2). The ping's id is random, so that a client cannot answer one that it did not read. A
 * connection counts until its socket is gone, also after the relay closed it.
 */
export class Unread {
  /**
   * For each connection: its label, the small bytes since its last ping, which count for no pool
   * yet, and its pings without an answer, each with the bytes that it asks about and their pool.
   */
  #open = new Map();
  #shares = new Shares(MOST);

  /**
   * What to send for `message` to the connection `id`: the message or its refusal, with a `ping`
   * after it if one is due. Nothing when the socket must be closed.
   */
  send(id, label, isLoggedIn, message, now) {
    const open = this.#opened(id, label);
    const isLarge = message.byteLength > SMALL;
    const bytes = message.byteLength + EACH;
    if (!isLarge && open.since + bytes < ASK_AFTER) {
      open.since += bytes;
      return [message];
    }
    const pool = isLoggedIn ? (isLarge ? "large" : "small") : "noLogin";
    const asked = open.since + bytes;
    if (this.held(id) + bytes > ALWAYS && !this.#shares.fits(label, pool, asked)) {
      // Only a reply can be asked for again.
      const refusal = isLarge ? refuse_reply(message, WAIT) : undefined;
      return refusal && this.send(id, label, isLoggedIn, refusal, now);
    }
    open.since = 0;
    const ask = this.#newId(open);
    this.#hold(open, { id: ask, pool, bytes: asked, until: now + READ_TIME, sent: now });
    return [message, ping(ask)];
  }

  #opened(id, label) {
    let open = this.#open.get(id);
    if (!open) {
      open = { label, since: 0, pings: [], isClosing: false };
      this.#open.set(id, open);
    }
    return open;
  }

  #newId(open) {
    for (;;) {
      const [id] = crypto.getRandomValues(new Uint32Array(1));
      if (id !== 0 && !open.pings.some((sent) => sent.id === id)) return id;
    }
  }

  #hold(open, asked) {
    open.pings.push(asked);
    this.#shares.add(open.label, asked.pool, asked.bytes);
  }

  #giveBack(label, pings) {
    for (const { pool, bytes } of pings) this.#shares.add(label, pool, -bytes);
  }

  /** The connection `id` answered the ping `asked`: it read everything before it. */
  read(id, asked, now) {
    const open = this.#open.get(id);
    const at = open?.pings.findIndex((sent) => sent.id === asked) ?? -1;
    if (at < 0) return;
    this.#giveBack(open.label, open.pings.splice(0, at + 1));
    // It reads: the rest has its time from now, within bounds.
    for (const ping of open.pings) ping.until = Math.min(now + READ_TIME, ping.sent + LONGEST_READ);
  }

  /** The bytes that the connection `id` may have unread. */
  held(id) {
    const open = this.#open.get(id);
    return open ? open.pings.reduce((sum, { bytes }) => sum + bytes, open.since) : 0;
  }

  /** The relay closed the connection `id`: it counts until its socket is gone. */
  closing(id) {
    const open = this.#open.get(id);
    if (open) open.isClosing = true;
  }

  /** Takes back what a connection held before the object slept. */
  restore(id, label, held, isClosing) {
    const open = this.#opened(id, label);
    open.isClosing = isClosing;
    // As before the sleep, a little that was not asked about counts for no pool.
    if (isClosing && held >= ASK_AFTER) this.#hold(open, { id: 0, pool: "large", bytes: held });
    else open.since = held;
  }

  /**
   * The client closed the connection `id`. Whether it may still have something to read: then it
   * counts for a time, until `late` names it.
   */
  lingers(id, now) {
    const open = this.#open.get(id);
    if (!open || open.pings.length === 0) return false;
    open.isClosing = false;
    open.pings[0].until = now + Math.max(LINGERS, this.held(id) / LEAST_RATE);
    return true;
  }

  /** The socket of the connection `id` is gone. */
  forget(id) {
    const open = this.#open.get(id);
    if (open) this.#giveBack(open.label, open.pings);
    this.#open.delete(id);
  }

  /** The connections with something to read whose time is counted, and until when the first of it waits. */
  #waiting() {
    return [...this.#open]
      .filter(([, open]) => !open.isClosing && open.pings.length > 0)
      .map(([id, open]) => ({ id, until: open.pings[0].until }));
  }

  /** The connections whose time to read is over. */
  late(now) {
    return this.#waiting()
      .filter(({ until }) => until <= now)
      .map(({ id }) => id);
  }

  /** When the next one is late: the object must not sleep before, or the counts are lost. */
  until() {
    return Math.min(...this.#waiting().map(({ until }) => until), Number.POSITIVE_INFINITY);
  }
}
