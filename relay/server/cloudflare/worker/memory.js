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

/** Replies up to this size are not counted, so never refused: 32 connections of an address. */
const UNCOUNTED = 8 << 10;
/**
 * What may be unread in all, by one address, and of small messages by a socket. An address may have
 * two of the largest replies: a device asks for the next as soon as it has one, before its `pong`.
 */
const UNREAD_BYTES = 40 << 20;
const UNREAD_PER_ADDRESS = 13 << 20;
const UNREAD_SMALL = 1 << 20;
/** How long a socket may take to read what it was sent. */
const READ_TIME = 5 * 60_000;

/**
 * What each WebSocket was sent and has not read. The platform does not say how much waits in its
 * buffers, so the relay asks the device: after enough bytes it sends a `ping`, whose `pong` comes
 * back only once everything before it was read (spec/sync.md section 4.2).
 */
export class Unread {
  /** For each connection: its label, the bytes since the last ping, and each ping unanswered. */
  #open = new Map();
  #all = 0;
  #byLabel = new Map();
  #nextPing = 1;

  #add(label, bytes) {
    this.#all += bytes;
    this.#byLabel.set(label, (this.#byLabel.get(label) ?? 0) + bytes);
    if (this.#byLabel.get(label) === 0) this.#byLabel.delete(label);
  }

  /**
   * What to send for `message` to the connection `id`: the message or its refusal, with a `ping`
   * after it if one is due. Nothing when the socket must be closed.
   */
  send(id, label, message, now) {
    let open = this.#open.get(id);
    const isLarge = message.byteLength > UNCOUNTED;
    if (!isLarge && (open?.small ?? 0) + message.byteLength > UNREAD_SMALL) return undefined;
    if (isLarge) {
      const ofLabel = (this.#byLabel.get(label) ?? 0) + message.byteLength;
      if (ofLabel > UNREAD_PER_ADDRESS || this.#all + message.byteLength > UNREAD_BYTES) {
        const refusal = refuse_reply(message, WAIT);
        // Only a reply can be asked for again.
        return refusal && [refusal];
      }
    }
    if (!open) {
      open = { label, small: 0, since: 0, pings: [] };
      this.#open.set(id, open);
    }
    if (isLarge) this.#add(label, message.byteLength);
    else open.small += message.byteLength;
    open.since += message.byteLength;
    // Many small ones count too, though they are not refused.
    if (!isLarge && open.since < UNREAD_SMALL / 4) return [message];
    const pinged = this.#nextPing;
    this.#nextPing = (this.#nextPing % 0x7fff_ffff) + 1;
    open.pings.push({
      id: pinged,
      large: isLarge ? message.byteLength : 0,
      small: open.small,
      until: now + READ_TIME,
    });
    open.since = 0;
    return [message, ping(pinged)];
  }

  /** The connection `id` answered the ping `pinged`: it read everything before it. */
  read(id, pinged, now) {
    const open = this.#open.get(id);
    const at = open?.pings.findIndex((sent) => sent.id === pinged) ?? -1;
    if (at < 0) return;
    const done = open.pings.splice(0, at + 1);
    for (const { large } of done) this.#add(open.label, -large);
    const { small } = done[done.length - 1];
    open.small -= small;
    // It reads: the rest has its time from now.
    for (const sent of open.pings) {
      sent.small -= small;
      sent.until = now + READ_TIME;
    }
  }

  /** The connection `id` is gone. */
  forget(id) {
    const open = this.#open.get(id);
    for (const { large } of open?.pings ?? []) this.#add(open.label, -large);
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
