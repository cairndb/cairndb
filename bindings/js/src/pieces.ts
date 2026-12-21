/** Bytes that arrive in chunks of any size, given on in pieces of one size. */

/**
 * `chunks` in pieces of `size` bytes, the last one shorter: small chunks are joined and large
 * ones split, so that no more than about one piece is in memory at a time.
 */
export async function* pieces(
  chunks: AsyncIterable<Uint8Array>,
  size: number,
): AsyncGenerator<Uint8Array> {
  let parts: Uint8Array[] = [];
  let held = 0;
  for await (const bytes of chunks) {
    for (let at = 0; at < bytes.length; ) {
      const take = Math.min(size - held, bytes.length - at);
      parts.push(bytes.subarray(at, at + take));
      held += take;
      at += take;
      if (held === size) {
        yield join(parts, held);
        parts = [];
        held = 0;
      }
    }
  }
  if (held > 0) yield join(parts, held);
}

/** `parts` as one array of `size` bytes, its own buffer, so that sending it copies no more. */
function join(parts: Uint8Array[], size: number): Uint8Array {
  const out = new Uint8Array(size);
  let at = 0;
  for (const part of parts) {
    out.set(part, at);
    at += part.length;
  }
  return out;
}
