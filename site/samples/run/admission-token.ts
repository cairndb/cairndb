// Sample of the page "Run a relay" (docs/relay.md): an app's server makes an admission token. Run in Node.
import assert from "node:assert/strict"; // hide

// #region token
import { createHmac } from "node:crypto";

// key: the admission key's 32 bytes; syncId: the database's 16-byte sync id
// expires: milliseconds since 1970; subject: your own opaque id for the account, at most 64 bytes
function admissionToken(key: Buffer, syncId: Buffer, expires: number, subject: Buffer): Buffer {
  if (syncId.length !== 16) throw new RangeError("a sync id is 16 bytes");
  if (subject.length > 64) throw new RangeError("the subject is at most 64 bytes");
  const body = Buffer.alloc(26 + subject.length);
  body[0] = 1; // the token's version
  syncId.copy(body, 1);
  body.writeBigUInt64BE(BigInt(expires), 17);
  body[25] = subject.length;
  subject.copy(body, 26);
  const mac = createHmac("sha256", key).update("cairndb/admission-token\0").update(body).digest();
  return Buffer.concat([body, mac]);
}
// #endregion token

process.env.CAIRNDB_ADMISSION_KEY = "5a".repeat(32); // hide
// #region use
const hex = process.env.CAIRNDB_ADMISSION_KEY ?? "";
if (!/^[0-9a-fA-F]{64}$/.test(hex)) throw new Error("CAIRNDB_ADMISSION_KEY: 64 hexadecimal digits");
const key = Buffer.from(hex, "hex");
const syncId = Buffer.from("4d89bf2a8f32d8fc04f59706cdd2e24c", "hex"); // sent by the device
const token = admissionToken(key, syncId, Date.now() + 5 * 60_000, Buffer.from("user-1842"));
// #endregion use
assert.equal(token.length, 26 + 9 + 32); // hide

// The vector admission-001 of the protocol: the same bytes as the relay's own code. // hide
const { readFileSync } = await import("node:fs"); // hide
const path = "../../../spec/vectors/sync/admission-001.json"; // hide
const vector = JSON.parse(readFileSync(new URL(path, import.meta.url), "utf8")); // hide
const want = Buffer.from(vector.cases[0].token, "hex"); // hide
const vectorKey = Buffer.from(vector.key, "hex"); // hide
const vectorId = Buffer.from(vector.syncId, "hex"); // hide
const vectorExpires = Number(want.readBigUInt64BE(17)); // hide
const vectorSubject = want.subarray(26, 26 + want.readUInt8(25)); // hide
const made = admissionToken(vectorKey, vectorId, vectorExpires, vectorSubject); // hide
assert.deepEqual(made, want); // hide
