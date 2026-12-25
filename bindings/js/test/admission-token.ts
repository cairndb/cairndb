/** The admission tokens an app's server makes (`spec/sync.md` section 10.3), for tests. */
import { createHmac } from "node:crypto";

export const ADMISSION_KEY = Buffer.alloc(32, 0x5a);

/** The token an app's server makes for `syncId`, for the account `subject`. */
export function admissionToken(
  syncId: string,
  { key = ADMISSION_KEY, expires = Date.now() + 60_000, subject = "user-1" } = {},
): Uint8Array {
  const id = Buffer.from(subject);
  const body = Buffer.alloc(26 + id.length);
  body[0] = 1;
  Buffer.from(syncId, "hex").copy(body, 1);
  body.writeBigUInt64BE(BigInt(expires), 17);
  body[25] = id.length;
  id.copy(body, 26);
  const mac = createHmac("sha256", key).update("cairndb/admission-token\0").update(body).digest();
  return new Uint8Array(Buffer.concat([body, mac]));
}
