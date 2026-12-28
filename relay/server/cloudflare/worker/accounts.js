/** The requests of the app's server about accounts (spec/sync.md section 10.4). */
import { empty, RULES, readShort } from "./http.js";

/** How long a request's body may take to come. */
const BODY_TIME = 10_000;

/** Answers one; `isKnown` is whether it carries an account key. */
export async function accountRequest(object, request, path, isKnown) {
  // A web page must never hold the key: whatever its origin, it is not let in with it.
  if (request.headers.has("origin")) return empty(403);
  if (!["GET", "HEAD", "PUT", "DELETE"].includes(request.method)) return empty(405);
  const body =
    isKnown && request.method === "PUT"
      ? await readShort(request.body, RULES.maxAccountBody, BODY_TIME)
      : undefined;
  const [status, text, outputs] = object.run(
    (relay) => relay.account(isKnown, request.method, path, body, Date.now()),
    "account",
  );
  object.carryOut(outputs);
  await object.plan();
  if (text === "") return empty(status);
  const headers = { "content-type": "application/json", "cache-control": "no-store" };
  return new Response(text, { status, headers });
}
