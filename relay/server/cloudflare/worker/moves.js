/**
 * Whole attachments move from the object's store to R2 when the Worker has a bucket named CONTENT.
 * What fails stays as it is, and is tried again after the next upload, deletion or alarm.
 */

/** R2 takes parts of one size, of 5 MiB at least. */
const R2_PART = 8 << 20;

/** The objects that move attachments now: one at a time each. */
const moving = new WeakSet();

/** Moves what is whole, and deletes the files that nothing names any more. */
export async function moveAttachments(object) {
  if (!object.env.CONTENT || moving.has(object)) return;
  moving.add(object);
  try {
    await moveAll(object);
    await deleteAll(object);
  } finally {
    moving.delete(object);
  }
}

/** Removes from the store what was moved. */
async function removeMoved(object) {
  while (object.run((relay) => relay.remove_moved_bytes(), "move")) {
    // Other requests go between the steps: a large file has many.
    await new Promise((resolve) => setTimeout(resolve, 0));
  }
}

async function moveAll(object) {
  // What is left of a move that the end of the object cut off.
  await removeMoved(object);
  const failed = new Set();
  for (;;) {
    const move = object.run((relay) => relay.start_move(), "move");
    if (!move) return;
    const [name, size, blob] = move;
    // Round again to one that failed: the others had their turn.
    if (failed.has(blob)) return;
    try {
      if (!(await toR2(object, name, size))) throw new Error("its bytes are gone");
    } catch (error) {
      console.warn("cairndb-relay: moving an attachment to R2:", error);
      failed.add(blob);
      continue;
    }
    object.run((relay) => relay.finish_move(), "move");
    await removeMoved(object);
  }
}

async function deleteAll(object) {
  let after = "";
  const failed = new Set();
  for (;;) {
    const name = object.run((relay) => relay.object_to_delete(after), "move");
    // After the last name the first comes again.
    if (name === undefined || failed.has(name)) return;
    after = name;
    try {
      await object.env.CONTENT.delete(name);
    } catch (error) {
      console.warn("cairndb-relay: deleting a file from R2:", error);
      failed.add(name);
      continue;
    }
    object.run((relay) => relay.object_deleted(name), "object");
  }
}

/** Whether R2 holds the attachment now. */
async function toR2(object, name, size) {
  const read = (at, most) => {
    const bytes = new Uint8Array(Math.min(most, size - at));
    let filled = 0;
    while (filled < bytes.byteLength) {
      const piece = object
        .run((relay) => relay.read_move(at + filled), "move")
        .subarray(0, bytes.byteLength - filled);
      if (piece.byteLength === 0) return undefined;
      bytes.set(piece, filled);
      filled += piece.byteLength;
    }
    return bytes;
  };
  const files = object.env.CONTENT;
  if (size <= R2_PART) {
    const bytes = read(0, size);
    return bytes !== undefined && Boolean(await files.put(name, bytes));
  }
  const upload = await files.createMultipartUpload(name);
  try {
    const parts = [];
    for (let at = 0; at < size; at += R2_PART) {
      const bytes = read(at, R2_PART);
      if (!bytes) throw new Error("its bytes are gone");
      parts.push(await upload.uploadPart(parts.length + 1, bytes));
    }
    await upload.complete(parts);
    return true;
  } catch (error) {
    await upload.abort().catch(() => {});
    throw error;
  }
}
