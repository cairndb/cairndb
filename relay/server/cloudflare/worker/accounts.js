/** The requests of the app's server about accounts (spec/sync.md section 10.4). */
import { empty } from "./http.js";

/** The longest body of a request to limit an account. */
const MAX_BODY = 1024;

export async function accountRequest(object, request, path) {
  if (path === "") return empty(404);
  if (request.headers.has("origin")) return empty(403);
  const key = request.headers.get("authorization")?.match(/^bearer +([0-9a-f]{64})$/i)?.[1];
  if (!key || !object.relay.accepts_account_key(key))
    return json(401, { error: "unauthenticated" });
  const account = percentDecoded(path);
  if (!account) return json(400, { error: "malformed" });
  switch (request.method) {
    case "GET":
      return shown(object.relay.account(account));
    case "PUT": {
      const limit = limitOf(await request.text());
      if (limit === undefined) return json(400, { error: "malformed" });
      return shown(
        object.run((relay) => relay.limit_account(account, limit ?? undefined), "limit"),
      );
    }
    case "DELETE":
      object.carryOut(object.run((relay) => relay.delete_account(account, Date.now()), "delete"));
      await object.plan();
      return empty(204);
    default:
      return empty(405);
  }
}

function json(status, body) {
  return Response.json(body, { status, headers: { "cache-control": "no-store" } });
}

function shown([usedBytes, limitBytes, databases]) {
  return json(200, { usedBytes, limitBytes, databases });
}

/** The limit in `{"limitBytes": …}`: a whole number, or null for none; undefined for others. */
function limitOf(text) {
  if (text.length > MAX_BODY) return undefined;
  try {
    const body = JSON.parse(text);
    const limit = body?.limitBytes;
    const good = limit === null || (Number.isSafeInteger(limit) && limit >= 0);
    return good && Object.keys(body).length === 1 ? limit : undefined;
  } catch {
    return undefined;
  }
}

/** The 1 to 64 bytes of a path's percent-encoded part. */
function percentDecoded(path) {
  const bytes = [];
  for (let at = 0; at < path.length; at += 1) {
    if (path[at] !== "%") {
      bytes.push(path.charCodeAt(at));
      continue;
    }
    const digits = path.slice(at + 1, at + 3);
    if (!/^[0-9a-f]{2}$/i.test(digits)) return undefined;
    bytes.push(Number.parseInt(digits, 16));
    at += 2;
  }
  return bytes.length >= 1 && bytes.length <= 64 ? Uint8Array.from(bytes) : undefined;
}
