/**
 * Snapshots and attachments (spec/sync.md section 4.1): up in parts, down by ranges.
 */
import { drain, empty, refused, TooMany, within } from "./http.js";
import { moveAttachments } from "./moves.js";
import {
  BlobKey,
  code,
  download_range,
  refusal,
  upload_range,
} from "./pkg/cairndb_relay_cloudflare.js";

/** The most bytes stored at once, and the most of a download from the store. */
const PART = 4 << 20;
/** A download while memory is short. */
const SHORT_PART = 1 << 20;
/** The least step by which a part's memory grows. */
const STEP = 64 << 10;
/** The longest a part holds memory: then what came is stored. */
const PART_HOLD = 10_000;
/** The slowest a transfer may be, in bytes a millisecond: 16 KiB a second. */
const LEAST_RATE = (16 << 10) / 1000;
/** The time an upload has on top of that, and how far ahead of it earlier bytes may put it. */
const GRACE = 10_000;
const AHEAD = 30_000;
/** How long the rest of a refused upload is read, so that the client gets the answer. */
const DISCARD_TIME = 15_000;
/** The least time a client has to read a download. */
const LEAST_READ_TIME = 60_000;

export async function blobRequest(object, request, url, label, database, address) {
  const key = new BlobKey(database, address, request.headers.get("authorization") ?? undefined);
  try {
    switch (request.method) {
      case "PUT":
        return await put(object, request, url, label, key);
      case "HEAD":
        return head(object, key);
      case "GET":
        return await get(object, request, label, key);
      case "DELETE": {
        const gone = object.run((relay) => relay.delete_blob(key, Date.now()), "blob");
        await object.plan();
        object.ctx.waitUntil(moveAttachments(object));
        return empty(gone ? 204 : 202);
      }
      default:
        return empty(405);
    }
  } finally {
    key.free();
  }
}

function head(object, key) {
  const found = object.run((relay) => relay.blob_length(key, Date.now()), "read");
  if (!found) return empty(404);
  const [stored, size] = found;
  const range = stored === 0 ? `bytes */${size}` : `bytes 0-${stored - 1}/${size}`;
  return empty(200, { "content-length": String(size), "content-range": range });
}

async function put(object, request, url, label, key) {
  const [start, length, size] = upload_range(
    request.headers.get("content-range") ?? undefined,
    request.headers.get("content-length") ?? undefined,
  );
  let already;
  let failure;
  try {
    const begin = (relay) => relay.start_upload(key, start, size, Date.now());
    already = object.run(begin, "blob") !== undefined;
  } catch (error) {
    failure = error;
  }
  if (failure !== undefined || already) {
    const sent = Math.max(length, Number(request.headers.get("content-length") ?? 0));
    // Its bytes are dropped as they come. Anyone can ask for this, so it takes no place among the
    // transfers; without a place of its own the answer goes out at once.
    const giveBack = sent <= PART ? object.refusedUploads.take(label) : undefined;
    if (giveBack) await drain(request.body, PART, DISCARD_TIME).finally(giveBack);
    if (failure !== undefined) throw failure;
    return empty(200);
  }
  const giveBack = object.transfers.take(label, key.token());
  try {
    const snapshot = url.searchParams.get("snapshot") === "1";
    const upload = new Upload(object, label, key, snapshot, start, length, size);
    const isWhole = await upload.run(request.body);
    await object.plan();
    if (isWhole) object.ctx.waitUntil(moveAttachments(object));
    return empty(isWhole ? 200 : 202);
  } finally {
    giveBack();
  }
}

/** One upload: its bytes are stored a part at a time. */
class Upload {
  #object;
  #label;
  #key;
  #snapshot;
  #size;
  /** Where the next part goes, and where the upload ends. */
  #offset;
  #end;
  #stored;
  /** The part being filled: its bytes, how many came, and until when it may hold them. */
  #part = new Uint8Array(0);
  #filled = 0;
  #hold = Number.POSITIVE_INFINITY;
  /** For the least rate: the start, and the time that the bytes so far have bought. */
  #started = Date.now();
  #bought = 0;

  constructor(object, label, key, snapshot, start, length, size) {
    this.#object = object;
    this.#label = label;
    this.#key = key;
    this.#snapshot = snapshot;
    this.#size = size;
    this.#offset = start;
    this.#end = start + length;
    this.#stored = start;
  }

