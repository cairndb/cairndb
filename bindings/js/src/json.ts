/**
 * JSON text for queries and schemas, with JavaScript's exact values written exactly: a `bigint`
 * as its digits (beyond 2^53 too), a `Uint8Array` as standard base64 with padding (the query
 * form of `bytes`, `spec/query.md` section 2.2), and a `Date` as its milliseconds.
 */

import { InvalidQueryError } from "./errors.ts";

const BASE64 = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/** Standard base64 with padding. */
export function base64(bytes: Uint8Array): string {
  let out = "";
  for (let i = 0; i < bytes.length; i += 3) {
    const a = bytes[i] ?? 0;
    const b = bytes[i + 1] ?? 0;
    const c = bytes[i + 2] ?? 0;
    const n = (a << 16) | (b << 8) | c;
    out += BASE64[(n >> 18) & 63];
    out += BASE64[(n >> 12) & 63];
    out += i + 1 < bytes.length ? BASE64[(n >> 6) & 63] : "=";
    out += i + 2 < bytes.length ? BASE64[n & 63] : "=";
  }
  return out;
}

/**
 * `value` as JSON text. Properties whose value is `undefined` are left out, as
 * `JSON.stringify` leaves them out.
 *
 * @throws {InvalidQueryError} for a number that is not finite, or a value with no JSON form.
 */
export function toJson(value: unknown): string {
  return write(value, "value");
}

function write(value: unknown, path: string): string {
  switch (typeof value) {
    case "string":
      return JSON.stringify(value);
    case "boolean":
      return value ? "true" : "false";
    case "bigint":
      return value.toString();
    case "number":
      if (!Number.isFinite(value)) {
        throw new InvalidQueryError("invalidQuery", `${path}: ${value} is not a finite number`);
      }
      return JSON.stringify(value);
    case "object": {
      if (value === null) return "null";
      if (value instanceof Uint8Array) return JSON.stringify(base64(value));
      if (value instanceof Date) return write(value.getTime(), path);
      if (Array.isArray(value)) {
        return `[${value.map((item, i) => write(item, `${path}[${i}]`)).join(",")}]`;
      }
      const parts: string[] = [];
      for (const [key, item] of Object.entries(value)) {
        if (item === undefined) continue;
        parts.push(`${JSON.stringify(key)}:${write(item, `${path}.${key}`)}`);
      }
      return `{${parts.join(",")}}`;
    }
    default:
      throw new InvalidQueryError("invalidQuery", `${path}: a ${typeof value} has no JSON form`);
  }
}
