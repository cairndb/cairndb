/**
 * Snapshots and attachments (spec/sync.md section 4.1): up in parts, down by ranges. Whole
 * attachments move from the object's store to R2 when the Worker has a bucket named CONTENT.
 */
import { empty, refused } from "./http.js";
import { code, refusal } from "./pkg/cairndb_relay_cloudflare.js";

/** The bytes stored at once. */
const UPLOAD_PART = 4 << 20;
/** R2 takes parts of one size, of 5 MiB at least. */
const R2_PART = 8 << 20;

/** The objects that move attachments now: one at a time each. */
const moving = new WeakSet();

export async function blobRequest(object, request, url, database, address) {
  const bearer = request.headers.get("authorization")?.match(/^Bearer +([A-Za-z0-9_-]{43})$/i);
  if (!bearer) throw code("unauthenticated");
  const text = atob(bearer[1].replaceAll("-", "+").replaceAll("_", "/"));
  const token = Uint8Array.from(text, (c) => c.charCodeAt(0));
  const now = Date.now();
  switch (request.method) {
    case "PUT":
      return put(object, request, url, token, database, address);
    case "HEAD": {
      const found = object.relay.blob_length(token, database, address, now);
      if (!found) return empty(404);
      const [stored, size] = found;
      const range = stored === 0 ? `bytes */${size}` : `bytes 0-${stored - 1}/${size}`;
      return new Response(null, {
        headers: { "content-length": String(size), "content-range": range },
      });
    }
    case "GET":
      return get(object, request, token, database, address, now);
    case "DELETE": {
      const gone = object.run((relay) => relay.delete_blob(token, database, address, now), "blob");
      await object.plan();
      object.ctx.waitUntil(moveAttachments(object));
      return empty(gone ? 204 : 202);
    }
    default:
      return empty(405);
  }
}

async function put(object, request, url, token, database, address) {
  const snapshot = url.searchParams.get("snapshot") === "1";
  const given = request.headers.get("content-range");
  let start = 0;
  let length = Number(request.headers.get("content-length") ?? Number.NaN);
  let size = length;
  if (given !== null) {
    const range = given.match(/^bytes (\d+)-(\d+)\/(\d+)$/);
    if (!range) throw code("malformed");
    const [first, last, whole] = range.slice(1).map(Number);
    if (last < first || last >= whole) throw code("malformed");
    [start, length, size] = [first, last - first + 1, whole];
  }
  if (!Number.isSafeInteger(length)) throw code("malformed");
  const begin = (relay) => relay.start_upload(token, database, address, start, size, Date.now());
  let already;
  try {
    already = object.run(begin, "blob");
  } catch (error) {
    // Read what a small upload still sends, so that the client gets the answer.
    if (length <= UPLOAD_PART) await request.arrayBuffer().catch(() => {});
    throw error;
  }
  if (already !== undefined) {
    if (length <= UPLOAD_PART) await request.arrayBuffer().catch(() => {});
    return empty(200);
  }
  const end = start + length;
  let offset = start;
  let stored = start;
  const store = (bytes) => {
    stored = object.run(
      (relay) =>
        relay.put_blob(token, database, address, offset, size, bytes, snapshot, Date.now()),
      "blob",
    );
    offset += bytes.byteLength;
  };
  let part = new Uint8Array(Math.min(UPLOAD_PART, length));
  let filled = 0;
  if (length === 0) store(part);
  const reader = request.body?.getReader();
  while (reader && offset < end) {
    let step;
    try {
      step = await reader.read();
    } catch {
      // The connection broke: what came is kept.
      if (filled > 0) store(part.subarray(0, filled));
      return empty(202);
    }
    if (step.done) throw code("malformed");
    let bytes = step.value;
    if (offset + filled + bytes.byteLength > end) throw code("malformed");
    while (bytes.byteLength > 0) {
      const taken = bytes.subarray(0, part.byteLength - filled);
      part.set(taken, filled);
      filled += taken.byteLength;
      bytes = bytes.subarray(taken.byteLength);
      if (filled === part.byteLength) {
        store(part);
        filled = 0;
        if (offset < end) part = new Uint8Array(Math.min(UPLOAD_PART, end - offset));
      }
    }
  }
  await object.plan();
  if (stored === size) object.ctx.waitUntil(moveAttachments(object));
  return empty(stored === size ? 200 : 202);
}

async function get(object, request, token, database, address, now) {
  const given = request.headers.get("range");
  let start = 0;
  let end;
  if (given !== null) {
    const range = given.match(/^bytes=(\d+)-(\d*)$/);
    if (!range) throw code("malformed");
    start = Number(range[1]);
    end = range[2] === "" ? undefined : Number(range[2]) + 1;
  }
  let found;
  try {
    found = object.relay.get_blob(token, database, address, start, end, now);
  } catch (error) {
    if (error === code("malformed") && given !== null) return refused([416, refusal(error)[1]]);
    throw error;
  }
  const [size, what] = found;
  let body = what;
  let length = what.byteLength;
  if (typeof what === "string") {
    const [, , offset, most] = found;
    length = most;
    const file = await object.env.CONTENT.get(what, { range: { offset, length } });
    if (!file) throw code("internal");
    body = file.body;
  }
  const whole = given === null && length === size;
  const headers = { "content-length": String(length), "content-type": "application/octet-stream" };
  if (!whole) headers["content-range"] = `bytes ${start}-${start + length - 1}/${size}`;
  return new Response(body, { status: whole ? 200 : 206, headers });
}

/**
 * Moves whole attachments to R2 and deletes the files there that nothing names any more. What fails
 * stays as it is, and is tried again after the next upload, deletion or alarm.
 */
export async function moveAttachments(object) {
  if (!object.env.CONTENT || moving.has(object)) return;
  moving.add(object);
  try {
    for (;;) {
      const move = object.run((relay) => relay.start_move(), "move");
      if (!move) break;
      const [name, size] = move;
      if (!(await toR2(object, name, size))) break;
      object.run((relay) => relay.finish_move(), "move");
      while (object.run((relay) => relay.remove_moved_bytes(), "move"));
    }
    for (;;) {
      const name = object.relay.object_to_delete("");
      if (name === undefined) break;
      await object.env.CONTENT.delete(name);
      object.run((relay) => relay.object_deleted(name), "object");
    }
  } catch (error) {
    console.warn("cairndb-relay: moving attachments to R2:", error);
  } finally {
    moving.delete(object);
  }
}

async function toR2(object, name, size) {
  const read = (at, most) => {
    const pieces = new Uint8Array(Math.min(most, size - at));
    let filled = 0;
    while (filled < pieces.byteLength) {
      const piece = object.relay.read_move(at + filled).subarray(0, pieces.byteLength - filled);
      if (piece.byteLength === 0) return undefined;
      pieces.set(piece, filled);
      filled += piece.byteLength;
    }
    return pieces;
  };
  if (size <= R2_PART) {
    const bytes = read(0, size);
    return bytes !== undefined && Boolean(await object.env.CONTENT.put(name, bytes));
  }
  const upload = await object.env.CONTENT.createMultipartUpload(name);
  const parts = [];
  for (let at = 0; at < size; at += R2_PART) {
    const bytes = read(at, R2_PART);
    if (!bytes) {
      await upload.abort();
      return false;
    }
    parts.push(await upload.uploadPart(parts.length + 1, bytes));
  }
  await upload.complete(parts);
  return true;
}