  /** Whether the blob is whole after it. */
  async run(body) {
    if (this.#offset === this.#end) {
      this.#store();
      return this.#stored === this.#size;
    }
    const reader = body?.getReader();
    if (!reader) throw code("malformed");
    try {
      let reading;
      while (this.#offset + this.#filled < this.#end) {
        reading ??= reader.read().catch(() => "broken");
        const behind = this.#started + GRACE + this.#bought;
        const wait = Math.min(behind, this.#hold) - Date.now();
        const step = await within(wait, reading, "late");
        if (step === "late" && this.#hold < behind) {
          // Held long enough: stored, and the upload goes on.
          this.#store();
          continue;
        }
        // Too slow, or the connection broke: what came is kept, and the client goes on from it.
        if (step === "late" || step === "broken") break;
        reading = undefined;
        if (step.done) throw code("malformed");
        const left = this.#end - this.#offset - this.#filled;
        if (step.value.byteLength > left) throw code("malformed");
        this.#take(step.value);
      }
      if (this.#offset + this.#filled === this.#end) await this.#checkEnd(reader);
      if (this.#filled > 0) this.#store();
    } finally {
      this.#release();
      reader.cancel().catch(() => {});
    }
    return this.#stored === this.#size;
  }

  /** Refuses a body that goes on past its end. One whose end is late is whole all the same. */
  async #checkEnd(reader) {
    const wait = Math.min(this.#started + GRACE + this.#bought, this.#hold) - Date.now();
    const step = await within(
      wait,
      reader.read().catch(() => undefined),
    );
    if (step?.value?.byteLength > 0) throw code("malformed");
  }

  #take(bytes) {
    let rest = bytes;
    while (rest.byteLength > 0) {
      const room = this.#room(rest.byteLength);
      this.#part.set(rest.subarray(0, room), this.#filled);
      if (this.#filled === 0) this.#hold = Date.now() + PART_HOLD;
      this.#filled += room;
      rest = rest.subarray(room);
      // The last part waits: a body that goes on past its end is refused before it is stored.
      const isLast = this.#offset + this.#filled === this.#end;
      if (this.#filled === PART && !isLast) this.#store();
    }
    // Bytes sent early buy no more than AHEAD from now.
    const most = Math.max(0, Date.now() + AHEAD - this.#started - GRACE);
    this.#bought = Math.min(this.#bought + bytes.byteLength / LEAST_RATE, most);
  }

  /** How many of `more` bytes the part has room for, once its memory has grown. */
  #room(more) {
    const need = Math.min(PART, this.#filled + more);
    if (need > this.#part.byteLength) {
      const most = Math.min(PART, this.#end - this.#offset);
      const grown = Math.min(most, Math.max(need, STEP, 2 * this.#part.byteLength));
      if (!this.#object.transfers.grow(this.#label, grown - this.#part.byteLength)) {
        // Memory is short: what came is stored, and its memory filled again.
        if (this.#filled === 0) throw new TooMany(1_000);
        this.#store();
        return this.#room(more);
      }
      const part = new Uint8Array(grown);
      part.set(this.#part.subarray(0, this.#filled));
      this.#part = part;
    }
    return need - this.#filled;
  }

  #store() {
    const bytes = this.#part.subarray(0, this.#filled);
    const [offset, size, snapshot] = [this.#offset, this.#size, this.#snapshot];
    const store = (relay) => relay.put_blob(this.#key, offset, size, bytes, snapshot, Date.now());
    this.#stored = this.#object.run(store, "blob");
    this.#offset += this.#filled;
    this.#release();
  }

  #release() {
    this.#object.transfers.shrink(this.#label, this.#part.byteLength);
    this.#part = new Uint8Array(0);
    this.#filled = 0;
    this.#hold = Number.POSITIVE_INFINITY;
  }
}

async function get(object, request, label, key) {
  const given = request.headers.get("range") ?? undefined;
  const [start, end] = download_range(given);
  const giveBack = object.transfers.take(label, key.token());
  let held = 0;
  const done = () => {
    object.transfers.shrink(label, held);
    held = 0;
    giveBack();
  };
  try {
    // The bytes of a part are in memory until the client has read them.
    const most = object.transfers.isShort(label) ? SHORT_PART : PART;
    if (!object.transfers.grow(label, most)) throw new TooMany(1_000);
    held = most;
    const last = Math.min(end ?? Number.MAX_SAFE_INTEGER, start + most);
    let found;
    try {
      found = object.run((relay) => relay.get_blob(key, start, last, Date.now()), "read");
    } catch (error) {
      if (error !== code("malformed") || given === undefined) throw error;
      done();
      return refused([416, refusal(error)[1]]);
    }
    const [size, what] = found;
    const isInR2 = typeof what === "string";
    const length = isInR2 ? found[3] : what.byteLength;
    const body = isInR2 ? await fromR2(object, key, found) : what;
    // What comes from R2 passes through, a little at a time.
    const kept = Math.min(held, isInR2 ? 4 * STEP : length);
    object.transfers.shrink(label, held - kept);
    held = kept;
    const headers = {
      "content-length": String(length),
      "content-type": "application/octet-stream",
    };
    // A range is answered as one, also when it is all of the blob; an empty blob has none.
    const whole = size === 0 || (given === undefined && length === size);
    if (!whole) headers["content-range"] = `bytes ${start}-${start + length - 1}/${size}`;
    const status = whole ? 200 : 206;
    if (length === 0) {
      done();
      return new Response(null, { status, headers });
    }
    const { readable, writable } = new FixedLengthStream(length);
    // Ended from the side that writes: the answer holds the other one.
    const tooSlow = new AbortController();
    const time = Math.max(LEAST_READ_TIME, length / LEAST_RATE);
    const timer = setTimeout(() => tooSlow.abort(new Error("too slow")), time);
    const sent = isInR2
      ? body.pipeTo(writable, { signal: tooSlow.signal })
      : write(writable, body, tooSlow.signal);
    // What it holds is given back once the writing has ended, not before.
    object.ctx.waitUntil(
      sent
        .catch(() => {})
        .finally(() => {
          clearTimeout(timer);
          done();
        }),
    );
    return new Response(readable, { status, headers });
  } catch (error) {
    done();
    throw error;
  }
}

async function write(writable, bytes, signal) {
  const writer = writable.getWriter();
  signal.addEventListener("abort", () => writer.abort(signal.reason).catch(() => {}));
  for (let at = 0; at < bytes.byteLength; at += STEP) {
    await writer.write(bytes.subarray(at, at + STEP));
  }
  await writer.close();
}

/** The body of the part of a blob that R2 holds. */
async function fromR2(object, key, [size, name, offset, length]) {
  const file = await object.env.CONTENT.get(name, { range: { offset, length } });
  // While R2 answered, the device may have been removed or the blob deleted.
  const still = object.run((relay) => relay.blob_length(key, Date.now()), "read");
  if (!still) throw code("blobNotFound");
  if (file?.size !== size) {
    console.error("cairndb-relay: a file in R2 is missing or has another length:", name);
    file?.body.cancel().catch(() => {});
    throw code("internal");
  }
  return file.body;
}
