/**
 * The memory for bytes on their way. A Durable Object has 128 MB for everything, so what clients
 * send slowly or do not read is counted: blob transfers here in `Transfers`, and what WebSockets
 * have not read in `Unread`.
 */
import { RULES, TooMany } from "./http.js";
import { ping, refuse_reply } from "./pkg/cairndb_relay_cloudflare.js";

/** The memory for the parts of uploads and the answers of downloads. */
const TRANSFER_BYTES = 32 << 20;
/** Transfers at once in all: each has buffers of the platform's too. */
const TRANSFERS = 100;
/** How long a client waits that has as many transfers as it may, or finds no memory. */
const WAIT = 1_000;

/** The blob transfers under way, by address and by session token, and the bytes they hold. */
export class Transfers {
  #byKey = new Map();
  #count = 0;
  #bytes = 0;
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

  /** Takes `bytes` of the memory, if they are free. */
  grow(bytes) {
    if (this.#bytes + bytes > TRANSFER_BYTES) return false;
    this.#bytes += bytes;
    return true;
  }

  /** Whether half of the memory is taken: then downloads are shorter. */
  isShort() {
    return this.#bytes > TRANSFER_BYTES / 2;
  }

  /** Gives `bytes` back. */
  shrink(bytes) {
    this.#bytes -= bytes;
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
const ASK_AFTER = 32 << 10;
/**
 * What may be unread in all and by one address: of large replies, and of small messages. An address
 * may have two of the largest replies: a device asks for the next as soon as it has one, before its
 * `pong`.
 */
const MOST = {
  large: { all: 40 << 20, address: 13 << 20 },
  small: { all: 16 << 20, address: 4 << 20 },
};
/** Small messages of one socket. */
const SMALL_OF_SOCKET = 1 << 20;
/** How long a socket may take to read what it was sent. */
const READ_TIME = 5 * 60_000;

/**
 * What each WebSocket was sent and has not read. The platform does not say how much waits in its
 * buffers, so the relay asks the device: after a large message, or many small ones, it sends a
 * `ping`, whose `pong` comes back only once everything before it was read (spec/sync.md section
 * 4.2). The ping's id is random, so that a client cannot answer one that it did not read.
 */
export class Unread {
  /**
   * For each connection: its label, the small bytes since its last ping, and its pings without an
   * answer, each with what it asks about. Only that counts for the address and in all.
   */
  #open = new Map();
  #all = { large: 0, small: 0 };
  #byLabel = new Map();

  #add(label, kind, bytes) {
    const ofLabel = this.#byLabel.get(label) ?? { large: 0, small: 0 };
    ofLabel[kind] += bytes;
    this.#all[kind] += bytes;
    if (ofLabel.large === 0 && ofLabel.small === 0) this.#byLabel.delete(label);
    else this.#byLabel.set(label, ofLabel);
  }

  #fits(label, kind, bytes) {
    const ofLabel = this.#byLabel.get(label)?.[kind] ?? 0;
    return ofLabel + bytes <= MOST[kind].address && this.#all[kind] + bytes <= MOST[kind].all;
  }

  /**
   * What to send for `message` to the connection `id`: the message or its refusal, with a `ping`
   * after it if one is due. Nothing when the socket must be closed.
   */
  send(id, label, message, now) {
    const bytes = message.byteLength + EACH;
    if (message.byteLength > SMALL) {
      if (this.#fits(label, "large", bytes)) return this.#ask(id, label, message, bytes, now);
      // Only a reply can be asked for again.
      const refusal = refuse_reply(message, WAIT);
      return refusal && this.send(id, label, refusal, now);
    }
    const open = this.#opened(id, label);
    open.since += bytes;
    if (open.since < ASK_AFTER) return [message];
    const unread = open.pings.reduce((sum, { small }) => sum + small, open.since);
    if (unread > SMALL_OF_SOCKET || !this.#fits(label, "small", open.since)) return undefined;
    return this.#ask(id, label, message, 0, now);
  }

  #opened(id, label) {
    let open = this.#open.get(id);
    if (!open) {
      open = { label, since: 0, pings: [] };
      this.#open.set(id, open);
    }
    return open;
  }

  /** `message` with a ping after it, which asks about `large` bytes and the small ones before. */
  #ask(id, label, message, large, now) {
    const open = this.#opened(id, label);
    const small = open.since;
    open.since = 0;
    this.#add(label, "large", large);
    this.#add(label, "small", small);
    let asked = 0;
    while (asked === 0 || open.pings.some((sent) => sent.id === asked)) {
      [asked] = crypto.getRandomValues(new Uint32Array(1));
    }
    open.pings.push({ id: asked, large, small, until: now + READ_TIME });
    return [message, ping(asked)];
  }

  #giveBack(label, pings) {
    for (const { large, small } of pings) {
      this.#add(label, "large", -large);
      this.#add(label, "small", -small);
    }
  }

  /** The connection `id` answered the ping `asked`: it read everything before it. */
  read(id, asked, now) {
    const open = this.#open.get(id);
    const at = open?.pings.findIndex((sent) => sent.id === asked) ?? -1;
    if (at < 0) return;
    this.#giveBack(open.label, open.pings.splice(0, at + 1));
    // It reads: the rest has its time from now.
    for (const sent of open.pings) sent.until = now + READ_TIME;
  }

  /** The connection `id` is gone. */
  forget(id) {
    const open = this.#open.get(id);
    if (open) this.#giveBack(open.label, open.pings);
    this.#open.delete(id);
  }

  /** The connections that took too long to read. */
  late(now) {
    const isLate = ([, open]) => open.pings.length > 0 && open.pings[0].until <= now;
    return [...this.#open].filter(isLate).map(([id]) => id);
  }

  /** When the next one is late: the object must not sleep before, or the counts are lost. */
  until() {
    let first = Number.POSITIVE_INFINITY;
    for (const { pings } of this.#open.values()) {
      if (pings.length > 0) first = Math.min(first, pings[0].until);
    }
    return first;
  }
}
