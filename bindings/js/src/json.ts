/**
 * JSON text for queries and schemas, with JavaScript's exact values written exactly: a `bigint`
 * as its digits (beyond 2^53 too), a `Uint8Array` as standard base64 with padding (the query
 * form of `bytes`, `spec/query.md` section 2.2), and a `Date` as its milliseconds.
 */

import { CairnDBError, type ErrorCode, toError } from "./errors.ts";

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
 * @throws an error of kind `kind` (`invalidQuery` for a query, `invalidSchema` for schemas) for
 * a number that is not finite, a value with no JSON form, arrays and objects nested more
 * than 64 levels deep (a value that contains itself is one), or more than a million values in
 * all, a value held in two places counting twice.
 */
export function toJson(
  value: unknown,
  kind: Extract<ErrorCode, "invalidQuery" | "invalidSchema"> = "invalidQuery",
): string {
  try {
    return write(value, "value", kind, 0, { left: MAX_VALUES });
  } catch (error) {
    if (error instanceof CairnDBError) throw error;
    // Thrown while the value was read, such as by a Proxy.
    throw toError({
      code: kind,
      message: "a value that throws when it is read, such as a Proxy: give plain values",
    });
  }
}

/** How deep arrays and objects may nest, as for record values. */
const MAX_DEPTH = 64;
/** How many values, nested ones included, one value may hold, as for record values. */
const MAX_VALUES = 1_000_000;

function write(
  value: unknown,
  path: string,
  kind: ErrorCode,
  depth: number,
  budget: { left: number },
): string {
  const fail = (message: string) => toError({ code: kind, message: `${path}: ${message}` });
  if (--budget.left < 0) {
    throw fail(
      `more than ${MAX_VALUES} values (a value held in two places counts twice): make it smaller`,
    );
  }
  switch (typeof value) {
    case "string":
      return JSON.stringify(value);
    case "boolean":
      return value ? "true" : "false";
    case "bigint":
      return value.toString();
    case "number":
      if (!Number.isFinite(value)) {
        throw fail(`${value} is not a finite number`);
      }
      return JSON.stringify(value);
    case "object": {
      if (value === null) return "null";
      if (value instanceof Uint8Array) return JSON.stringify(base64(value));
      if (value instanceof Date) return write(value.getTime(), path, kind, depth, budget);
      if (depth >= MAX_DEPTH) {
        throw fail(
          `nested more than ${MAX_DEPTH} levels deep, or a value that contains itself: flatten it, or remove the reference to itself`,
        );
      }
      if (Array.isArray(value)) {
        // Counted by length first: a sparse array can be long with no items.
        if (value.length > budget.left) {
          throw fail(
            `more than ${MAX_VALUES} values (a value held in two places counts twice): make it smaller`,
          );
        }
        const items: string[] = [];
        for (let i = 0; i < value.length; i++) {
          // A hole is `null`, as `JSON.stringify` writes it; an `undefined` item is refused.
          if (i in value) {
            items.push(write(value[i], `${path}[${i}]`, kind, depth + 1, budget));
          } else if (--budget.left < 0) {
            throw fail(
              `more than ${MAX_VALUES} values (a value held in two places counts twice): make it smaller`,
            );
          } else {
            items.push("null");
          }
        }
        return `[${items.join(",")}]`;
      }
      const parts: string[] = [];
      for (const [key, item] of Object.entries(value)) {
        if (item === undefined) continue;
        parts.push(
          `${JSON.stringify(key)}:${write(item, `${path}.${key}`, kind, depth + 1, budget)}`,
        );
      }
      return `{${parts.join(",")}}`;
    }
    default:
      throw fail(`a ${typeof value} has no JSON form`);
  }
}
