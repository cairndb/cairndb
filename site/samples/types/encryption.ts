// Samples of the page "Encryption at rest" (docs/encryption-at-rest.md). Type-checked by
// the site's build; the browser behaviour is tested in bindings/js (Playwright, three browsers).
import { createDatabase } from "cairndb";

declare const collections: NonNullable<Parameters<typeof createDatabase>[0]["collections"]>;
declare function passkeyPrf(challenge: Uint8Array): Promise<Uint8Array>;

// #region challenge
import { encryption } from "cairndb/encryption";

const db = await createDatabase({
  name: "shop",
  collections,
  encryption: encryption({
    challenge: {
      id: "passkey", // stored in the clear
      // called on the page before the database opens; give back 32 bytes that only this
      // device's key can make from the challenge, the same each time
      answer: (challenge) => passkeyPrf(challenge),
    },
  }),
});
// #endregion challenge
await db.close();
