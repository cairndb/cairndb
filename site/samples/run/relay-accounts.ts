// Sample of the page "Limit what an account stores" (docs/relay/accounts.md): an app's server
// limits an account on the relay, reads what it uses, and deletes it. Run in Node against the
// relay program.
import assert from "node:assert/strict"; // hide

const helper = "../../../bindings/js/test/relay.ts"; // hide
const { relayMissing, startRelay } = await import(helper); // hide
const missing = relayMissing(); // hide
if (missing) console.log(`skipped: ${missing}`); // hide
if (missing) process.exit(0); // hide
const running = await startRelay({
  // hide
  CAIRNDB_RELAY_ADMISSION: "token", // hide
  CAIRNDB_RELAY_ADMISSION_KEYS: "5a".repeat(32), // hide
  CAIRNDB_RELAY_ACCOUNT_KEYS: "7c".repeat(32), // hide
  CAIRNDB_RELAY_ACCOUNT_BYTES: "0", // hide
}); // hide
process.on("exit", () => running.stop()); // hide
process.env.CAIRNDB_RELAY = running.origin; // hide
process.env.CAIRNDB_ACCOUNT_KEY = "7c".repeat(32); // hide

// #region calls
const relay = process.env.CAIRNDB_RELAY; // https://relay.example.org
const key = process.env.CAIRNDB_ACCOUNT_KEY; // the account key, 64 hexadecimal digits

interface Usage {
  usedBytes: number;
  limitBytes: number | null; // null: no limit
  databases: number;
}

/** Sends one request about an account: the id your server puts in its admission tokens. */
async function ask(method: string, account: string, body?: object): Promise<Response> {
  const answer = await fetch(`${relay}/v1/accounts/${encodeURIComponent(account)}`, {
    method,
    headers: { authorization: `Bearer ${key}` },
    body: body ? JSON.stringify(body) : null,
    signal: AbortSignal.timeout(10_000),
  });
  if (!answer.ok) throw new Error(`the relay answered ${answer.status} for an account`);
  return answer;
}

/** What the account uses, and its limit. */
async function usage(account: string): Promise<Usage> {
  return (await ask("GET", account)).json();
}

/** Sets the account's limit; null puts it back on the relay's default. */
async function setLimit(account: string, limitBytes: number | null): Promise<Usage> {
  return (await ask("PUT", account, { limitBytes })).json();
}

/** Deletes everything the account has on the relay. */
async function deleteAccount(account: string): Promise<void> {
  await ask("DELETE", account);
}
// #endregion calls

// #region use
const GiB = 1024 ** 3;

await setLimit("user-1842", 5 * GiB); // the person paid
const { usedBytes, limitBytes } = await usage("user-1842"); // for your settings page
await setLimit("user-1842", 0); // the subscription ended: they can read, and add nothing
await deleteAccount("user-1842"); // the person closed the account
// #endregion use
assert.deepEqual([usedBytes, limitBytes], [0, 5 * GiB]); // hide
assert.deepEqual(await usage("user-1842"), { usedBytes: 0, limitBytes: 0, databases: 0 }); // hide
assert.equal((await setLimit("a/b é", 7)).limitBytes, 7); // hide
assert.equal((await usage("a/b é")).limitBytes, 7); // hide
assert.equal((await setLimit("a/b é", null)).limitBytes, 0); // hide
await assert.rejects(setLimit("user-1842", -1), /answered 400/); // hide
await running.stop(); // hide
